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
//! DIMSE SCU backend: reach a PACS via C-ECHO / C-FIND / C-GET / C-MOVE / C-STORE.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;
use dicom_ul::association::{CloseSocket, SyncAssociation};
use dicom_ul::ClientAssociation;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

use crate::config::{aet_implied_port, DimseClientConfig, DimseService, RetrieveMethod};
use crate::error::GatewayError;
use crate::dimse::scu::{
    cfind::{execute_cfind, find_study_root_pc},
    cget::{execute_cget_with, find_study_root_get_pc, CGetOutcome, CGetResult},
    client::{
        establish_association, establish_association_cget, establish_association_cget_tls,
        establish_association_cmove, establish_association_cmove_tls,
        establish_association_cstore, establish_association_cstore_tls,
        establish_association_echo, establish_association_echo_tls, establish_association_tls,
    },
    cmove::{execute_cmove_with, find_study_root_move_pc},
    contexts::{StorageContexts, MAX_PRESENTATION_CONTEXTS},
    cstore::execute_cstore,
    echo::execute_cecho,
    encode::{encode_empty, encode_identifier_dataset, encode_str, encode_uid},
};
use crate::dimse::scp::pdu::transcode_dataset;
use crate::dimse::STORAGE_SOP_CLASSES;

use super::learned::{LearnedClasses, RecoveryRecord};
use super::{FindQuery, InstanceData, InstanceId, RetrieveOptions};

impl From<CGetResult> for InstanceData {
    fn from(r: CGetResult) -> Self {
        Self {
            sop_class_uid: r.sop_class_uid,
            sop_instance_uid: r.sop_instance_uid,
            transfer_syntax: r.transfer_syntax_uid,
            payload: r.dataset_bytes.into(),
        }
    }
}

/// Take an outbound-association permit, giving up after
/// `acquire_timeout_secs`.
///
/// A permit is held for a whole operation — including an entire C-GET/C-MOVE
/// transfer — so a queued caller can otherwise wait for minutes with no way to
/// surface back-pressure. Failing with a clear error lets the frontend answer
/// the peer instead of hanging.
///
/// Unlike the DICOMWeb retrieve pool, this one needs no fair-share leases: each
/// operation takes exactly one permit, so FIFO already shares it evenly between
/// operations. Only the unbounded wait needed fixing.
async fn acquire_permit(
    config: &DimseClientConfig,
    semaphore: &Arc<Semaphore>,
) -> Result<OwnedSemaphorePermit> {
    let acquire = Arc::clone(semaphore).acquire_owned();
    match config.acquire_timeout() {
        Some(limit) => tokio::time::timeout(limit, acquire)
            .await
            .map_err(|_| anyhow::Error::new(GatewayError::BackendBusy(format!(
                "no outbound DIMSE association free after {}s (all {} in use)",
                limit.as_secs(),
                config.max_connections,
            ))))?
            .map_err(|e| anyhow!("connection semaphore closed: {e}")),
        None => acquire.await.map_err(|e| anyhow!("connection semaphore closed: {e}")),
    }
}

pub(super) async fn echo(
    config: &Arc<DimseClientConfig>,
    semaphore: &Arc<Semaphore>,
) -> Result<()> {
    let _permit = acquire_permit(config, semaphore).await?;
    let cfg = Arc::clone(config);
    tokio::task::spawn_blocking(move || -> Result<()> {
        // No client request stands behind an echo, so the configured token is
        // the only credential available — a PACS that requires one would
        // otherwise reject the probe and look unreachable.
        let token = cfg.auth_token.as_deref();
        if cfg.use_tls_enabled() {
            do_echo(establish_association_echo_tls(&cfg, token)?)
        } else {
            do_echo(establish_association_echo(&cfg, token)?)
        }
    })
    .await??;
    Ok(())
}

