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
//! Unified retrieve → deliver pipeline shared by SEND-RS and C-MOVE.
//!
//! `execute_push` drives one or more retrieve calls and delivers every returned
//! instance to the chosen `PushDelivery` target.  Callers supply the scope list:
//! for SEND-RS, this is the result of a prior `backend.find()`; for C-MOVE, it
//! is the single identifier dataset from the C-MOVE-RQ acting as a synthetic
//! one-element scope list.

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{anyhow, Context};
use bytes::Bytes;
use dicom_core::Tag;
use dicom_object::InMemDicomObject;
use dicom_ul::association::CloseSocket;
use dicom_ul::ClientAssociation;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{
    backend::{Backend, BackendTrait, InstanceData, InstanceId, RetrieveOptions, SendResult, SendStatus},
    config::DimseClientConfig,
    dicomweb::client::stow::StowClient,
    dimse::scp::pdu::{decode_dataset, encode_dataset, extract_transfer_uids},
    dimse::scu::{
        client::{establish_association_cstore, establish_association_cstore_tls},
        cstore::execute_cstore,
    },
    dimse::STORAGE_SOP_CLASSES,
    perf::OpMeter,
    tui::{state::{TransferEntry, TransferProtocol}, GatewayState},
};

const STUDY_UID_TAG:  Tag = Tag(0x0020, 0x000D);
const SERIES_UID_TAG: Tag = Tag(0x0020, 0x000E);
const SOP_UID_TAG:    Tag = Tag(0x0008, 0x0018);

// ── Delivery target ───────────────────────────────────────────────────────────

