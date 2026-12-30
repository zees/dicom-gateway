/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! DICOMWeb backend: forward to a DICOMWeb server via QIDO-RS / WADO-RS / STOW-RS.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{anyhow, Result};
use dicom_core::Tag;
use dicom_object::InMemDicomObject;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use tokio::sync::mpsc;
use tracing::warn;

use crate::config::{BackendEncoding, DicomWebConfig, DicomWebService};
use crate::error::GatewayError;
use crate::limits::{FairPool, PoolError};
use crate::perf::{self, BackendRequest, RequestKind};
use crate::dicomweb::client::{
    echo::echo_dicomweb, qido::QidoClient, stow::StowClient, wado::WadoClient,
};
use crate::dimse::scp::mapping::{
    cfind_to_qido_include_fields, cfind_to_qido_params, qido_match_to_cfind_dataset,
};

use super::{FindQuery, InstanceData, InstanceId, ScopeInventory};

/// Path segment under which rewritten `BulkDataURI`s reach the relay.
pub const BULKDATA_RELAY: &str = "/bulkdata-relay";

/// WADO-RS `/metadata`, passed through with every `BulkDataURI` on the
/// backend's origin rewritten to go through the gateway, so a browser never
/// needs to reach the backend itself.
pub(super) async fn metadata(
    wado: &WadoClient,
    id: &InstanceId,
    token: Option<&str>,
    uris: &crate::dicomweb::json::BulkUris,
) -> Result<mpsc::Receiver<Result<serde_json::Value>>> {
    let items = wado.metadata(id, token).await?;
    let (tx, rx) = mpsc::channel(items.len().max(1));
    for mut item in items {
        rewrite_bulk_uris(&mut item, wado.base_url(), uris.base());
        let _ = tx.try_send(Ok(item));
    }
    Ok(rx)
}

/// Point each `BulkDataURI` under `backend_base` at `{own_base}/bulkdata-relay`.
/// URIs anywhere else — some cloud archives keep bulk data on a storage host —
/// are left as they are, and logged once.
pub(crate) fn rewrite_bulk_uris(value: &mut serde_json::Value, backend_base: &str, own_base: &str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static FOREIGN_LOGGED: AtomicBool = AtomicBool::new(false);
    match value {
        serde_json::Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if key == "BulkDataURI"
                    && let serde_json::Value::String(uri) = v
                {
                    match uri.strip_prefix(backend_base).filter(|rest| rest.starts_with('/')) {
                        Some(rest) => *uri = format!("{own_base}{BULKDATA_RELAY}{rest}"),
                        None => {
                            if !FOREIGN_LOGGED.swap(true, Ordering::Relaxed) {
                                warn!(uri = %uri, backend = %backend_base,
                                      "DICOMweb backend gives BulkDataURIs outside its base_url; they are passed on unchanged");
                            }
                        }
                    }
                } else {
                    rewrite_bulk_uris(v, backend_base, own_base);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                rewrite_bulk_uris(item, backend_base, own_base);
            }
        }
        _ => {}
    }
}

const STUDY_UID_TAG: Tag = Tag(0x0020, 0x000D);
const SERIES_UID_TAG: Tag = Tag(0x0020, 0x000E);
const SOP_INSTANCE_UID_TAG: Tag = Tag(0x0008, 0x0018);
const SOP_CLASS_UID_TAG: Tag = Tag(0x0008, 0x0016);

pub(super) async fn echo(config: &Arc<DicomWebConfig>, http: &reqwest::Client, token: Option<&str>) -> Result<()> {
    echo_dicomweb(config, http, token).await?;
    Ok(())
}

/// QIDO-RS instance-level query scoped to a retrieve target.
///
/// Shared by the parallel-retrieve pre-fetch and outbound association
/// negotiation (`list_sop_classes`) so both use one query shape.
async fn qido_instances_for(
    qido: &Arc<QidoClient>,
    id: &InstanceId,
    token: Option<&str>,
) -> Result<Vec<InMemDicomObject>> {
    let filters = match id {
        InstanceId::Study { study_uid } => vec![(STUDY_UID_TAG, study_uid.clone())],
        InstanceId::Series { study_uid, series_uid } => vec![
            (STUDY_UID_TAG, study_uid.clone()),
            (SERIES_UID_TAG, series_uid.clone()),
        ],
        InstanceId::Instance { study_uid, series_uid, sop_uid } => vec![
            (STUDY_UID_TAG, study_uid.clone()),
            (SERIES_UID_TAG, series_uid.clone()),
            (SOP_INSTANCE_UID_TAG, sop_uid.clone()),
        ],
    };
    qido.query_instances(&filters, &[], token).await
}

/// One instance-level QIDO-RS answer, shareable between callers.
type Listing = Result<Arc<Vec<InMemDicomObject>>, Arc<anyhow::Error>>;
type ListingKey = (InstanceId, Option<String>);