pub(super) async fn find(
    config: &Arc<DimseClientConfig>,
    semaphore: &Arc<Semaphore>,
    query: &FindQuery,
    token: Option<&str>,
) -> Result<Vec<InMemDicomObject>> {
    let permit = acquire_permit(config, semaphore).await?;
    let cfg = Arc::clone(config);
    let tok = token.map(String::from);
    // Re-encode identifier to IMPLICIT_VR_LE bytes for execute_cfind.
    let mut id_bytes = Vec::new();
    let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
    query.identifier.write_dataset_with_ts(&mut id_bytes, &ts)
        .map_err(|e| anyhow!("Failed to encode C-FIND identifier: {e}"))?;
    tokio::task::spawn_blocking(move || -> Result<Vec<InMemDicomObject>> {
        let _permit = permit;
        if cfg.use_tls_enabled() {
            do_cfind(establish_association_tls(&cfg, tok.as_deref())?, id_bytes)
        } else {
            do_cfind(establish_association(&cfg, tok.as_deref())?, id_bytes)
        }
    })
    .await?
}

/// Places the learned classes have: what the base list — Study Root GET, the
/// built-in storage classes and `extra_sop_classes` — leaves of the
/// association.
pub(super) fn learned_capacity(config: &DimseClientConfig) -> usize {
    base_contexts(config, &[]).remaining()
}

/// What a C-GET proposes when the requester did not say what it can receive:
/// the built-in storage classes, the configured extras, then the learned
/// classes, most recently needed first, until the association is full.
fn base_contexts(config: &DimseClientConfig, learned: &[String]) -> StorageContexts {
    let mut contexts = StorageContexts::new(1);
    for class in STORAGE_SOP_CLASSES {
        contexts.add_class(class);
    }
    for class in config.extra_sop_classes.iter().chain(learned) {
        contexts.add_class(class);
    }
    contexts
}

/// What a C-GET proposes for a requester that named its classes. It was held
/// to 128 contexts with at least one Q/R context of its own, so its classes
/// and Study Root GET always fit.
fn requester_contexts(classes: &[String]) -> StorageContexts {
    let mut contexts = StorageContexts::new(1);
    for class in classes {
        contexts.add_class(class);
    }
    contexts
}

pub(super) async fn retrieve(
    config: &Arc<DimseClientConfig>,
    semaphore: &Arc<Semaphore>,
    learned: &Arc<LearnedClasses>,
    id: &InstanceId,
    token: Option<&str>,
    options: &RetrieveOptions,
) -> Result<mpsc::Receiver<Result<InstanceData>>> {
    let method = config.effective_retrieve_method()
        .ok_or_else(|| super::service_disabled("DIMSE", "C-GET and C-MOVE"))?;
    let permit = acquire_permit(config, semaphore).await?;
    let cfg = Arc::clone(config);
    let learned = Arc::clone(learned);
    let tok = token.map(String::from);
    let id = id.clone();
    let requester = options.storage_classes.clone();
    // Bounded channel: each instance is forwarded as its C-STORE sub-operation
    // arrives, and its acknowledgement waits for the send — a slow consumer
    // throttles the PACS via DIMSE flow control. Errors (association setup,
    // mid-transfer failures) are delivered as channel items.
    let (tx, rx) = mpsc::channel(4);
    // The channel depth is in instances; the budget also caps it in bytes, so
    // a series of large RT Doses is not held four deep.
    let budget = super::ReadAheadBudget::new();
    tokio::task::spawn_blocking(move || {
        // Connection cap held for the whole transfer, recovery included.
        let _permit = permit;
        let mut forward = |r: CGetResult| {
            let CGetResult { sop_class_uid, sop_instance_uid, transfer_syntax_uid, dataset_bytes } = r;
            let dataset = budget.admit_blocking(dataset_bytes.into());
            tx.blocking_send(Ok(InstanceData {
                sop_class_uid,
                sop_instance_uid,
                transfer_syntax: transfer_syntax_uid,
                payload: dataset.into(),
            }))
            .is_ok()
        };
        let outcome: Result<()> = (|| {
            match method {
                RetrieveMethod::CGet => cget_retrieve(
                    &cfg, &learned, &id, tok.as_deref(), requester.as_deref(), &mut forward,
                ),
                RetrieveMethod::CMove => {
                    let move_aet = cfg.move_aet.clone().ok_or_else(|| {
                        anyhow!("retrieve_method = \"c_move\" requires move_aet")
                    })?;
                    let move_port = cfg.move_port
                        .or_else(|| aet_implied_port(&move_aet))
                        .ok_or_else(|| anyhow!(
                            "C-MOVE: move_port not set and move_aet does not encode a port"
                        ))?;
                    let id_bytes = instance_id_to_bytes(&id);
                    if cfg.use_tls_enabled() {
                        do_cmove_streaming(establish_association_cmove_tls(&cfg, tok.as_deref())?, id_bytes, &move_aet, move_port, forward)
                    } else {
                        do_cmove_streaming(establish_association_cmove(&cfg, tok.as_deref())?, id_bytes, &move_aet, move_port, forward)
                    }
                }
            }
        })();
        if let Err(e) = outcome {
            let _ = tx.blocking_send(Err(e));
        }
    });
    Ok(rx)
}

