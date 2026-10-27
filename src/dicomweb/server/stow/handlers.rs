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
//! Axum route handler for STOW-RS (PS3.18 §6.6).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use axum::{
    body::Body,
    extract::{ConnectInfo, Extension, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use tracing::{error, info, warn};

use std::sync::{Mutex, PoisonError};

use tokio::sync::mpsc;

use crate::{
    audit::context::{InstanceIds, TransferAudit},
    backend::{BackendTrait, InstanceData, ReadAheadBudget, Stored, STREAM_BATCH},
    dicomweb::part10::parse_part,
    dicomweb::server::{
        auth::{verified_identity, AuthToken, VerifiedIdentity},
        perf::meter_of,
        wado::bulk::{bulk_uris, ListenerScheme, MountPath},
    },
    dimse::scp::pdu::{audit_ids, extract_transfer_uids},
    perf::OpMeter,
    error::GatewayError,
    tui::state::{SubscriptionEvent, TransferEntry, TransferProtocol},
    AppState,
};

/// What the transfer log, the subscription event and the response need about an
/// instance once its outcome is known. Kept in parse order, so the backend's
/// outcomes — which come back in the same order — pair up by index.
struct StowMeta {
    sop_class_uid: String,
    sop_instance_uid: String,
    study_instance_uid: String,
    series_instance_uid: String,
    bytes: u64,
    /// Patient, study and accession for the audit record; empty when nothing
    /// is audited.
    ids: InstanceIds,
}

/// Parse the multipart body, handing each instance to `instances` as it arrives.
///
/// The body is parsed **as it arrives** and each instance goes to the backend
/// while the next is still being received, so a multi-gigabyte STOW-RS is never
/// buffered whole: `budget` bounds what is held between the parse and the store,
/// and the channel's depth bounds the rest.
///
/// Only the File Meta group of each part is decoded and the dataset bytes are
/// forwarded verbatim in their **original** transfer syntax (the backends
/// store/propose that syntax faithfully). Study/Series UIDs for the subscription
/// event and transfer log come from an early-terminating token read that stops
/// long before PixelData.
///
/// Returns the instances handed on. With `audit`, the patient and accession
/// are read from the same header region as the UIDs.
async fn parse_instances(
    content_type: &str,
    body: Body,
    instances: mpsc::Sender<InstanceData>,
    metas: &Mutex<Vec<StowMeta>>,
    budget: &ReadAheadBudget,
    audit: bool,
) -> Result<usize, GatewayError> {
    let mut mp = multer::Multipart::new(body.into_data_stream(), boundary_of(content_type)?);
    let mut parsed = 0usize;

    while let Some(field) = mp
        .next_field()
        .await
        .map_err(|e| GatewayError::Config(format!("Multipart read error: {e}")))?
    {
        let part = field
            .bytes()
            .await
            .map_err(|e| GatewayError::Config(format!("Failed to read part: {e}")))?;

        let data = parse_part(part)
            .map_err(|e| GatewayError::DicomParse(format!("Not a valid DICOM file: {e}")))?;
        let head = data.payload.head(crate::dimse::scp::pdu::TRANSFER_UID_PROBE).unwrap_or_default();
        let (study_instance_uid, series_instance_uid) = extract_transfer_uids(&head, &data.transfer_syntax);
        let ids = if audit { audit_ids(&head, &data.transfer_syntax) } else { InstanceIds::default() };

        // Held against the budget until the backend is done with it, so a client
        // uploading faster than the backend stores cannot grow the gateway.
        let bytes = data
            .payload
            .bytes()
            .map_err(|e| GatewayError::Config(format!("Failed to read part: {e}")))?;
        let data = InstanceData { payload: budget.admit(bytes).await.into(), ..data };

        // Before the send: an outcome must never arrive without its metadata.
        metas.lock().unwrap_or_else(PoisonError::into_inner).push(StowMeta {
            sop_class_uid: data.sop_class_uid.clone(),
            sop_instance_uid: data.sop_instance_uid.clone(),
            study_instance_uid,
            series_instance_uid,
            bytes: data.payload.len(),
            ids,
        });
        parsed += 1;
        if instances.send(data).await.is_err() {
            break; // the backend stopped taking instances
        }
    }

    Ok(parsed)
}

/// multer::parse_boundary only accepts multipart/form-data; DICOM STOW-RS uses
/// multipart/related, so the boundary parameter is taken directly.
fn boundary_of(content_type: &str) -> Result<String, GatewayError> {
    content_type
        .split(';')
        .find_map(|part| {
            let part = part.trim();
            part.strip_prefix("boundary=")
                .map(|b| b.trim_matches('"').to_string())
        })
        .ok_or_else(|| GatewayError::Config("Missing boundary in Content-Type".to_string()))
}

/// An instance refused before it reached the backend.
struct Rejected {
    sop_class_uid: String,
    sop_instance_uid: String,
    reason: u16,
    why: String,
    ids: InstanceIds,
}

/// Failure Reason (0008,1197) for data that cannot be processed.
const CANNOT_UNDERSTAND: u16 = 0xC000;
/// Failure Reason for a backend that failed to store.
const PROCESSING_FAILURE: u16 = 0x0110;
/// Failure Reason for a backend out of resources.
const OUT_OF_RESOURCES: u16 = 0xA700;

/// The Failure Reason a backend's error stands for.
fn failure_reason(error: &anyhow::Error) -> u16 {
    for cause in error.chain() {
        if let Some(GatewayError::DimseStatus(status)) = cause.downcast_ref::<GatewayError>()
            && status & 0xFF00 == 0xA700
        {
            return OUT_OF_RESOURCES;
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>()
            && matches!(io.kind(), std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded)
        {
            return OUT_OF_RESOURCES;
        }
    }
    PROCESSING_FAILURE
}

/// Bulk parts held while their JSON datasets wait for the rest. Kept apart
/// from the read-ahead budget: those parts are freed only once their instance
/// is complete, so waiting on the budget for more of them could never end.
const MAX_PENDING_BULK: usize = 1 << 30;

/// A JSON dataset waiting for its bulk data.
struct PendingJson {
    value: serde_json::Value,
    /// Resolved `BulkDataURI`s, each with the parts it needs: one, or for
    /// compressed pixel data, one per frame.
    refs: Vec<(String, usize)>,
}

/// Parse a JSON STOW-RS body (PS3.18 §10.5.1.2): JSON parts holding arrays
/// of datasets, and bulk data parts named by `Content-Location`. Each
/// instance is converted to Part-10 (Explicit VR Little Endian, or the syntax
/// of its compressed pixel data) and handed on as soon as all its bulk data
/// has arrived.
async fn parse_json_instances(
    content_type: &str,
    request_url: &reqwest::Url,
    body: Body,
    instances: mpsc::Sender<InstanceData>,
    metas: &Mutex<Vec<StowMeta>>,
    rejected: &Mutex<Vec<Rejected>>,
    budget: &ReadAheadBudget,
) -> Result<usize, GatewayError> {
    use crate::dicomweb::json::{bulk_refs, BulkPart};
    use std::collections::HashMap;

    let resolve = |uri: &str| request_url.join(uri.trim()).map(|u| u.to_string()).unwrap_or_else(|_| uri.to_string());
    let mut mp = multer::Multipart::new(body.into_data_stream(), boundary_of(content_type)?);
    let mut pending: Vec<PendingJson> = Vec::new();
    let mut bulk: HashMap<String, BulkPart> = HashMap::new();
    let mut pending_bytes = 0usize;
    let mut handed_on = 0usize;

    let reject = |value: &serde_json::Value, why: String| {
        let uid = |tag: &str| value[tag]["Value"][0].as_str().unwrap_or_default().to_string();
        warn!(sop_instance = %uid("00080018"), reason = %why, "STOW-RS: JSON instance refused");
        rejected.lock().unwrap_or_else(PoisonError::into_inner).push(Rejected {
            sop_class_uid: uid("00080016"),
            sop_instance_uid: uid("00080018"),
            reason: CANNOT_UNDERSTAND,
            why,
            ids: InstanceIds::from_json(value),
        });
    };

    let mut finished = false;
    while !finished {
        let field = mp
            .next_field()
            .await
            .map_err(|e| GatewayError::Config(format!("Multipart read error: {e}")))?;
        match field {
            None => finished = true,
            Some(field) => {
                let part_type = field
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| crate::dicomweb::media::media_ranges(v).into_iter().next());
                let location = field
                    .headers()
                    .get(header::CONTENT_LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(&resolve);
                let data = field
                    .bytes()
                    .await
                    .map_err(|e| GatewayError::Config(format!("Failed to read part: {e}")))?;
                let media_type = part_type.as_ref().map_or("application/octet-stream", |t| t.media_type.as_str());
                if media_type == "application/dicom+json" || media_type == "application/json" {
                    let value: serde_json::Value = serde_json::from_slice(&data)
                        .map_err(|e| GatewayError::DicomParse(format!("A JSON part is not JSON: {e}")))?;
                    let datasets = match value {
                        serde_json::Value::Array(items) => items,
                        object @ serde_json::Value::Object(_) => vec![object],
                        _ => return Err(GatewayError::DicomParse("A JSON part is neither a dataset nor an array".into())),
                    };
                    for value in datasets {
                        let frames = crate::dicomweb::json::number_of_frames_json(&value);
                        let refs = bulk_refs(&value)
                            .into_iter()
                            .map(|r| {
                                // Compressed pixel data comes as one part per frame.
                                let parts = if r.path.top_level_tag() == Some(crate::dicomweb::json::PIXEL_DATA) { frames } else { 1 };
                                (resolve(&r.uri), parts)
                            })
                            .collect();
                        pending.push(PendingJson { value, refs });
                    }
                } else {
                    let Some(location) = location else {
                        return Err(GatewayError::DicomParse("A bulk data part has no Content-Location".into()));
                    };
                    pending_bytes += data.len();
                    if pending_bytes > MAX_PENDING_BULK {
                        return Err(GatewayError::DicomParse(format!(
                            "More than {MAX_PENDING_BULK} bytes of bulk data wait for their datasets"
                        )));
                    }
                    let entry = bulk.entry(location).or_insert_with(|| BulkPart {
                        parts: Vec::new(),
                        media_type: media_type.to_string(),
                        transfer_syntax: part_type.as_ref().and_then(|t| t.transfer_syntax.clone()),
                    });
                    entry.parts.push(data);
                }
            }
        }

        // Hand on every dataset whose bulk data is complete; at the end,
        // every dataset, the incomplete ones to fail with their reason.
        let mut i = 0;
        while i < pending.len() {
            let ready = pending[i].refs.iter().all(|(uri, parts)| {
                bulk.get(uri).is_some_and(|b| b.is_native() || b.parts.len() >= *parts)
            });
            if !(ready || finished) {
                i += 1;
                continue;
            }
            let PendingJson { value, refs } = pending.remove(i);
            let lookup = |uri: &str| bulk.get(&resolve(uri)).cloned();
            match crate::dicomweb::json::from_json(value.clone(), lookup).and_then(crate::dicomweb::json::FromJson::into_instance) {
                Ok(data) => {
                    for (uri, _) in &refs {
                        if let Some(part) = bulk.remove(uri) {
                            pending_bytes -= part.parts.iter().map(bytes::Bytes::len).sum::<usize>();
                        }
                    }
                    let meta_uid = |tag| crate::dicomweb::json::uid_in_json(&value, tag);
                    let payload = data.payload.bytes().map_err(GatewayError::Io)?;
                    let data = InstanceData { payload: budget.admit(payload).await.into(), ..data };
                    metas.lock().unwrap_or_else(PoisonError::into_inner).push(StowMeta {
                        sop_class_uid: data.sop_class_uid.clone(),
                        sop_instance_uid: data.sop_instance_uid.clone(),
                        study_instance_uid: meta_uid("0020000D"),
                        series_instance_uid: meta_uid("0020000E"),
                        bytes: data.payload.len(),
                        ids: InstanceIds::from_json(&value),
                    });
                    handed_on += 1;
                    if instances.send(data).await.is_err() {
                        return Ok(handed_on);
                    }
                }
                Err(e) => reject(&value, format!("{e:#}")),
            }
        }
    }
    Ok(handed_on)
}

/// The STOW-RS response (PS3.18 §10.5.3): the Referenced SOP Sequence of what
/// was stored, the Failed SOP Sequence with a Failure Reason for the rest,
/// and Retrieve URLs where the service base is known.
fn stow_response(
    base: Option<&str>,
    stored: &[StowMeta],
    failed: &[(String, String, u16)],
) -> serde_json::Value {
    use serde_json::json;
    let ui = |v: &str| json!({"vr": "UI", "Value": [v]});
    let mut doc = serde_json::Map::new();
    let studies: std::collections::BTreeSet<&str> = stored.iter().map(|m| m.study_instance_uid.as_str()).collect();
    if let (Some(base), [study]) = (base, studies.iter().copied().collect::<Vec<_>>().as_slice()) {
        doc.insert("00081190".into(), json!({"vr": "UR", "Value": [format!("{base}/studies/{study}")]}));
    }
    if !stored.is_empty() {
        let items: Vec<serde_json::Value> = stored
            .iter()
            .map(|m| {
                let mut item = serde_json::Map::new();
                item.insert("00081150".into(), ui(&m.sop_class_uid));
                item.insert("00081155".into(), ui(&m.sop_instance_uid));
                if let Some(base) = base {
                    item.insert("00081190".into(), json!({"vr": "UR", "Value": [format!(
                        "{base}/studies/{}/series/{}/instances/{}",
                        m.study_instance_uid, m.series_instance_uid, m.sop_instance_uid
                    )]}));
                }
                serde_json::Value::Object(item)
            })
            .collect();
        doc.insert("00081199".into(), json!({"vr": "SQ", "Value": items}));
    }
    if !failed.is_empty() {
        let items: Vec<serde_json::Value> = failed
            .iter()
            .map(|(class, sop, reason)| {
                json!({
                    "00081150": ui(class),
                    "00081155": ui(sop),
                    "00081197": {"vr": "US", "Value": [reason]}
                })
            })
            .collect();
        doc.insert("00081198".into(), json!({"vr": "SQ", "Value": items}));
    }
    serde_json::Value::Object(doc)
}

// ─── Route handler ────────────────────────────────────────────────────────────

/// `POST /dicomweb/studies`
#[allow(clippy::too_many_arguments)]
pub async fn store_instances(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    Extension(mount): Extension<MountPath>,
    identity: Option<Extension<VerifiedIdentity>>,
    scheme: Option<Extension<ListenerScheme>>,
    meter: Option<Extension<OpMeter>>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    info!("STOW-RS: store instances");
    let meter = meter_of(meter);
    let caller = verified_identity(identity).caller(&addr);

    let peer_addr = addr.to_string();
    let token = auth.as_ref().map(|t| t.0.as_str());

    let content_type = match headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        Some(ct) => ct.to_string(),
        None => return (StatusCode::BAD_REQUEST, "Missing Content-Type header").into_response(),
    };
    // The multipart's `type` says what the parts are.
    let json = match crate::dicomweb::media::media_ranges(&content_type)
        .first()
        .and_then(|r| r.part_type.clone())
        .as_deref()
    {
        None | Some("application/dicom") => false,
        Some("application/dicom+json") | Some("application/json") => true,
        Some(other) => {
            return (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("STOW-RS takes application/dicom or application/dicom+json parts, not {other}\n"),
            )
                .into_response();
        }
    };
    // `[frontend.dicomweb] encoding` may leave only one of the two.
    let allowed = if json { state.encoding.json() } else { state.encoding.binary() };
    if !allowed {
        let (other, this) = if json { ("application/dicom", "application/dicom+json") } else { ("application/dicom+json", "application/dicom") };
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("This frontend takes {other} parts only, not {this}\n"),
        )
            .into_response();
    }
    // Where the response's Retrieve URLs point; they are left out when the
    // request does not say.
    let base = bulk_uris(&state, &headers, &uri, scheme, &mount).ok().map(|u| u.base().to_string());
    let request_url = reqwest::Url::parse(&format!("{}{}", base.as_deref().unwrap_or("http://localhost"), uri.path()))
        .unwrap_or_else(|_| reqwest::Url::parse("http://localhost/").expect("static URL"));

    // Parsing, storing and collecting the outcomes all run at once: the first
    // C-STORE leaves the gateway while the client is still uploading.
    let (instances_tx, instances_rx) = mpsc::channel::<InstanceData>(1);
    let (outcomes_tx, mut outcomes_rx) = mpsc::channel::<anyhow::Result<Stored>>(STREAM_BATCH);
    let budget = ReadAheadBudget::new();
    let metas: Mutex<Vec<StowMeta>> = Mutex::new(Vec::new());
    let rejected: Mutex<Vec<Rejected>> = Mutex::new(Vec::new());

    let transfer_audit = state.gateway.audit().map(|ctx| {
        TransferAudit::inbound(ctx, caller, state.backend.audit_node(), state.backend.audit_credential(token))
    });
    let receive = async {
        let started = Instant::now();
        let parsed = if json {
            parse_json_instances(&content_type, &request_url, body, instances_tx, &metas, &rejected, &budget).await
        } else {
            parse_instances(&content_type, body, instances_tx, &metas, &budget, transfer_audit.is_some()).await
        };
        (parsed, started.elapsed())
    };
    let store = meter.backend(state.backend.store_stream(instances_rx, outcomes_tx, token));
    let collect = async {
        let mut outcomes = Vec::new();
        while let Some(outcome) = outcomes_rx.recv().await {
            outcomes.push(outcome);
        }
        outcomes
    };
    let ((parsed, receiving), (), outcomes) = tokio::join!(receive, store, collect);
    // Receiving and storing overlap, so this is the upload's own wall time and
    // the two together can cover more than the request took.
    meter.add_receive(receiving);

    let metas = metas.into_inner().unwrap_or_else(PoisonError::into_inner);
    let rejected = rejected.into_inner().unwrap_or_else(PoisonError::into_inner);
    match parsed {
        Ok(0) if rejected.is_empty() => {
            return (StatusCode::BAD_REQUEST, "No DICOM instances found in request body")
                .into_response()
        }
        // Nothing was stored before the body went wrong: the client hears about
        // the body, not about a partial store.
        Err(e) if outcomes.iter().all(|o| o.is_err()) && rejected.is_empty() => {
            error!(error = %e, "Failed to parse STOW-RS request body");
            return e.into_response();
        }
        Err(e) => warn!(error = %e, parsed = metas.len(),
                        "STOW-RS request body broke off after some instances were stored"),
        Ok(n) => info!(count = n, rejected = rejected.len(), "Parsed {n} DICOM instances for STOW-RS"),
    }

    let mut succeeded: Vec<StowMeta> = Vec::new();
    let mut failed: Vec<(String, String, u16)> = rejected
        .into_iter()
        .map(|r| {
            info!(sop_instance = %r.sop_instance_uid, why = %r.why, "STOW-RS: instance not stored");
            if let Some(audit) = &transfer_audit {
                audit.add(&r.ids, &r.sop_class_uid, false, false);
            }
            (r.sop_class_uid, r.sop_instance_uid, r.reason)
        })
        .collect();

    for (meta, outcome) in metas.into_iter().zip(outcomes) {
        if let Some(audit) = &transfer_audit {
            audit.add(&meta.ids, &meta.sop_class_uid, outcome.is_ok(), true);
        }
        match outcome {
            Ok(stored) => {
                meter.instance(&meta.sop_class_uid, &meta.sop_instance_uid);
                meter.bytes(meta.bytes);
                // A dropped duplicate is answered as stored, but changed
                // nothing: no change-feed entry, no subscription notification.
                if stored == Stored::New {
                    info!(sop_instance = %meta.sop_instance_uid, "STOW-RS: stored instance");
                    state.gateway.emit_subscription_event(SubscriptionEvent {
                        study_uid: meta.study_instance_uid.clone(),
                        series_uid: meta.series_instance_uid.clone(),
                        sop_uid: meta.sop_instance_uid.clone(),
                        patient_update: false,
                    });
                } else {
                    info!(sop_instance = %meta.sop_instance_uid, "STOW-RS: instance already stored; copy dropped");
                }
                state.gateway.push_incoming(TransferEntry {
                    seq: 0, // numbered on push
                    sop_instance_uid: meta.sop_instance_uid.clone(),
                    sop_class_uid: meta.sop_class_uid.clone(),
                    study_instance_uid: meta.study_instance_uid.clone(),
                    series_instance_uid: meta.series_instance_uid.clone(),
                    peer_aet: String::new(),
                    peer_addr: peer_addr.clone(),
                    incoming: true,
                    protocol: TransferProtocol::DicomWeb,
                    time: SystemTime::now(),
                });
                succeeded.push(meta);
            }
            Err(e) => {
                warn!(sop_instance = %meta.sop_instance_uid, error = %e, "STOW-RS: failed to store instance");
                failed.push((meta.sop_class_uid, meta.sop_instance_uid, failure_reason(&e)));
            }
        }
    }

    if let Some(audit) = &transfer_audit {
        audit.complete();
    }

    let status = if failed.is_empty() {
        StatusCode::OK
    } else if succeeded.is_empty() {
        StatusCode::CONFLICT
    } else {
        StatusCode::ACCEPTED
    };
    let doc = stow_response(base.as_deref(), &succeeded, &failed);
    (status, [(header::CONTENT_TYPE, "application/dicom+json")], doc.to_string()).into_response()
}