/// Instance-level QIDO-RS queries in flight, so concurrent callers asking for
/// the same scope with the same credential share one request. A C-MOVE's
/// parallel-retrieve pre-fetch and its SOP-class listing run at the same time
/// and ask the same question.
///
/// Only callers that overlap share: the query is dropped from the map as soon
/// as a caller of it is done, so a later caller always queries afresh.
#[derive(Default)]
pub struct InstanceListings(Mutex<HashMap<ListingKey, Shared<BoxFuture<'static, Listing>>>>);

impl InstanceListings {
    async fn get(
        &self,
        qido: &Arc<QidoClient>,
        id: &InstanceId,
        token: Option<&str>,
    ) -> Result<Arc<Vec<InMemDicomObject>>> {
        let key = (id.clone(), token.map(String::from));
        let query = self.lock().entry(key.clone()).or_insert_with(|| {
            let (qido, id, token) = (Arc::clone(qido), id.clone(), token.map(String::from));
            async move {
                qido_instances_for(&qido, &id, token.as_deref()).await.map(Arc::new).map_err(Arc::new)
            }
            .boxed()
            .shared()
        }).clone();
        // Also on cancellation: no finished or orphaned query stays behind.
        let _done = ListingDone { listings: self, key, query: query.clone() };
        query.await.map_err(|e| anyhow!("{e:#}"))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ListingKey, Shared<BoxFuture<'static, Listing>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Drops a caller's query from [`InstanceListings`] unless it has been
/// replaced by a newer one.
struct ListingDone<'a> {
    listings: &'a InstanceListings,
    key: ListingKey,
    query: Shared<BoxFuture<'static, Listing>>,
}

impl Drop for ListingDone<'_> {
    fn drop(&mut self) {
        let mut map = self.listings.lock();
        if map.get(&self.key).is_some_and(|q| q.ptr_eq(&self.query)) {
            map.remove(&self.key);
        }
    }
}

fn uid_values(instances: &[InMemDicomObject], tag: Tag) -> Vec<String> {
    instances
        .iter()
        .filter_map(|obj| obj.element(tag).ok())
        .filter_map(|e| e.value().to_str().ok().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .collect()
}

/// Distinct SOP Class UIDs and the instance count within a retrieve scope,
/// via one QIDO-RS metadata query (SOP Class UID is part of the mandatory
/// instance-level result set).
pub(super) async fn list_sop_classes(
    qido: &Arc<QidoClient>,
    listings: &InstanceListings,
    id: &InstanceId,
    token: Option<&str>,
) -> Result<ScopeInventory> {
    let instances = listings.get(qido, id, token).await?;
    let mut classes = uid_values(&instances, SOP_CLASS_UID_TAG);
    classes.sort();
    classes.dedup();
    Ok(ScopeInventory { sop_classes: classes, instances: instances.len() })
}

pub(super) async fn find(
    qido: &Arc<QidoClient>,
    query: &FindQuery,
    token: Option<&str>,
) -> Result<Vec<InMemDicomObject>> {
    let filters = cfind_to_qido_params(&query.identifier);
    // Requested-but-empty attributes become includefield params so the SCU
    // gets the return keys it asked for in one round trip.
    let includes = cfind_to_qido_include_fields(&query.identifier);
    let level = query.level.as_str();
    let resp_level = match level {
        "PATIENT" => "STUDY",
        "IMAGE"   => "IMAGE",
        other     => other,
    };
    let matches = match level {
        "STUDY" | "PATIENT" => qido.query_studies(&filters, &includes, token).await?,
        "SERIES"            => qido.query_series(&filters, &includes, token).await?,
        "IMAGE"             => qido.query_instances(&filters, &includes, token).await?,
        other => {
            warn!(level = other, "Unknown QR level; defaulting to STUDY");
            qido.query_studies(&filters, &includes, token).await?
        }
    };
    matches
        .iter()
        .map(|m| qido_match_to_cfind_dataset(m, resp_level))
        .collect()
}

pub(super) async fn retrieve(
    config: &Arc<DicomWebConfig>,
    qido: &Arc<QidoClient>,
    wado: &Arc<WadoClient>,
    retrieve_pool: &Arc<FairPool>,
    listings: &InstanceListings,
    id: &InstanceId,
    token: Option<&str>,
) -> Result<mpsc::Receiver<Result<InstanceData>>> {
    if config.encoding == BackendEncoding::Json {
        return wado.retrieve_json(id, token).await;
    }
    // Parallel path: for large series, pre-fetch instance UIDs via QIDO
    // and issue concurrent instance-level WADO-RS GETs.
    // The instance list comes from QIDO-RS; without it only the serial path is left.
    if let InstanceId::Series { study_uid, series_uid } = id
        && let Some(threshold) = config.parallel_retrieve_threshold
        && config.service_enabled(DicomWebService::Qido) {
            let buffer = config.max_parallel_connections;
            match listings.get(qido, id, token).await {
                Err(e) => warn!(
                    error = %e,
                    "QIDO-RS instance pre-fetch failed, falling back to serial WADO-RS"
                ),
                Ok(instances) if instances.len() >= threshold => {
                    let sop_uids = uid_values(&instances, SOP_INSTANCE_UID_TAG);
                    return Ok(retrieve_series_parallel(
                        Arc::clone(wado),
                        study_uid.clone(),
                        series_uid.clone(),
                        sop_uids,
                        Arc::clone(retrieve_pool),
                        buffer,
                        token.map(String::from),
                    ));
                }
                Ok(_) => {} // below threshold — fall through to serial path
            }
        }

    // Serial path: single WADO-RS request returning a multipart stream. The
    // WADO client emits `InstanceData` as each multipart boundary arrives, with
    // the dataset bytes as the server sent them (no re-encoding here;
    // transcoding to a negotiated DIMSE context happens at the sub-op send
    // site, and the `wado` module says which transfer syntax is asked for).
    // Returning its receiver directly lets
    // the consumer start sending after the first instance instead of after the
    // full download.
    match id {
        InstanceId::Study { study_uid } =>
            wado.retrieve_study(study_uid, token).await,
        InstanceId::Series { study_uid, series_uid } =>
            wado.retrieve_series(study_uid, series_uid, token).await,
        InstanceId::Instance { study_uid, series_uid, sop_uid } =>
            wado.retrieve_instance(study_uid, series_uid, sop_uid, token).await,
    }
}

pub(super) async fn store(
    config: &DicomWebConfig,
    stow: &Arc<StowClient>,
    instance: &InstanceData,
    token: Option<&str>,
) -> Result<()> {
    match config.encoding {
        BackendEncoding::Binary => stow.store_instance(instance, token).await,
        BackendEncoding::Json => stow.store_instance_json(instance, token).await,
    }
}

/// Retrieve a set of instances in parallel, each via a dedicated WADO-RS instance-level GET.
///
/// Concurrency is bounded by `pool`, shared by every retrieve on this backend
/// so `max_parallel_connections` caps the gateway as a whole rather than each
/// request individually. This retrieve takes one lease, so however many
/// instances it has to fetch it only ever queues its own share of the pool —
/// a second retrieve starting mid-transfer gets connections straight away
/// instead of waiting behind every one of this one's downloads.
///
/// Each instance is sent into the returned channel as soon as its download
/// completes, so the consumer overlaps DIMSE sub-ops with the remaining
/// downloads; completion order is not preserved. Instance errors are delivered
/// as channel items, consistent with the serial path. The channel closes once
/// every download task has finished (all senders dropped).
fn retrieve_series_parallel(
    wado: Arc<WadoClient>,
    study_uid: String,
    series_uid: String,
    sop_uids: Vec<String>,
    pool: Arc<FairPool>,
    buffer: usize,
    token: Option<String>,
) -> mpsc::Receiver<Result<InstanceData>> {
    // The channel buffer stays request-local; only the permits are shared.
    let (tx, rx) = mpsc::channel(buffer.max(1));
    // One lease for the whole retrieve. The last download task to finish drops
    // it, which widens every other retrieve's share.
    let lease = pool.lease();

    for sop_uid in sop_uids {
        let wado = Arc::clone(&wado);
        let lease = Arc::clone(&lease);
        let study_uid = study_uid.clone();
        let series_uid = series_uid.clone();
        let tok = token.clone();
        let tx = tx.clone();
        // Carries the operation's meter, so each download is timed for it.
        tokio::spawn(perf::carry(async move {
            // Started before the wait for a connection, so the request's row
            // shows how long it queued.
            let mut request = BackendRequest::current(RequestKind::Wado);
            // Hold the permit across the send: this bounds instances held in
            // memory (in-flight downloads + channel buffer) to ~2×max_parallel_connections
            // when the consumer is slower than the downloads.
            let _permit = match request.pool_wait(lease.acquire()).await {
                Ok(permit) => permit,
                // A timeout is the caller's business — report it like any other
                // instance failure. A closed pool means shutdown, and the
                // receiver is gone with it, so there is nobody to tell.
                Err(PoolError::Timeout) => {
                    request.failed("timed out waiting for a connection");
                    drop(request);
                    perf::handoff();
                    let _ = tx.send(Err(GatewayError::BackendBusy(format!(
                        "timed out waiting for a WADO-RS connection for instance {sop_uid}"
                    )).into())).await;
                    return;
                }
                Err(PoolError::Closed) => return,
            };
            // The request is filed when this returns, before the result is
            // passed on.
            let result = wado.fetch_instance(&study_uid, &series_uid, &sop_uid, tok.as_deref(), request).await;
            perf::handoff();
            let _ = tx.send(result).await; // consumer dropped the receiver — stop quietly
        }));
    }

    rx
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dicom_object::{FileDicomObject, FileMetaTableBuilder};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn test_cfg(base_url: String, threshold: Option<usize>) -> DicomWebConfig {
        DicomWebConfig {
            base_url,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            parallel_retrieve_threshold: threshold,
            max_parallel_connections: 4,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
        }
    }

    fn make_dicom_part(sop_uid: &str) -> Vec<u8> {
        let meta = FileMetaTableBuilder::new()
            .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.2")
            .media_storage_sop_instance_uid(sop_uid)
            .transfer_syntax("1.2.840.10008.1.2.1")
            .build()
            .expect("build file meta");
        let file_obj = FileDicomObject::new_empty_with_meta(meta);
        let mut bytes = Vec::new();
        file_obj.write_all(&mut bytes).expect("write DICOM");
        bytes
    }

    fn http_chunk(data: &[u8]) -> Vec<u8> {
        let mut out = format!("{:x}\r\n", data.len()).into_bytes();
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
        out
    }

    /// Serial path: the receiver must yield the first instance while the HTTP
    /// response body is still incomplete. Regression guard: `retrieve` used to
    /// drain the whole WADO stream into a `Vec` before returning, so this test
    /// would time out.
    #[tokio::test]
    async fn retrieve_yields_first_instance_before_response_completes() {
        const BOUNDARY: &str = "stream_gate";

        let part1 = make_dicom_part("1.2.3.1");
        let part2 = make_dicom_part("1.2.3.2");
        // The first flush carries part 1 plus the opening of part 2's boundary
        // line, so the incremental parser can complete part 1 immediately.
        let mut before_gate =
            format!("--{BOUNDARY}\r\nContent-Type: application/dicom\r\n\r\n").into_bytes();
        before_gate.extend_from_slice(&part1);
        before_gate.extend_from_slice(format!("\r\n--{BOUNDARY}\r\n").as_bytes());
        let mut after_gate = b"Content-Type: application/dicom\r\n\r\n".to_vec();
        after_gate.extend_from_slice(&part2);
        after_gate.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());

        // Hand-rolled HTTP server: wiremock cannot flush a partial body, which
        // is exactly what this test needs.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).await.unwrap();
                head.extend_from_slice(&buf[..n]);
            }
            let rsp_head = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: multipart/related; type=\"application/dicom\"; boundary={BOUNDARY}\r\n\
                 Transfer-Encoding: chunked\r\n\r\n"
            );
            sock.write_all(rsp_head.as_bytes()).await.unwrap();
            sock.write_all(&http_chunk(&before_gate)).await.unwrap();
            sock.flush().await.unwrap();
            let _ = gate_rx.await;
            sock.write_all(&http_chunk(&after_gate)).await.unwrap();
            sock.write_all(b"0\r\n\r\n").await.unwrap();
        });

        let config = Arc::new(test_cfg(format!("http://{addr}"), None));
        let qido = Arc::new(QidoClient::new(&config));
        let wado = Arc::new(WadoClient::new(&config));
        let pool = FairPool::new(config.max_parallel_connections, config.acquire_timeout());
        let id = InstanceId::Series {
            study_uid: "S1".to_string(),
            series_uid: "SE1".to_string(),
        };
        // The timeout covers `retrieve` as well: the pre-streaming code drained
        // the full response inside `retrieve`, before handing out the receiver.
        let (mut rx, first) = tokio::time::timeout(Duration::from_secs(5), async {
            let mut rx = retrieve(&config, &qido, &wado, &pool, &InstanceListings::default(), &id, None).await.unwrap();
            let first = rx.recv().await;
            (rx, first)
        })
        .await
        .expect("first instance must arrive while the response is still open");
        let first = first.expect("stream ended before the first instance").unwrap();
        assert_eq!(first.sop_instance_uid, "1.2.3.1");

        gate_tx.send(()).unwrap();
        let second = rx.recv().await.unwrap().unwrap();
        assert_eq!(second.sop_instance_uid, "1.2.3.2");
        assert!(rx.recv().await.is_none());
    }

    /// Parallel path: all instances arrive through the channel and the channel
    /// closes once every download task has finished.
    #[tokio::test]
    async fn retrieve_parallel_streams_all_instances_and_closes() {
        let server = MockServer::start().await;
        let boundary = "par_boundary";
        let ct = format!("multipart/related; type=\"application/dicom\"; boundary={boundary}");

        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"00080018": {"vr": "UI", "Value": ["1.2.3.1"]}},
                {"00080018": {"vr": "UI", "Value": ["1.2.3.2"]}},
            ])))
            .mount(&server)
            .await;

        for uid in ["1.2.3.1", "1.2.3.2"] {
            let mut body =
                format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").into_bytes();
            body.extend_from_slice(&make_dicom_part(uid));
            body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
            Mock::given(method("GET"))
                .and(path(format!("/studies/S1/series/SE1/instances/{uid}")))
                .respond_with(ResponseTemplate::new(200).set_body_raw(body, &ct))
                .mount(&server)
                .await;
        }

        let config = Arc::new(test_cfg(server.uri(), Some(2))); // threshold met by 2 instances
        let qido = Arc::new(QidoClient::new(&config));
        let wado = Arc::new(WadoClient::new(&config));
        let pool = FairPool::new(config.max_parallel_connections, config.acquire_timeout());
        let id = InstanceId::Series {
            study_uid: "S1".to_string(),
            series_uid: "SE1".to_string(),
        };
        let mut rx = retrieve(&config, &qido, &wado, &pool, &InstanceListings::default(), &id, None).await.unwrap();

        let mut uids = Vec::new();
        while let Some(item) = rx.recv().await {
            uids.push(item.unwrap().sop_instance_uid);
        }
        uids.sort();
        assert_eq!(uids, vec!["1.2.3.1".to_string(), "1.2.3.2".to_string()]);
    }

    /// End-to-end version of the fairness property: the pool is far narrower
    /// than the first retrieve's workload, and a second retrieve must still
    /// complete promptly rather than queueing behind all of the first's
    /// downloads.
    #[tokio::test]
    async fn a_second_retrieve_shares_the_pool_with_a_large_one() {
        let server = MockServer::start().await;
        let boundary = "share_boundary";
        let ct = format!("multipart/related; type=\"application/dicom\"; boundary={boundary}");

        let big_uids: Vec<String> = (0..40).map(|i| format!("1.2.3.{i}")).collect();
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/BIG/instances"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                big_uids
                    .iter()
                    .map(|u| json!({"00080018": {"vr": "UI", "Value": [u]}}))
                    .collect::<Vec<_>>(),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SMALL/instances"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"00080018": {"vr": "UI", "Value": ["9.9.9.1"]}},
                {"00080018": {"vr": "UI", "Value": ["9.9.9.2"]}},
            ])))
            .mount(&server)
            .await;

        let small_uids = ["9.9.9.1".to_string(), "9.9.9.2".to_string()];
        for uid in big_uids.iter().chain(small_uids.iter()) {
            let series = if uid.starts_with("9.9.9") { "SMALL" } else { "BIG" };
            let mut body =
                format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").into_bytes();
            body.extend_from_slice(&make_dicom_part(uid));
            body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
            Mock::given(method("GET"))
                .and(path(format!("/studies/S1/series/{series}/instances/{uid}")))
                // Slow enough that a FIFO pool would make the small retrieve
                // wait out most of the big one.
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_millis(20))
                        .set_body_raw(body, &ct),
                )
                .mount(&server)
                .await;
        }

        let config = Arc::new(test_cfg(server.uri(), Some(2)));
        let qido = Arc::new(QidoClient::new(&config));
        let wado = Arc::new(WadoClient::new(&config));
        // Deliberately narrow: 4 connections for 42 instances.
        let pool = FairPool::new(4, Some(Duration::from_secs(30)));

        let big_id = InstanceId::Series {
            study_uid: "S1".to_string(),
            series_uid: "BIG".to_string(),
        };
        let small_id = InstanceId::Series {
            study_uid: "S1".to_string(),
            series_uid: "SMALL".to_string(),
        };

        let mut big_rx = retrieve(&config, &qido, &wado, &pool, &InstanceListings::default(), &big_id, None).await.unwrap();
        let big_task = tokio::spawn(async move {
            let mut n = 0;
            while let Some(item) = big_rx.recv().await {
                item.unwrap();
                n += 1;
            }
            n
        });
        // Let the big retrieve claim the pool before the small one starts.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let mut small_rx = retrieve(&config, &qido, &wado, &pool, &InstanceListings::default(), &small_id, None).await.unwrap();
        let mut got = Vec::new();
        while let Some(item) = small_rx.recv().await {
            got.push(item.unwrap().sop_instance_uid);
        }

        // The discriminating check: the small retrieve is done while the big
        // one is still going. If it had to queue behind all 40 downloads it
        // could only finish once the big retrieve had essentially finished too.
        assert!(
            !big_task.is_finished(),
            "small retrieve only completed after the big one; it queued behind it"
        );

        got.sort();
        assert_eq!(got, small_uids);
        assert_eq!(big_task.await.unwrap(), 40, "the big retrieve still completes in full");
    }

    // ── Performance tab timing ────────────────────────────────────────────────

    use crate::perf::{OpDone, OpKind, OpMeter, Outcome, PerfRecorder};
    use dicom_gateway::snapshot::{DicomWebPhasesDto, OpRequestsDto};

    /// File `meter` and return its DICOMweb phases and request rows.
    fn filed(meter: &OpMeter) -> (DicomWebPhasesDto, OpRequestsDto, u64) {
        let perf = PerfRecorder::new();
        let done = OpDone { kind: OpKind::CGet, outcome: Outcome::Success, status: None, via: "dicomweb", peer: "SCU".into(), assoc_id: None };
        perf.record_op(meter, done);
        let op = perf.report(0, 0, 0).ops.remove(0);
        let rows = perf.op_requests(op.seq, 0).unwrap();
        (op.dicomweb.expect("DICOMweb phases recorded"), rows, op.total_us)
    }

    fn multipart(boundary: &str, uids: &[&str], close: bool) -> Vec<u8> {
        let mut body = Vec::new();
        for uid in uids {
            body.extend_from_slice(format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").as_bytes());
            body.extend_from_slice(&make_dicom_part(uid));
            body.extend_from_slice(b"\r\n");
        }
        if close {
            body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        }
        body
    }

    /// A parallel series retrieve files one listing plus one request per
    /// instance; with a pool narrower than the series some wait for a
    /// connection, and the download phase — overlapping downloads counted
    /// once — never exceeds the operation.
    #[tokio::test]
    async fn a_parallel_retrieve_files_every_request_and_the_pool_wait() {
        let server = MockServer::start().await;
        let boundary = "perf_par";
        let ct = format!("multipart/related; type=\"application/dicom\"; boundary={boundary}");
        let uids: Vec<String> = (0..6).map(|i| format!("1.2.3.{i}")).collect();
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                uids.iter().map(|u| json!({"00080018": {"vr": "UI", "Value": [u]}})).collect::<Vec<_>>(),
            ))
            .mount(&server)
            .await;
        for uid in &uids {
            Mock::given(method("GET"))
                .and(path(format!("/studies/S1/series/SE1/instances/{uid}")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_millis(30))
                        .set_body_raw(multipart(boundary, &[uid], true), &ct),
                )
                .mount(&server)
                .await;
        }

        let config = Arc::new(test_cfg(server.uri(), Some(2)));
        let qido = Arc::new(QidoClient::new(&config));
        let wado = Arc::new(WadoClient::new(&config));
        let pool = FairPool::new(2, Some(Duration::from_secs(30)));
        let id = InstanceId::Series { study_uid: "S1".to_string(), series_uid: "SE1".to_string() };

        let meter = OpMeter::start();
        let mut rx = meter
            .backend(retrieve(&config, &qido, &wado, &pool, &InstanceListings::default(), &id, None))
            .await
            .unwrap();
        let mut received = 0;
        while let Some(item) = meter.backend(rx.recv()).await {
            item.unwrap();
            received += 1;
        }
        assert_eq!(received, 6);

        let (dw, rows, total_us) = filed(&meter);
        assert_eq!(dw.requests, 7, "one listing plus one GET per instance");
        assert_eq!(rows.rows.len(), 7);
        assert_eq!(rows.rows.iter().filter(|r| r.kind == "qido").count(), 1);
        assert!(rows.rows.iter().all(|r| r.outcome == "ok"), "{:?}", rows.rows);
        assert!(dw.pool_us > 0, "six downloads over two connections wait for one");
        assert!(
            rows.rows.iter().any(|r| r.sent_us.unwrap() - r.queued_us >= 20_000),
            "a row shows its wait for a connection"
        );
        assert!(dw.server_us >= 3 * 30_000 - 5_000, "three rounds of 30 ms: {}", dw.server_us);
        assert!(dw.download_us <= total_us, "download {} within the operation's {total_us}", dw.download_us);
        assert!(dw.bytes_in > 0);
    }

    /// A slow server shows as *server*, a slow body as *download*.
    #[tokio::test]
    async fn a_serial_retrieve_tells_a_slow_server_from_a_slow_download() {
        const BOUNDARY: &str = "slow_body";
        // How far the meter's clock may differ from the test's around the same wait.
        const SLACK_US: u64 = 5_000;
        fn micros(d: Duration) -> u64 {
            u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // When the response head was flushed, and how long the body delay really took:
        // a QoS-clamped host stretches the sleep, and wakes the client late.
        let head_flushed = Arc::new(Mutex::new(None::<std::time::Instant>));
        let body_delay_us = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (flushed, delayed) = (Arc::clone(&head_flushed), Arc::clone(&body_delay_us));
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).await.unwrap();
                head.extend_from_slice(&buf[..n]);
            }
            let rsp_head = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: multipart/related; type=\"application/dicom\"; boundary={BOUNDARY}\r\n\
                 Transfer-Encoding: chunked\r\n\r\n"
            );
            sock.write_all(rsp_head.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            let sent_head = std::time::Instant::now();
            *flushed.lock().unwrap() = Some(sent_head);
            tokio::time::sleep(Duration::from_millis(80)).await;
            delayed.store(micros(sent_head.elapsed()), std::sync::atomic::Ordering::Relaxed);
            sock.write_all(&http_chunk(&multipart(BOUNDARY, &["1.2.3.1"], true))).await.unwrap();
            sock.write_all(b"0\r\n\r\n").await.unwrap();
        });

        let config = test_cfg(format!("http://{addr}"), None);
        let wado = WadoClient::new(&config);
        let meter = OpMeter::start();
        let requested = std::time::Instant::now();
        let mut rx = meter.backend(wado.retrieve_series("S1", "SE1", None)).await.unwrap();
        // From the head's flush until the client is ready to read the body: the late
        // wake, then parsing the head and starting the reader. That part of the body
        // delay is before any download starts, so it cannot be download. On this
        // single-threaded runtime nothing else runs between the flush and here.
        let flushed_at = head_flushed.lock().unwrap().expect("the server flushed the head");
        let before_body = micros(flushed_at.elapsed());
        while let Some(item) = meter.backend(rx.recv()).await {
            item.unwrap();
        }
        let (dw, rows, _) = filed(&meter);
        let body_delay = body_delay_us.load(std::sync::atomic::Ordering::Relaxed);
        // The rest of the delay is download, less however late a busy host starts the
        // reader. Charged to the server instead, download would be close to zero, so half
        // of the rest tells the two apart without a guess at that lateness.
        assert!(
            dw.download_us >= body_delay.saturating_sub(before_body) / 2,
            "slow body is download: {} µs, of a {body_delay} µs body delay with {before_body} µs before reading began",
            dw.download_us
        );
        // The server phase is the request until the head's flush, then the late wake: at
        // most `before_body` after the flush. Charging the body wait to the server adds
        // it on top, which shows whenever the wake is shorter than the delay. A wake as
        // long as the delay leaves this run unable to tell the two apart.
        let to_flush = micros(flushed_at.saturating_duration_since(requested));
        assert!(
            dw.server_us <= to_flush + before_body + SLACK_US,
            "server {} µs vs {to_flush} µs to the head's flush and {before_body} µs after it",
            dw.server_us
        );
        assert_eq!(rows.rows[0].path, "/studies/S1/series/SE1");
        assert_eq!(rows.rows[0].outcome, "ok");

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(80))
                    .set_body_raw(multipart("slow_head", &["1.2.3.1"], true),
                        "multipart/related; type=\"application/dicom\"; boundary=slow_head"),
            )
            .mount(&server)
            .await;
        let wado = WadoClient::new(&test_cfg(server.uri(), None));
        let meter = OpMeter::start();
        let mut rx = meter.backend(wado.retrieve_series("S1", "SE1", None)).await.unwrap();
        while let Some(item) = meter.backend(rx.recv()).await {
            item.unwrap();
        }
        let (dw, _, _) = filed(&meter);
        assert!(dw.server_us >= 70_000, "slow headers are server: {}", dw.server_us);
        assert!(dw.download_us < dw.server_us, "download {} vs server {}", dw.download_us, dw.server_us);
    }

    /// A 503 answered on the second attempt is one request with one retry and
    /// a retry pause.
    #[tokio::test]
    async fn a_retried_query_is_one_request_with_a_retry_pause() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies"))
            .respond_with(ResponseTemplate::new(503)) // no Retry-After: the 100 ms fallback
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/studies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"0020000D": {"vr": "UI", "Value": ["1.2.3"]}},
            ])))
            .with_priority(2)
            .mount(&server)
            .await;

        let qido = QidoClient::new(&test_cfg(server.uri(), None));
        let meter = OpMeter::start();
        meter.backend(qido.query_studies(&[], &[], None)).await.unwrap();

        let (dw, rows, _) = filed(&meter);
        assert_eq!((dw.requests, dw.retries), (1, 1));
        assert!(dw.retry_us >= 90_000, "retry pause {}", dw.retry_us);
        let row = &rows.rows[0];
        assert_eq!((row.retries, row.status, row.outcome.as_str()), (1, Some(200), "ok"));
    }

    /// A reader whose receiver is dropped mid-stream files its request as
    /// aborted.
    #[tokio::test]
    async fn a_retrieve_dropped_mid_stream_is_filed_as_aborted() {
        const BOUNDARY: &str = "dropped";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut buf).await.unwrap();
                head.extend_from_slice(&buf[..n]);
            }
            let rsp_head = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: multipart/related; type=\"application/dicom\"; boundary={BOUNDARY}\r\n\
                 Transfer-Encoding: chunked\r\n\r\n"
            );
            sock.write_all(rsp_head.as_bytes()).await.unwrap();
            // More parts than the reader's channel holds, then silence.
            let uids: Vec<String> = (0..8).map(|i| format!("1.2.3.{i}")).collect();
            let uids: Vec<&str> = uids.iter().map(String::as_str).collect();
            sock.write_all(&http_chunk(&multipart(BOUNDARY, &uids, false))).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let wado = WadoClient::new(&test_cfg(format!("http://{addr}"), None));
        let meter = OpMeter::start();
        let mut rx = meter.backend(wado.retrieve_series("S1", "SE1", None)).await.unwrap();
        meter.backend(rx.recv()).await.unwrap().unwrap();
        drop(rx);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while meter.finished_requests() == 0 {
            assert!(tokio::time::Instant::now() < deadline, "the reader never filed its request");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (_, rows, _) = filed(&meter);
        assert_eq!(rows.rows[0].outcome, "aborted");
    }

    /// A patient's name in a QIDO-RS query shows as the parameter name only.
    #[tokio::test]
    async fn query_values_outside_the_allow_list_are_not_shown() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        let qido = QidoClient::new(&test_cfg(server.uri(), None));
        let meter = OpMeter::start();
        let filters = [(Tag(0x0010, 0x0010), "Doe^John".to_string()), (Tag(0x0008, 0x0060), "RTDOSE".to_string())];
        meter.backend(qido.query_studies(&filters, &[], None)).await.unwrap();

        let (_, rows, _) = filed(&meter);
        assert_eq!(rows.rows[0].path, "/studies?00100010&00080060=RTDOSE");
    }

    fn qido_listing() -> ResponseTemplate {
        ResponseTemplate::new(200)
            // Long enough for the second caller to arrive while it is in flight.
            .set_delay(Duration::from_millis(200))
            .set_body_json(json!([
                {"00080016": {"vr": "UI", "Value": ["1.2.840.10008.5.1.4.1.1.2"]},
                 "00080018": {"vr": "UI", "Value": ["1.2.3.1"]}},
            ]))
    }

    /// A parallel retrieve's pre-fetch and a SOP-class listing of the same
    /// series, running at once, share one QIDO-RS query.
    #[tokio::test]
    async fn an_overlapping_retrieve_and_listing_share_one_query() {
        let server = MockServer::start().await;
        let boundary = "shared_boundary";
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances"))
            .respond_with(qido_listing())
            .expect(1)
            .mount(&server)
            .await;
        let mut body = format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").into_bytes();
        body.extend_from_slice(&make_dicom_part("1.2.3.1"));
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances/1.2.3.1"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                body,
                &format!("multipart/related; type=\"application/dicom\"; boundary={boundary}"),
            ))
            .mount(&server)
            .await;

        let config = Arc::new(test_cfg(server.uri(), Some(1)));
        let qido = Arc::new(QidoClient::new(&config));
        let wado = Arc::new(WadoClient::new(&config));
        let pool = FairPool::new(config.max_parallel_connections, config.acquire_timeout());
        let listings = InstanceListings::default();
        let id = InstanceId::Series { study_uid: "S1".to_string(), series_uid: "SE1".to_string() };

        let (rx, inventory) = tokio::join!(
            retrieve(&config, &qido, &wado, &pool, &listings, &id, None),
            list_sop_classes(&qido, &listings, &id, None),
        );
        let inventory = inventory.unwrap();
        assert_eq!(inventory.sop_classes, ["1.2.840.10008.5.1.4.1.1.2"]);
        assert_eq!(inventory.instances, 1);
        let mut rx = rx.unwrap();
        assert_eq!(rx.recv().await.unwrap().unwrap().sop_instance_uid, "1.2.3.1");
        assert!(rx.recv().await.is_none());
        assert!(listings.lock().is_empty(), "a finished query stays behind");
        // Dropping the server verifies the single QIDO-RS request.
    }

    /// Only overlapping callers share: a listing asked for after the last one
    /// finished queries afresh, and different credentials never share.
    #[tokio::test]
    async fn listings_are_not_reused_after_they_finish_or_across_tokens() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances"))
            .respond_with(qido_listing())
            .expect(4)
            .mount(&server)
            .await;

        let config = Arc::new(test_cfg(server.uri(), None));
        let qido = Arc::new(QidoClient::new(&config));
        let listings = InstanceListings::default();
        let id = InstanceId::Series { study_uid: "S1".to_string(), series_uid: "SE1".to_string() };

        list_sop_classes(&qido, &listings, &id, None).await.unwrap();
        list_sop_classes(&qido, &listings, &id, None).await.unwrap();
        let (a, b) = tokio::join!(
            list_sop_classes(&qido, &listings, &id, Some("alice")),
            list_sop_classes(&qido, &listings, &id, Some("bob")),
        );
        a.unwrap();
        b.unwrap();
    }
}