/// Deliver a whole batch of instances over **one** C-STORE association.
///
/// The association proposes the deduplicated (SOP class, transfer syntax)
/// pairs of the batch; each instance is sent with an incrementing message ID
/// and gets its own outcome. A failed association fails every instance; a
/// failed sub-operation fails only that instance.
pub(super) async fn store_batch(
    config: &Arc<DimseClientConfig>,
    semaphore: &Arc<Semaphore>,
    instances: &[InstanceData],
    token: Option<&str>,
) -> Vec<Result<()>> {
    if instances.is_empty() {
        return Vec::new();
    }
    let n = instances.len();
    let all_err = |msg: String| -> Vec<Result<()>> {
        (0..n).map(|_| Err(anyhow!("{msg}"))).collect()
    };

    let _permit = match acquire_permit(config, semaphore).await {
        Ok(p) => p,
        Err(e) => return all_err(e.to_string()),
    };
    let cfg = Arc::clone(config);
    let tok = token.map(String::from);

    let mut sop_pairs: Vec<(String, String)> = instances
        .iter()
        .map(|i| (i.sop_class_uid.clone(), i.transfer_syntax.clone()))
        .collect();
    sop_pairs.sort();
    sop_pairs.dedup();

    let items: Vec<InstanceData> = instances.to_vec(); // Bytes clones — no payload copy

    let joined = tokio::task::spawn_blocking(move || -> Vec<Result<()>> {
        // TLS and plain associations carry different socket types, hence the
        // two arms; both feed the same generic delivery loop.
        if cfg.use_tls_enabled() {
            match establish_association_cstore_tls(&cfg, &sop_pairs, tok.as_deref()) {
                Ok(assoc) => deliver_batch(assoc, items),
                Err(e) => (0..n).map(|_| Err(anyhow!("C-STORE TLS association failed: {e}"))).collect(),
            }
        } else {
            match establish_association_cstore(&cfg, &sop_pairs, tok.as_deref()) {
                Ok(assoc) => deliver_batch(assoc, items),
                Err(e) => (0..n).map(|_| Err(anyhow!("C-STORE association failed: {e}"))).collect(),
            }
        }
    })
    .await;

    joined.unwrap_or_else(|e| all_err(format!("C-STORE batch task failed: {e}")))
}