/// How retrieved instances should be forwarded to the remote destination.
#[allow(clippy::large_enum_variant)]
pub enum PushDelivery {
    /// Forward each instance to a DICOMweb STOW-RS endpoint.
    StowRs {
        client: StowClient,
    },
    /// Forward each instance to a DICOM destination via C-STORE.
    DimseCStore {
        cfg: DimseClientConfig,
        gateway: Arc<GatewayState>,
        /// `Some((aet, msg_id))` when acting as a C-MOVE SCP sub-operation;
        /// `None` for SEND-RS origin-server use.
        move_originator: Option<(String, u16)>,
        dest_aet: String,
        dest_addr: String,
    },
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Retrieve all instances in `matches` and deliver them via `delivery`.
///
/// `matches` is a slice of DICOM scope objects (from `backend.find()` or
/// synthesised from a C-MOVE identifier).  Each element drives one
/// `backend.retrieve()` call; the retrieve expands naturally to all instances
/// within that scope (Study / Series / Instance level).
///
/// `level` controls how `extract_scope` interprets each match object.
///
/// Both delivery modes stream: each instance is forwarded as soon as it
/// arrives from the retrieve stream, so delivery overlaps the backend
/// download. For DIMSE C-STORE delivery, the SOP classes for association
/// negotiation come from backend metadata (`list_sop_classes`), falling back
/// to the standard storage SOP-class list; the outbound connection is opened
/// only after the first instance arrives (an empty retrieve never opens a
/// connection).
///
/// `on_progress` is called after every delivered (or failed) instance with the
/// current running counters. `meter` collects the backend wait, the delivery
/// time and the delivered instances for the Performance tab.
pub async fn execute_push(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    delivery: PushDelivery,
    token: Option<&str>,
    meter: &OpMeter,
    mut on_progress: impl FnMut(SendResult) + Send,
) -> SendResult {
    let is_instance_level = matches!(level.to_ascii_uppercase().as_str(), "IMAGE" | "INSTANCE");
    let mut result = SendResult {
        status:    SendStatus::Pending,
        // For instance-level scopes we know the count upfront; otherwise unknown.
        remaining: if is_instance_level { matches.len() as u16 } else { 0 },
        ..Default::default()
    };

    match delivery {
        PushDelivery::StowRs { client } => {
            push_stow(backend, matches, level, &client, token, meter, &mut result, &mut on_progress).await;
        }

        PushDelivery::DimseCStore { cfg, gateway, move_originator, dest_aet, dest_addr } => {
            push_dimse_streaming(
                backend, matches, level, &cfg, &gateway, move_originator,
                &dest_aet, &dest_addr, token, meter, &mut result, &mut on_progress,
            ).await;
        }
    }

    // Determine terminal status.  Empty find/retrieve → Failure (per Supplement 248).
    // C-MOVE callers apply their own status rules on top of the returned counters.
    result.status = if result.completed > 0 && result.failed == 0 && result.warning == 0 {
        SendStatus::Success
    } else if result.completed > 0 {
        SendStatus::Warning
    } else {
        SendStatus::Failure
    };

    result
}

// ── STOW-RS delivery ──────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn push_stow(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    client: &StowClient,
    token: Option<&str>,
    meter: &OpMeter,
    result: &mut SendResult,
    on_progress: &mut impl FnMut(SendResult),
) {
    for obj in matches {
        let scope = match extract_scope(obj, level) {
            Some(s) => s,
            None => {
                warn!("execute_push: match missing UIDs, skipping");
                result.failed += 1;
                result.remaining = result.remaining.saturating_sub(1);
                on_progress(result.clone());
                continue;
            }
        };

        let mut rx = match meter.backend(backend.retrieve(&scope, token, &RetrieveOptions::default())).await {
            Ok(rx) => rx,
            Err(e) => {
                warn!(error = %e, "execute_push: retrieve failed");
                result.failed += 1;
                result.remaining = result.remaining.saturating_sub(1);
                on_progress(result.clone());
                continue;
            }
        };

        while let Some(chunk) = meter.backend(rx.recv()).await {
            let data = match chunk {
                Ok(d) => d,
                Err(e) => {
                    warn!(error = %e, "execute_push: retrieve stream error");
                    result.failed = result.failed.saturating_add(crate::error::GatewayError::failed_instances(&e));
                    on_progress(result.clone());
                    continue;
                }
            };

            let sop = data.sop_instance_uid.clone();
            // The SEND-RS destination is a third party named per request, not the
            // configured backend, so it gets the client's own token — never the
            // backend's fallback `auth_token`.
            match meter.delivery_async(client.store_instance(&data, token)).await {
                Ok(()) => {
                    info!(sop = %sop, "execute_push: delivered via STOW-RS");
                    result.completed += 1;
                    meter.instance(&data.sop_class_uid, &sop);
                    meter.bytes(data.payload.len());
                    meter.first();
                }
                Err(e) => {
                    warn!(sop = %sop, error = %e, "execute_push: STOW delivery failed");
                    result.failed += 1;
                    result.failed_uids.push(sop);
                }
            }
            result.remaining = result.remaining.saturating_sub(1);
            on_progress(result.clone());
        }
    }
}

// ── DIMSE C-STORE delivery ────────────────────────────────────────────────────

/// Flattens the per-scope retrieve receivers into one instance stream.
/// Scope errors (missing UIDs, failed retrieve) and stream errors are counted
/// into `failed`; `next` only ever yields successfully retrieved instances.
struct InstanceStream<'a> {
    backend: &'a Backend,
    matches: std::slice::Iter<'a, InMemDicomObject>,
    level: &'a str,
    token: Option<&'a str>,
    meter: &'a OpMeter,
    rx: Option<mpsc::Receiver<anyhow::Result<InstanceData>>>,
}

impl<'a> InstanceStream<'a> {
    fn new(
        backend: &'a Backend,
        matches: &'a [InMemDicomObject],
        level: &'a str,
        token: Option<&'a str>,
        meter: &'a OpMeter,
    ) -> Self {
        Self { backend, matches: matches.iter(), level, token, meter, rx: None }
    }

