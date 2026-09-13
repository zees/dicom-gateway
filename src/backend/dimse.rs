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

use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;
use dicom_ul::association::{CloseSocket, SyncAssociation};
use dicom_ul::ClientAssociation;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

use crate::config::{aet_implied_port, DimseClientConfig, RetrieveMethod};
use crate::error::GatewayError;
use crate::dimse::scu::{
    cfind::{execute_cfind, find_study_root_pc},
    cget::{execute_cget_with, find_study_root_get_pc, CGetResult},
    client::{
        establish_association, establish_association_cget, establish_association_cget_tls,
        establish_association_cmove, establish_association_cmove_tls,
        establish_association_cstore, establish_association_cstore_tls,
        establish_association_echo, establish_association_echo_tls, establish_association_tls,
    },
    cmove::{execute_cmove_with, find_study_root_move_pc},
    cstore::{execute_cstore, find_pc_for_abstract_syntax},
    echo::execute_cecho,
    encode::{encode_identifier_dataset, encode_str, encode_uid},
};

use super::{FindQuery, InstanceData, InstanceId};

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

pub(super) async fn retrieve(
    config: &Arc<DimseClientConfig>,
    semaphore: &Arc<Semaphore>,
    id: &InstanceId,
    token: Option<&str>,
) -> Result<mpsc::Receiver<Result<InstanceData>>> {
    let permit = acquire_permit(config, semaphore).await?;
    let cfg = Arc::clone(config);
    let tok = token.map(String::from);
    let id_bytes = instance_id_to_bytes(id);
    // Bounded channel: each instance is forwarded as its C-STORE sub-operation
    // arrives, and its acknowledgement waits for the send — a slow consumer
    // throttles the PACS via DIMSE flow control. Errors (association setup,
    // mid-transfer failures) are delivered as channel items.
    let (tx, rx) = mpsc::channel(4);
    // The channel depth is in instances; the budget also caps it in bytes, so
    // a series of large RT Doses is not held four deep.
    let budget = super::ReadAheadBudget::new();
    tokio::task::spawn_blocking(move || {
        let _permit = permit; // connection cap held for the whole transfer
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
            match &cfg.retrieve_method {
                RetrieveMethod::CGet => {
                    if cfg.use_tls_enabled() {
                        do_cget_streaming(establish_association_cget_tls(&cfg, tok.as_deref())?, id_bytes, &mut forward)
                    } else {
                        do_cget_streaming(establish_association_cget(&cfg, tok.as_deref())?, id_bytes, &mut forward)
                    }
                }
                RetrieveMethod::CMove => {
                    let move_aet = cfg.move_aet.clone().ok_or_else(|| {
                        anyhow!("retrieve_method = \"c_move\" requires move_aet")
                    })?;
                    let move_port = cfg.move_port
                        .or_else(|| aet_implied_port(&move_aet))
                        .ok_or_else(|| anyhow!(
                            "C-MOVE: move_port not set and move_aet does not encode a port"
                        ))?;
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
        let pc_id = assoc
            .presentation_contexts()
            .iter()
            .find(|pc| {
                pc.abstract_syntax == instance.sop_class_uid
                    && pc.transfer_syntax == instance.transfer_syntax
            })
            .map(|pc| pc.id)
            .or_else(|| find_pc_for_abstract_syntax(&assoc, &instance.sop_class_uid));
        let outcome = match pc_id {
            None => Err(anyhow!("No presentation context for {}", instance.sop_class_uid)),
            Some(pc_id) => match instance.payload.bytes() {
                Err(e) => Err(anyhow!("Cannot read instance {}: {e}", instance.sop_instance_uid)),
                Ok(bytes) => execute_cstore(
                    &mut assoc,
                    pc_id,
                    &instance.sop_class_uid,
                    &instance.sop_instance_uid,
                    bytes,
                    (idx as u16).wrapping_add(1),
                    None,
                )
                .map_err(anyhow::Error::from),
            },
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
    let payload = instance.payload.clone();
    let sop_class = instance.sop_class_uid.clone();
    let sop_instance = instance.sop_instance_uid.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let bytes = payload.bytes()?;
        if cfg.use_tls_enabled() {
            do_cstore_single(establish_association_cstore_tls(&cfg, &sop_classes, tok.as_deref())?, &sop_class, &sop_instance, bytes)
        } else {
            do_cstore_single(establish_association_cstore(&cfg, &sop_classes, tok.as_deref())?, &sop_class, &sop_instance, bytes)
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

fn do_cget_streaming<S>(
    mut assoc: ClientAssociation<S>,
    id_bytes: Vec<u8>,
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
) -> Result<()>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let pc_id = find_study_root_get_pc(&assoc)?;
    let failed = execute_cget_with(&mut assoc, pc_id, 1, id_bytes, on_instance)?;
    let _ = assoc.release();
    failed_subops(failed)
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

fn do_cstore_single<S>(
    mut assoc: ClientAssociation<S>,
    sop_class: &str,
    sop_instance: &str,
    bytes: bytes::Bytes,
) -> Result<()>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let pc_id = find_pc_for_abstract_syntax(&assoc, sop_class)
        .ok_or_else(|| anyhow!("No presentation context for {sop_class}"))?;
    execute_cstore(&mut assoc, pc_id, sop_class, sop_instance, bytes, 1, None)?;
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