/// Send every instance of a batch over one established association.
fn deliver_batch<S>(mut assoc: ClientAssociation<S>, items: Vec<InstanceData>) -> Vec<Result<()>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let mut outcomes = Vec::with_capacity(items.len());
    for (idx, instance) in items.into_iter().enumerate() {
        // Prefer the presentation context negotiated for this instance's
        // transfer syntax; distinct syntaxes of one SOP class propose
        // distinct contexts.
        let contexts = assoc.presentation_contexts();
        let pc = contexts
            .iter()
            .find(|pc| {
                pc.abstract_syntax == instance.sop_class_uid
                    && pc.transfer_syntax == instance.transfer_syntax
            })
            .or_else(|| contexts.iter().find(|pc| pc.abstract_syntax == instance.sop_class_uid))
            .map(|pc| (pc.id, pc.transfer_syntax.clone()));
        let outcome = match pc {
            None => Err(anyhow!("No presentation context for {}", instance.sop_class_uid)),
            Some((pc_id, accepted_ts)) => instance.payload.bytes()
                .map_err(|e| anyhow!("Cannot read instance {}: {e}", instance.sop_instance_uid))
                .and_then(|bytes| transcode_dataset(bytes, &instance.transfer_syntax, &accepted_ts))
                .and_then(|bytes| execute_cstore(
                    &mut assoc,
                    pc_id,
                    &instance.sop_class_uid,
                    &instance.sop_instance_uid,
                    bytes,
                    (idx as u16).wrapping_add(1),
                    None,
                )
                .map_err(anyhow::Error::from)),
        };
        outcomes.push(outcome);
    }
    let _ = assoc.release();
    outcomes
}

pub(super) async fn store(
    config: &Arc<DimseClientConfig>,
    semaphore: &Arc<Semaphore>,
    instance: &InstanceData,
    token: Option<&str>,
) -> Result<()> {
    let _permit = acquire_permit(config, semaphore).await?;
    let cfg = Arc::clone(config);
    let tok = token.map(String::from);
    let sop_classes = vec![(
        instance.sop_class_uid.clone(),
        instance.transfer_syntax.clone(),
    )];
    let instance = instance.clone(); // no payload copy
    tokio::task::spawn_blocking(move || -> Result<()> {
        if cfg.use_tls_enabled() {
            do_cstore_single(establish_association_cstore_tls(&cfg, &sop_classes, tok.as_deref())?, &instance)
        } else {
            do_cstore_single(establish_association_cstore(&cfg, &sop_classes, tok.as_deref())?, &instance)
        }
    })
    .await??;
    Ok(())
}

// ── Association drivers ─────────────────────────────────────────────────────────

fn do_echo<S>(mut assoc: ClientAssociation<S>) -> Result<()>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    execute_cecho(&mut assoc, 1)?;
    let _ = assoc.abort();
    Ok(())
}

fn do_cfind<S>(mut assoc: ClientAssociation<S>, id_bytes: Vec<u8>) -> Result<Vec<InMemDicomObject>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let pc_id = find_study_root_pc(&assoc)?;
    let results = execute_cfind(&mut assoc, pc_id, 1, id_bytes)?;
    let _ = assoc.release();
    Ok(results)
}

// ── C-GET with recovery ─────────────────────────────────────────────────────────