    async fn next(&mut self, failed: &mut u16) -> Option<InstanceData> {
        loop {
            let meter = self.meter;
            if let Some(rx) = &mut self.rx {
                match meter.backend(rx.recv()).await {
                    Some(Ok(data)) => return Some(data),
                    Some(Err(e)) => {
                        warn!(error = %e, "execute_push: retrieve stream error");
                        *failed = failed.saturating_add(crate::error::GatewayError::failed_instances(&e));
                    }
                    None => self.rx = None,
                }
                continue;
            }
            let obj = self.matches.next()?;
            match extract_scope(obj, self.level) {
                None => {
                    warn!("execute_push: match missing UIDs, skipping");
                    *failed += 1;
                }
                Some(scope) => match meter.backend(self.backend.retrieve(&scope, self.token, &RetrieveOptions::default())).await {
                    Ok(rx) => self.rx = Some(rx),
                    Err(e) => {
                        warn!(error = %e, "execute_push: retrieve failed");
                        *failed += 1;
                    }
                },
            }
        }
    }
}

/// SOP-class / transfer-syntax pairs to propose for the outbound association.
///
/// Preferred: the distinct SOP classes reported by the backend's metadata
/// (`list_sop_classes`, one QIDO-RS query for the DICOMweb backend), each
/// proposed with the first instance's transfer syntax (every proposed context
/// also offers Explicit VR LE as an alternative). Fallback when the backend
/// has no cheap listing: the base list — the standard storage SOP-class list,
/// the operator's `extra_sop_classes`, and the classes the DIMSE backend
/// learned. The first instance's own class comes first, so the association's
/// context limit never leaves it out. An instance whose class still has no
/// accepted context is delivered over a supplementary association (see
/// `push_dimse_one`).
async fn negotiate_sop_pairs(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    token: Option<&str>,
    first: &InstanceData,
    extra_sop_classes: &[String],
) -> Vec<(String, String)> {
    let mut classes: Vec<String> = Vec::new();
    let mut listed = true;
    for obj in matches {
        let Some(scope) = extract_scope(obj, level) else { continue };
        match backend.list_sop_classes(&scope, token).await {
            Ok(Some(mut c)) => classes.append(&mut c),
            Ok(None) => { listed = false; break; }
            Err(e) => {
                warn!(error = %e, "execute_push: SOP-class listing failed; proposing standard storage classes");
                listed = false;
                break;
            }
        }
    }

    let listed = listed && !classes.is_empty();
    let mut ordered = vec![first.sop_class_uid.clone()];
    if listed {
        ordered.extend(classes);
    } else {
        ordered.extend(STORAGE_SOP_CLASSES.iter().map(|c| c.to_string()));
        ordered.extend(extra_sop_classes.iter().map(|c| c.trim().to_string()));
        ordered.extend(backend.learned_sop_classes());
    }
    let mut seen = std::collections::HashSet::new();
    let pairs: Vec<(String, String)> = ordered
        .into_iter()
        .filter(|c| !c.is_empty() && seen.insert(c.clone()))
        .map(|c| (c, first.transfer_syntax.clone()))
        .collect();
    info!(contexts = pairs.len(), source = if listed { "listed" } else { "base" },
          "execute_push: C-STORE storage negotiation");
    pairs
}