/// Retrieve `id` by C-GET, proposing the requester's classes when it named
/// them and the base list otherwise.
///
/// A base-list C-GET the PACS finishes with failed sub-operations may have
/// lost instances of classes the list lacks: [`recover`] fetches those. A
/// requester's own list needs no recovery — an instance of any other class
/// could not be delivered to it anyway.
fn cget_retrieve(
    cfg: &DimseClientConfig,
    learned: &LearnedClasses,
    id: &InstanceId,
    token: Option<&str>,
    requester: Option<&[String]>,
    forward: &mut dyn FnMut(CGetResult) -> bool,
) -> Result<()> {
    let contexts = match requester {
        Some(classes) => {
            let contexts = requester_contexts(classes);
            info!(contexts = contexts.total(), source = "requester", "C-GET storage negotiation");
            contexts
        }
        None => {
            let learned_classes = learned.classes();
            let contexts = base_contexts(cfg, &learned_classes);
            info!(contexts = contexts.total(), source = "base", learned = learned_classes.len(),
                  "C-GET storage negotiation");
            contexts
        }
    };
    debug!(classes = %contexts.classes().join(", "), "C-GET proposed storage classes");

    let delivered: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    let mut tracking = |r: CGetResult| {
        if requester.is_none() {
            learned.needed(&r.sop_class_uid);
        }
        delivered.borrow_mut().insert(r.sop_instance_uid.clone());
        forward(r)
    };

    let request = CGetRequest { identifier: instance_id_to_bytes(id), per_instance: Vec::new() };
    let first = run_cget(cfg, &contexts, token, std::slice::from_ref(&request), &mut tracking)?[0];
    if first.failed == 0 {
        return if first.completed() {
            Ok(())
        } else {
            Err(GatewayError::DimseStatus(first.status).into())
        };
    }
    // Recovery takes an inventory by C-FIND, which the PACS may be configured
    // not to be asked.
    if requester.is_some() || !cfg.service_enabled(DimseService::CFind) {
        return failed_subops(first.failed);
    }
    recover(cfg, learned, id, token, &contexts, first.failed, &delivered, &mut tracking)
}

/// One C-GET-RQ identifier, and what to ask instead when the PACS refuses it
/// outright.
struct CGetRequest {
    identifier: Vec<u8>,
    /// One identifier per instance, for a PACS that answers a UID list with a
    /// failure and no sub-operations. Empty when there is no alternative.
    per_instance: Vec<Vec<u8>>,
}

/// Issue `requests` in turn on one C-GET association proposing `contexts`.
fn run_cget(
    cfg: &DimseClientConfig,
    contexts: &StorageContexts,
    token: Option<&str>,
    requests: &[CGetRequest],
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
) -> Result<Vec<CGetOutcome>> {
    if cfg.use_tls_enabled() {
        do_cget_requests(establish_association_cget_tls(cfg, contexts, token)?, requests, on_instance)
    } else {
        do_cget_requests(establish_association_cget(cfg, contexts, token)?, requests, on_instance)
    }
}

fn do_cget_requests<S>(
    mut assoc: ClientAssociation<S>,
    requests: &[CGetRequest],
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
) -> Result<Vec<CGetOutcome>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let pc_id = find_study_root_get_pc(&assoc)?;
    let mut message_id: u16 = 0;
    let mut outcomes = Vec::with_capacity(requests.len());
    for request in requests {
        message_id = message_id.wrapping_add(1);
        let outcome = execute_cget_with(&mut assoc, pc_id, message_id, request.identifier.clone(), on_instance)?;
        let refused = !outcome.completed() && outcome.received == 0 && outcome.failed == 0;
        if refused && !request.per_instance.is_empty() {
            info!(status = format!("0x{:04X}", outcome.status), instances = request.per_instance.len(),
                  "PACS refused a C-GET for a list of instances; asking for each one");
            for single in &request.per_instance {
                message_id = message_id.wrapping_add(1);
                outcomes.push(execute_cget_with(&mut assoc, pc_id, message_id, single.clone(), on_instance)?);
            }
        } else {
            outcomes.push(outcome);
        }
    }
    let _ = assoc.release();
    Ok(outcomes)
}

/// An instance the PACS holds for a retrieve's scope, from the inventory.
#[derive(Debug, Clone)]
struct InventoryItem {
    series_uid: String,
    sop_instance_uid: String,
    sop_class_uid: Option<String>,
}