/// Stream instances from the backend to a DIMSE destination.
///
/// The first instance is awaited *before* connecting, so an empty retrieve
/// never opens a connection. Association negotiation uses backend metadata
/// instead of the (not yet retrieved) instances; each subsequent instance is
/// delivered as it arrives, overlapping the backend download.
#[allow(clippy::too_many_arguments)]
async fn push_dimse_streaming(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    cfg: &DimseClientConfig,
    gateway: &Arc<GatewayState>,
    move_originator: Option<(String, u16)>,
    dest_aet: &str,
    dest_addr: &str,
    token: Option<&str>,
    meter: &OpMeter,
    result: &mut SendResult,
    on_progress: &mut impl FnMut(SendResult),
) {
    let mut stream = InstanceStream::new(backend, matches, level, token, meter);

    let Some(first) = stream.next(&mut result.failed).await else {
        on_progress(result.clone());
        return;
    };

    let sop_pairs = meter.backend(negotiate_sop_pairs(
        backend, matches, level, token, &first, &cfg.extra_sop_classes,
    )).await;
    let tok = token.map(String::from);
    let orig = move_originator.as_ref().map(|(a, m)| (a.as_str(), *m));

    // TLS and plain associations carry different socket types, hence the two
    // arms; both feed the same generic delivery loop.
    if cfg.use_tls_enabled() {
        match tokio::task::block_in_place(|| meter.delivery(|| establish_association_cstore_tls(cfg, &sop_pairs, tok.as_deref()))) {
            Ok(assoc) => return deliver_stream(
                assoc, first, &mut stream, cfg, tok.as_deref(), gateway, orig, dest_aet, dest_addr, meter, result, on_progress,
            ).await,
            Err(e) => warn!(error = %e, "execute_push: C-STORE TLS association failed"),
        }
    } else {
        match tokio::task::block_in_place(|| meter.delivery(|| establish_association_cstore(cfg, &sop_pairs, tok.as_deref()))) {
            Ok(assoc) => return deliver_stream(
                assoc, first, &mut stream, cfg, tok.as_deref(), gateway, orig, dest_aet, dest_addr, meter, result, on_progress,
            ).await,
            Err(e) => warn!(error = %e, "execute_push: C-STORE association failed"),
        }
    }

    // Association failed: count the peeked instance and drain the rest.
    result.failed += 1;
    while stream.next(&mut result.failed).await.is_some() {
        result.failed += 1;
    }
    on_progress(result.clone());
}

/// Deliver the peeked first instance and everything the stream still yields.
#[allow(clippy::too_many_arguments)]
async fn deliver_stream<S: Read + Write + CloseSocket>(
    mut assoc: ClientAssociation<S>,
    first: InstanceData,
    stream: &mut InstanceStream<'_>,
    cfg: &DimseClientConfig,
    token: Option<&str>,
    gateway: &Arc<GatewayState>,
    move_originator: Option<(&str, u16)>,
    dest_aet: &str,
    dest_addr: &str,
    meter: &OpMeter,
    result: &mut SendResult,
    on_progress: &mut impl FnMut(SendResult),
) {
    let mut msg_id: u16 = 1;
    let mut next = Some(first);
    while let Some(data) = next.take() {
        tokio::task::block_in_place(|| push_dimse_one(
            &mut assoc, data, msg_id, cfg, token, gateway, move_originator, dest_aet, dest_addr, meter,
            result, on_progress,
        ));
        msg_id = msg_id.wrapping_add(1);
        next = stream.next(&mut result.failed).await;
    }
    let _ = tokio::task::block_in_place(|| meter.delivery(|| assoc.release()));
}

/// Deliver one instance via C-STORE on an established association.
/// Runs inside `tokio::task::block_in_place` so it may call synchronous I/O.
#[allow(clippy::too_many_arguments)]
fn push_dimse_one<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    data: InstanceData,
    msg_id: u16,
    cfg: &DimseClientConfig,
    token: Option<&str>,
    gateway: &Arc<GatewayState>,
    move_originator: Option<(&str, u16)>,
    dest_aet: &str,
    dest_addr: &str,
    meter: &OpMeter,
    result: &mut SendResult,
    on_progress: &mut impl FnMut(SendResult),
) {
    let sop_class = data.sop_class_uid;
    let sop_inst  = data.sop_instance_uid.clone();
    let data_ts   = data.transfer_syntax;
    let raw_bytes = match data.payload.bytes() {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!(error = %e, sop = %sop_inst, "execute_push: cannot read instance");
            result.failed += 1;
            result.failed_uids.push(sop_inst);
            result.remaining = result.remaining.saturating_sub(1);
            on_progress(result.clone());
            return;
        }
    };

    // Extract study / series UIDs for TUI display (best-effort, early-stop read).
    let (study_uid, series_uid) = extract_transfer_uids(&raw_bytes, &data_ts);

    // Look up the accepted presentation context for this SOP class.
    let pc_info = assoc.presentation_contexts().iter()
        .find(|pc| pc.abstract_syntax == sop_class)
        .map(|pc| (pc.id, pc.transfer_syntax.clone()));

    let outcome = match pc_info {
        Some((pc_id, negotiated_ts)) => transcode(raw_bytes, &data_ts, &negotiated_ts)
            .and_then(|bytes| send_cstore(assoc, pc_id, &sop_class, &sop_inst, bytes, msg_id, move_originator, meter)),
        // The up-front proposal did not cover this class — the backend could
        // not list its classes, or the destination refused that context.
        // Propose exactly this instance's class on an association of its own
        // rather than dropping the instance.
        None => {
            info!(sop_class = %sop_class, sop = %sop_inst,
                  "execute_push: no accepted PC; delivering over a supplementary association");
            store_supplementary(cfg, token, &sop_class, &sop_inst, raw_bytes, &data_ts, move_originator, meter)
        }
    };

    match outcome {
        Ok(size) => {
            info!(sop = %sop_inst, "execute_push: delivered via C-STORE");
            result.completed += 1;
            meter.instance(&sop_class, &sop_inst);
            meter.bytes(size);
            meter.first();
            gateway.push_outgoing(TransferEntry {
                seq: gateway.next_seq(),
                sop_instance_uid: sop_inst,
                sop_class_uid: sop_class,
                study_instance_uid: study_uid,
                series_instance_uid: series_uid,
                peer_aet: dest_aet.to_string(),
                peer_addr: dest_addr.to_string(),
                incoming: false,
                protocol: TransferProtocol::Dimse,
                time: SystemTime::now(),
            });
        }
        Err(e) => {
            warn!(sop = %sop_inst, error = %e, "execute_push: C-STORE failed");
            result.failed += 1;
            result.failed_uids.push(sop_inst);
        }
    }

    result.remaining = result.remaining.saturating_sub(1);
    on_progress(result.clone());
}

/// Re-encode `bytes` from `from` to `to` when the two differ.
fn transcode(bytes: Bytes, from: &str, to: &str) -> anyhow::Result<Bytes> {
    if from == to {
        return Ok(bytes);
    }
    let obj = decode_dataset(&bytes, from).context("transcode failed")?;
    Ok(encode_dataset(&obj, to).context("transcode failed")?.into())
}

/// C-STORE one instance on `pc_id`; returns the bytes sent.
#[allow(clippy::too_many_arguments)]
fn send_cstore<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    sop_class: &str,
    sop_inst: &str,
    bytes: Bytes,
    msg_id: u16,
    move_originator: Option<(&str, u16)>,
    meter: &OpMeter,
) -> anyhow::Result<u64> {
    let size = bytes.len() as u64;
    meter.delivery(|| execute_cstore(assoc, pc_id, sop_class, sop_inst, bytes, msg_id, move_originator))?;
    Ok(size)
}

/// Deliver one instance over an association proposing only its own class.
#[allow(clippy::too_many_arguments)]
fn store_supplementary(
    cfg: &DimseClientConfig,
    token: Option<&str>,
    sop_class: &str,
    sop_inst: &str,
    raw_bytes: Bytes,
    data_ts: &str,
    move_originator: Option<(&str, u16)>,
    meter: &OpMeter,
) -> anyhow::Result<u64> {
    let pairs = [(sop_class.to_string(), data_ts.to_string())];
    if cfg.use_tls_enabled() {
        let assoc = meter.delivery(|| establish_association_cstore_tls(cfg, &pairs, token))?;
        store_and_release(assoc, sop_class, sop_inst, raw_bytes, data_ts, move_originator, meter)
    } else {
        let assoc = meter.delivery(|| establish_association_cstore(cfg, &pairs, token))?;
        store_and_release(assoc, sop_class, sop_inst, raw_bytes, data_ts, move_originator, meter)
    }
}