/// After a base-list C-GET reported `failed` sub-operations: find what did not
/// arrive, and fetch the instances of classes the first association had not
/// proposed on an association proposing exactly those classes.
///
/// Instances already delivered are never asked for again. When the missing
/// instances' classes were all proposed, the failures are the PACS's own and
/// are reported as they are. Returns the failures still left.
#[allow(clippy::too_many_arguments)]
fn recover(
    cfg: &DimseClientConfig,
    learned: &LearnedClasses,
    id: &InstanceId,
    token: Option<&str>,
    proposed: &StorageContexts,
    failed: u16,
    delivered: &RefCell<HashSet<String>>,
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
) -> Result<()> {
    let inventory = match inventory(cfg, id, token) {
        Ok(items) => items,
        Err(e) => {
            warn!(failed, error = %e,
                  "C-GET failed sub-operations; recovery not possible, the inventory C-FIND failed");
            return failed_subops(failed);
        }
    };

    let missing: Vec<InventoryItem> = {
        let delivered = delivered.borrow();
        let mut seen = HashSet::new();
        inventory
            .into_iter()
            .filter(|i| !delivered.contains(&i.sop_instance_uid) && seen.insert(i.sop_instance_uid.clone()))
            .collect()
    };
    if missing.iter().any(|i| i.sop_class_uid.is_none()) {
        warn!(failed, missing = missing.len(),
              "C-GET failed sub-operations; recovery not possible, the PACS returned no SOPClassUID");
        return failed_subops(failed);
    }

    let class_of = |i: &InventoryItem| i.sop_class_uid.clone().unwrap_or_default();
    let unproposed: Vec<&InventoryItem> = missing.iter().filter(|i| !proposed.contains(&class_of(i))).collect();
    if unproposed.is_empty() {
        info!(failed, missing = missing.len(),
              "C-GET failed sub-operations of proposed SOP classes; nothing to recover");
        return failed_subops(failed);
    }

    let mut classes: Vec<String> = Vec::new();
    for item in &unproposed {
        let class = class_of(item);
        if !classes.contains(&class) {
            classes.push(class);
        }
    }

    let study_uid = scope_study_uid(id);
    for chunk in classes.chunks(MAX_PRESENTATION_CONTEXTS - 1) {
        let mut contexts = StorageContexts::new(1);
        for class in chunk {
            contexts.add_class(class);
        }
        let items: Vec<&InventoryItem> =
            unproposed.iter().copied().filter(|i| chunk.contains(&class_of(i))).collect();
        let requests = recovery_requests(study_uid, &items);
        if let Err(e) = run_cget(cfg, &contexts, token, &requests, on_instance) {
            warn!(error = %e, "Recovery C-GET failed");
            break;
        }
    }

    let delivered = delivered.borrow();
    let mut recovered_per_class: Vec<(&str, u64)> = Vec::new();
    for item in &unproposed {
        if delivered.contains(&item.sop_instance_uid) {
            let class = item.sop_class_uid.as_deref().unwrap_or_default();
            match recovered_per_class.iter_mut().find(|(c, _)| *c == class) {
                Some((_, n)) => *n += 1,
                None => recovered_per_class.push((class, 1)),
            }
        }
    }
    let recovered: u64 = recovered_per_class.iter().map(|(_, n)| n).sum();
    let still_failed = (failed as u64).max(missing.len() as u64).saturating_sub(recovered);
    for (class, instances) in &recovered_per_class {
        learned.learn(class, *instances);
    }

    info!(missing = missing.len(), unproposed_classes = %classes.join(", "), recovered, still_failed,
          "C-GET recovery of instances whose SOP class was not proposed");
    learned.record_recovery(RecoveryRecord {
        unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        scope_uid: scope_uid(id).to_string(),
        missing: missing.len() as u64,
        unproposed_classes: classes,
        recovered,
        still_failed,
    });

    failed_subops(u16::try_from(still_failed).unwrap_or(u16::MAX))
}