fn store_and_release<S: Read + Write + CloseSocket>(
    mut assoc: ClientAssociation<S>,
    sop_class: &str,
    sop_inst: &str,
    raw_bytes: Bytes,
    data_ts: &str,
    move_originator: Option<(&str, u16)>,
    meter: &OpMeter,
) -> anyhow::Result<u64> {
    let outcome = assoc.presentation_contexts().iter()
        .find(|pc| pc.abstract_syntax == sop_class)
        .map(|pc| (pc.id, pc.transfer_syntax.clone()))
        .ok_or_else(|| anyhow!("destination does not accept SOP class {sop_class}"))
        .and_then(|(pc_id, ts)| {
            let bytes = transcode(raw_bytes, data_ts, &ts)?;
            send_cstore(&mut assoc, pc_id, sop_class, sop_inst, bytes, 1, move_originator, meter)
        });
    let _ = meter.delivery(|| assoc.release());
    outcome
}

// ── Helpers ───────────────────────────────────────────────────────────────────

pub(crate) fn extract_scope(obj: &InMemDicomObject, level: &str) -> Option<InstanceId> {
    let study_uid = extract_uid(obj, STUDY_UID_TAG)?;
    match level.to_ascii_uppercase().as_str() {
        "IMAGE" | "INSTANCE" => {
            let series_uid = extract_uid(obj, SERIES_UID_TAG)?;
            let sop_uid    = extract_uid(obj, SOP_UID_TAG)?;
            Some(InstanceId::Instance { study_uid, series_uid, sop_uid })
        }
        "SERIES" => {
            let series_uid = extract_uid(obj, SERIES_UID_TAG)?;
            Some(InstanceId::Series { study_uid, series_uid })
        }
        _ => Some(InstanceId::Study { study_uid }),
    }
}

fn extract_uid(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    obj.element_opt(tag)
        .ok()
        .flatten()
        .and_then(|e| e.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}


#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_ul::association::server::ServerAssociationOptions;
    use dicom_ul::pdu::{PDataValue, PDataValueType, Pdu};

    use crate::config::{DimseClientConfig, RetrieveMethod};
    use crate::dimse::scu::encode::{build_c_store_rsp, parse_c_store_rq_command};
    use crate::dimse::{IMPLICIT_VR_LE, STORAGE_SOP_CLASSES};
    use crate::tui::state::{GatewayConfig, GatewayState};

    use super::*;

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

    fn test_gateway() -> Arc<GatewayState> {
        GatewayState::new(GatewayConfig {
            config_name: "test".to_string(),
            dimse_scp: None,
            dicomweb_frontend: None,
            dicomweb_frontend_path: None,
            dimse_tls: false,
            dicomweb_tls: false,
            frontend_tls_cert: None,
            dimse_scu: None,
            dicomweb_backend: None,
            archive: None,
            auth_enabled: false,
            fhir_frontend_path: None,
            fhir_remote_endpoint: None,
            sop_classes_learned: false,
            sop_classes_negotiation: false,
        })
    }

    fn dest_cfg(port: u16) -> DimseClientConfig {
        DimseClientConfig {
            host: "127.0.0.1".to_string(),
            port,
            calling_ae_title: "GATEWAY".to_string(),
            called_ae_title: "DEST-SCP".to_string(),
            max_connections: 1,
            acquire_timeout_secs: 300,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            retrieve_method: RetrieveMethod::CGet,
            move_aet: None,
            move_port: None,
            extra_sop_classes: Vec::new(),
        }
    }

    fn ct_instance(sop_uid: &str) -> InstanceData {
        InstanceData {
            sop_class_uid: CT_STORAGE.to_string(),
            sop_instance_uid: sop_uid.to_string(),
            transfer_syntax: IMPLICIT_VR_LE.to_string(),
            payload: Default::default(),
        }
    }

    fn study_identifier(study_uid: &str) -> InMemDicomObject {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(
            STUDY_UID_TAG,
            VR::UI,
            PrimitiveValue::Str(study_uid.to_string()),
        ));
        obj
    }

    const PRIVATE_STORAGE: &str = "1.2.826.0.1.3680043.2.1234.5.1";

    fn stream_backend(rx: Option<mpsc::Receiver<anyhow::Result<InstanceData>>>) -> Backend {
        Backend::Test {
            echo_ok: true,
            find_result: Arc::new(Mutex::new(vec![])),
            find_fail: false,
            retrieve_result: Arc::new(Mutex::new(vec![])),
            store_calls: Arc::new(Mutex::new(vec![])),
            retrieve_stream: Arc::new(Mutex::new(rx)),
            retrieve_options: Default::default(),
        }
    }

    /// Minimal C-STORE SCP destination: accepts `associations` associations,
    /// each served on its own thread (a supplementary association opens while
    /// the main one is still up), responds to every C-STORE-RQ with success,
    /// counts received instances.
    fn start_cstore_dest(associations: usize) -> (u16, Arc<Mutex<usize>>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(Mutex::new(0usize));
        let count_clone = Arc::clone(&count);

        let handle = std::thread::spawn(move || {
            let sessions: Vec<_> = (0..associations)
                .map(|_| {
                    let (stream, _) = listener.accept().unwrap();
                    let count = Arc::clone(&count_clone);
                    std::thread::spawn(move || serve_cstore_association(stream, &count))
                })
                .collect();
            for session in sessions {
                session.join().unwrap();
            }
        });

        (port, count, handle)
    }

    fn serve_cstore_association(stream: std::net::TcpStream, count: &Mutex<usize>) {
        let mut opts = ServerAssociationOptions::new()
            .ae_title("DEST-SCP")
            .accept_any()
            .promiscuous(true);
        for &sc in STORAGE_SOP_CLASSES {
            opts = opts.with_abstract_syntax(sc);
        }
        let mut assoc = opts.establish(stream).unwrap();
        let mut pending_cmd: Vec<u8> = Vec::new();
        loop {
            match assoc.receive() {
                Ok(Pdu::PData { data }) => {
                    for pdv in &data {
                        if pdv.value_type == PDataValueType::Command {
                            pending_cmd.extend_from_slice(&pdv.data);
                            if pdv.is_last {
                                let pc_id = pdv.presentation_context_id;
                                if let Ok((sop_class, sop_instance, msg_id)) =
                                    parse_c_store_rq_command(&pending_cmd)
                                {
                                    *count.lock().unwrap() += 1;
                                    let rsp = build_c_store_rsp(&sop_class, &sop_instance, msg_id, 0x0000);
                                    let _ = assoc.send(&Pdu::PData {
                                        data: vec![PDataValue {
                                            presentation_context_id: pc_id,
                                            value_type: PDataValueType::Command,
                                            is_last: true,
                                            data: rsp,
                                        }],
                                    });
                                }
                                pending_cmd.clear();
                            }
                        }
                    }
                }
                Ok(Pdu::ReleaseRQ) => { let _ = assoc.send(&Pdu::ReleaseRP); break; }
                _ => break,
            }
        }
    }

    /// Without a class listing from the backend the association proposes the
    /// standard list plus the first instance's class. A later instance of a
    /// class outside that set is delivered over an association of its own
    /// rather than counted as failed.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_instance_outside_the_negotiated_set_goes_over_a_supplementary_association() {
        let (dest_port, dest_count, dest_handle) = start_cstore_dest(2);

        let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(2);
        tx.send(Ok(ct_instance("1.2.3.4.100"))).await.unwrap();
        tx.send(Ok(InstanceData { sop_class_uid: PRIVATE_STORAGE.to_string(), ..ct_instance("1.2.3.4.101") }))
            .await.unwrap();
        drop(tx);

        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(dest_port),
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: format!("127.0.0.1:{dest_port}"),
        };
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            execute_push(&stream_backend(Some(rx)), &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), |_| {}),
        )
        .await
        .expect("delivery hung");

        assert_eq!((result.completed, result.failed), (2, 0));
        dest_handle.join().unwrap();
        assert_eq!(*dest_count.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn the_fallback_proposal_includes_the_configured_extra_classes() {
        let pairs = negotiate_sop_pairs(
            &stream_backend(None), &[study_identifier("1.2.3")], "STUDY", None,
            &ct_instance("1.2.3.4.100"), &[format!(" {PRIVATE_STORAGE} ")],
        ).await;
        assert!(pairs.contains(&(PRIVATE_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())), "{pairs:?}");
        assert!(pairs.contains(&(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())));
    }

    /// Pins the streaming behaviour: the destination must receive the first
    /// instance while the retrieve stream is still open. The feeder releases
    /// the second instance only after the destination has counted the first —
    /// a drain-first implementation deadlocks here and trips the timeout.
    #[tokio::test(flavor = "multi_thread")]
    async fn dimse_delivery_streams_instances_as_they_arrive() {
        let (dest_port, dest_count, dest_handle) = start_cstore_dest(1);

        let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(1);
        let backend = Backend::Test {
            echo_ok: true,
            find_result: Arc::new(Mutex::new(vec![])),
            find_fail: false,
            retrieve_result: Arc::new(Mutex::new(vec![])),
            store_calls: Arc::new(Mutex::new(vec![])),
            retrieve_stream: Arc::new(Mutex::new(Some(rx))),
            retrieve_options: Default::default(),
        };

        let count_for_feeder = Arc::clone(&dest_count);
        tokio::spawn(async move {
            tx.send(Ok(ct_instance("1.2.3.4.100"))).await.unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while *count_for_feeder.lock().unwrap() < 1 {
                assert!(Instant::now() < deadline, "destination never received the first instance");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tx.send(Ok(ct_instance("1.2.3.4.101"))).await.unwrap();
            // tx drops here — stream ends only after the gated second send.
        });

        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(dest_port),
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: format!("127.0.0.1:{dest_port}"),
        };

        let result = tokio::time::timeout(
            Duration::from_secs(15),
            execute_push(&backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), |_| {}),
        )
        .await
        .expect("delivery deadlocked — instances were drained before connecting");

        assert_eq!(result.completed, 2);
        assert_eq!(result.failed, 0);
        dest_handle.join().unwrap();
        assert_eq!(*dest_count.lock().unwrap(), 2);
    }

    /// An empty retrieve must not open a connection (nothing listens on the
    /// port, so any connection attempt would fail the association and show up
    /// as a Failure status with failed > 0).
    #[tokio::test(flavor = "multi_thread")]
    async fn dimse_delivery_empty_retrieve_never_connects() {
        let backend = Backend::Test {
            echo_ok: true,
            find_result: Arc::new(Mutex::new(vec![])),
            find_fail: false,
            retrieve_result: Arc::new(Mutex::new(vec![])),
            store_calls: Arc::new(Mutex::new(vec![])),
            retrieve_stream: Arc::new(Mutex::new(None)),
            retrieve_options: Default::default(),
        };
        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(1), // port 1 — a connection attempt would fail loudly
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: "127.0.0.1:1".to_string(),
        };
        let result = execute_push(
            &backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), |_| {},
        ).await;
        assert_eq!(result.completed, 0);
        assert_eq!(result.failed, 0, "no connection may be attempted for an empty retrieve");
    }
}