/// IMAGE-level C-GET identifiers for `items`, one per series, naming the
/// instances as a UID list (PS3.4 C.4.2.2.1) — with one identifier per
/// instance as the fallback.
fn recovery_requests(study_uid: &str, items: &[&InventoryItem]) -> Vec<CGetRequest> {
    let mut series: Vec<(&str, Vec<&str>)> = Vec::new();
    for item in items {
        match series.iter_mut().find(|(s, _)| *s == item.series_uid) {
            Some((_, uids)) => uids.push(&item.sop_instance_uid),
            None => series.push((&item.series_uid, vec![&item.sop_instance_uid])),
        }
    }
    series
        .into_iter()
        .map(|(series_uid, uids)| {
            let identifier = |uid_list: &str| encode_identifier_dataset(&[
                (0x0008, 0x0052, encode_str("IMAGE")),
                (0x0020, 0x000D, encode_uid(study_uid)),
                (0x0020, 0x000E, encode_uid(series_uid)),
                (0x0008, 0x0018, encode_uid(uid_list)),
            ]);
            CGetRequest {
                identifier: identifier(&uids.join("\\")),
                per_instance: if uids.len() > 1 { uids.iter().map(|uid| identifier(uid)).collect() } else { Vec::new() },
            }
        })
        .collect()
}

/// The instances the PACS holds for `id`, with their SOP classes: IMAGE level
/// for an instance or a series; SERIES level, then IMAGE level per series, for
/// a study — the Study Root model needs the series UID below study level.
fn inventory(cfg: &DimseClientConfig, id: &InstanceId, token: Option<&str>) -> Result<Vec<InventoryItem>> {
    if cfg.use_tls_enabled() {
        do_inventory(establish_association_tls(cfg, token)?, id)
    } else {
        do_inventory(establish_association(cfg, token)?, id)
    }
}

fn do_inventory<S>(mut assoc: ClientAssociation<S>, id: &InstanceId) -> Result<Vec<InventoryItem>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    const SERIES_UID: dicom_core::Tag = dicom_core::Tag(0x0020, 0x000E);
    const SOP_INSTANCE_UID: dicom_core::Tag = dicom_core::Tag(0x0008, 0x0018);
    const SOP_CLASS_UID: dicom_core::Tag = dicom_core::Tag(0x0008, 0x0016);

    let pc_id = find_study_root_pc(&assoc)?;
    let mut message_id: u16 = 0;
    let mut query = |assoc: &mut ClientAssociation<S>, identifier: Vec<u8>| {
        message_id = message_id.wrapping_add(1);
        execute_cfind(assoc, pc_id, message_id, identifier)
    };

    let (study_uid, series, sop_uid) = match id {
        InstanceId::Study { study_uid } => {
            let found = query(&mut assoc, encode_identifier_dataset(&[
                (0x0008, 0x0052, encode_str("SERIES")),
                (0x0020, 0x000D, encode_uid(study_uid)),
                (0x0020, 0x000E, encode_empty()),
            ]))?;
            let series: Vec<String> = found.iter().filter_map(|o| uid_of(o, SERIES_UID)).collect();
            (study_uid, series, None)
        }
        InstanceId::Series { study_uid, series_uid } => (study_uid, vec![series_uid.clone()], None),
        InstanceId::Instance { study_uid, series_uid, sop_uid } =>
            (study_uid, vec![series_uid.clone()], Some(sop_uid.as_str())),
    };

    let mut items = Vec::new();
    for series_uid in &series {
        let found = query(&mut assoc, encode_identifier_dataset(&[
            (0x0008, 0x0016, encode_empty()),
            (0x0008, 0x0018, sop_uid.map(encode_uid).unwrap_or_default()),
            (0x0008, 0x0052, encode_str("IMAGE")),
            (0x0020, 0x000D, encode_uid(study_uid)),
            (0x0020, 0x000E, encode_uid(series_uid)),
        ]))?;
        for obj in &found {
            let Some(sop_instance_uid) = uid_of(obj, SOP_INSTANCE_UID) else { continue };
            items.push(InventoryItem {
                series_uid: uid_of(obj, SERIES_UID).unwrap_or_else(|| series_uid.clone()),
                sop_instance_uid,
                sop_class_uid: uid_of(obj, SOP_CLASS_UID),
            });
        }
    }
    let _ = assoc.release();
    debug!(series = series.len(), instances = items.len(), "C-FIND inventory for recovery");
    Ok(items)
}

fn uid_of(obj: &InMemDicomObject, tag: dicom_core::Tag) -> Option<String> {
    obj.element_opt(tag)
        .ok()
        .flatten()
        .and_then(|e| e.to_str().ok().map(|s| s.trim_end_matches('\0').trim().to_string()))
        .filter(|s| !s.is_empty())
}

fn scope_study_uid(id: &InstanceId) -> &str {
    match id {
        InstanceId::Study { study_uid }
        | InstanceId::Series { study_uid, .. }
        | InstanceId::Instance { study_uid, .. } => study_uid,
    }
}

/// The most specific UID naming the scope.
fn scope_uid(id: &InstanceId) -> &str {
    match id {
        InstanceId::Study { study_uid } => study_uid,
        InstanceId::Series { series_uid, .. } => series_uid,
        InstanceId::Instance { sop_uid, .. } => sop_uid,
    }
}

/// A retrieve the PACS finished with failed sub-operations ends in an error
/// carrying their count, so the frontend reports the missing instances to its
/// own client instead of an unqualified success.
fn failed_subops(failed: u16) -> Result<()> {
    if failed == 0 {
        Ok(())
    } else {
        Err(GatewayError::SubOperationsFailed(failed).into())
    }
}

fn do_cmove_streaming<S, F>(
    mut assoc: ClientAssociation<S>,
    id_bytes: Vec<u8>,
    move_aet: &str,
    move_port: u16,
    on_instance: F,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ClientAssociation<S>: SyncAssociation<S>,
    F: FnMut(CGetResult) -> bool + Send,
{
    let pc_id = find_study_root_move_pc(&assoc)?;
    let failed = execute_cmove_with(&mut assoc, pc_id, 1, id_bytes, move_aet, move_port, on_instance)?;
    let _ = assoc.release();
    failed_subops(failed)
}

fn do_cstore_single<S>(mut assoc: ClientAssociation<S>, instance: &InstanceData) -> Result<()>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let InstanceData { sop_class_uid, sop_instance_uid, transfer_syntax, payload } = instance;
    let (pc_id, accepted_ts) = assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == *sop_class_uid)
        .map(|pc| (pc.id, pc.transfer_syntax.clone()))
        .ok_or_else(|| anyhow!("No presentation context for {sop_class_uid}"))?;
    let bytes = transcode_dataset(payload.bytes()?, transfer_syntax, &accepted_ts)?;
    execute_cstore(&mut assoc, pc_id, sop_class_uid, sop_instance_uid, bytes, 1, None)?;
    let _ = assoc.release();
    Ok(())
}

/// Build DIMSE identifier bytes (IMPLICIT_VR_LE) from a retrieve scope.
fn instance_id_to_bytes(id: &InstanceId) -> Vec<u8> {
    match id {
        InstanceId::Study { study_uid } => encode_identifier_dataset(&[
            (0x0008, 0x0052, encode_str("STUDY")),
            (0x0020, 0x000D, encode_uid(study_uid)),
        ]),
        InstanceId::Series { study_uid, series_uid } => encode_identifier_dataset(&[
            (0x0008, 0x0052, encode_str("SERIES")),
            (0x0020, 0x000D, encode_uid(study_uid)),
            (0x0020, 0x000E, encode_uid(series_uid)),
        ]),
        InstanceId::Instance { study_uid, series_uid, sop_uid } => encode_identifier_dataset(&[
            (0x0008, 0x0052, encode_str("IMAGE")),
            (0x0020, 0x000D, encode_uid(study_uid)),
            (0x0020, 0x000E, encode_uid(series_uid)),
            (0x0008, 0x0018, encode_uid(sop_uid)),
        ]),
    }
}
