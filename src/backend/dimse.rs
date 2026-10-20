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

use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{anyhow, Result};
use dicom_object::InMemDicomObject;
use dicom_ul::association::{CloseSocket, SyncAssociation};
use dicom_ul::ClientAssociation;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::config::{aet_implied_port, DimseClientConfig, DimseService, RetrieveMethod};
use crate::error::GatewayError;
use crate::dimse::scu::{
    cfind::{execute_cfind, execute_cfind_with, find_study_root_pc, FindExchange, Identifier},
    cget::{execute_cget_with, find_study_root_get_pc, CGetOutcome, CGetResult},
    client::{
        establish_association, establish_association_cget, establish_association_cget_tls,
        establish_association_cmove, establish_association_cmove_tls,
        establish_association_cstore, establish_association_cstore_tls,
        establish_association_echo, establish_association_echo_tls, establish_association_tls,
        STUDY_ROOT_FIND,
    },
    cmove::{execute_cmove_with, find_study_root_move_pc},
    move_listener::MoveTicket,
    contexts::{StorageContexts, MAX_PRESENTATION_CONTEXTS},
    cstore::execute_cstore,
    echo::execute_cecho,
    encode::{encode_empty, encode_identifier_dataset, encode_str, encode_uid},
};
pub(super) use crate::dimse::scu::move_listener::CMoveListener;
use crate::dimse::scp::pdu::transcode_dataset;
use crate::dimse::STORAGE_SOP_CLASSES;
use crate::limits::{FairPool, PoolError, PoolLease, PoolPermit};
use crate::perf::{
    self, AssocMeter, AssocOutcome, BackendPhases, BackendRequest, OutboundAssocs, RequestKind,
};

use super::dimse_assoc::{on_conn, Conn, IdlePool, Open, PoolKey, Service};
use super::learned::{LearnedClasses, RecoveryRecord};
use super::{FindQuery, InstanceData, InstanceId, RetrieveOptions, Stored};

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

/// The sub-operation listener a C-MOVE retrieve needs, when `retrieve_method`
/// resolves to C-MOVE.
///
/// Bound once, at backend construction, and kept for the process's life: two
/// concurrent retrieves used to bind the same port, and the second one failed.
/// `None` when the backend never retrieves by C-MOVE.
pub(super) fn bind_move_listener(
    config: &DimseClientConfig,
) -> Result<Option<Arc<CMoveListener>>> {
    if config.effective_retrieve_method() != Some(RetrieveMethod::CMove) {
        return Ok(None);
    }
    let move_aet = config.move_aet.clone().ok_or_else(|| {
        anyhow!("retrieve_method = \"c_move\" requires move_aet")
    })?;
    let move_port = config
        .move_port
        .or_else(|| aet_implied_port(&move_aet))
        .ok_or_else(|| anyhow!("C-MOVE: move_port not set and move_aet does not encode a port"))?;
    CMoveListener::bind(&move_aet, move_port, config.max_pdu_length)
        .map(Some)
        .map_err(anyhow::Error::from)
}

/// Instances a retrieve reads ahead of the consumer. The byte budget
/// ([`super::ReadAheadBudget`]) is what really bounds the memory; this is the
/// item count, and it has to be generous enough not to bind first — a C-MOVE
/// listener serves up to sixteen sub-operation sessions, and with four slots
/// they all queued behind each other.
const RETRIEVE_READ_AHEAD: usize = 32;

/// One operation's hold on the outbound-association pool: the lease that gives
/// it a fair share of `max_connections`, and the permit for the association it
/// is about to open.
///
/// A slot is held for a whole operation — including an entire C-GET/C-MOVE
/// transfer, recovery included — so a queued caller can otherwise wait for
/// minutes with no way to surface back-pressure. The extra associations of a
/// split retrieve take further permits on the *same* lease, so what the pool
/// shares fairly is the retrieve, not each of its associations.
struct Slot {
    lease: Arc<PoolLease>,
    permit: PoolPermit,
}

/// Take a slot, giving up after `acquire_timeout_secs`.
///
/// The pool is fair between *operations*, not between waiters: a lease may hold
/// only `max_connections / live operations` permits at a time, so a study
/// download over several associations cannot leave a QIDO C-FIND queued behind
/// it for the whole transfer. `max_connections` stays the ceiling on
/// associations open to the PACS, which is what its own limit is set against.
async fn acquire_permit(config: &DimseClientConfig, pool: &Arc<FairPool>) -> Result<Slot> {
    acquire_on(config, pool.lease()).await
}

async fn acquire_on(config: &DimseClientConfig, lease: Arc<PoolLease>) -> Result<Slot> {
    match lease.acquire().await {
        Ok(permit) => Ok(Slot { lease, permit }),
        Err(PoolError::Timeout) => Err(anyhow::Error::new(GatewayError::BackendBusy(format!(
            "no outbound DIMSE association free after {}s (all {} in use)",
            config.acquire_timeout_secs, config.max_connections,
        )))),
        Err(PoolError::Closed) => Err(anyhow!("outbound DIMSE association pool closed")),
    }
}

/// Take a slot for a C-FIND or C-ECHO: an idle association for `key` with its
/// permit when there is one, which costs no wait and no association setup;
/// a permit for a new association otherwise.
async fn pooled_slot(
    config: &DimseClientConfig,
    pool: &Arc<FairPool>,
    idle: &IdlePool,
    key: &PoolKey,
) -> Result<(Slot, Option<Open>)> {
    let lease = pool.lease();
    if let Some((open, parked)) = idle.take(key) {
        let permit = lease.adopt(parked);
        return Ok((Slot { lease, permit }, Some(open)));
    }
    acquire_on(config, lease).await.map(|slot| (slot, None))
}

/// What one operation on a poolable association came to.
struct Pooled<T> {
    out: Result<T>,
    /// The PACS answered at all. A request that met an association the PACS
    /// had already closed gets no answer, and is safe to send again.
    answered: bool,
    /// The association is fit for another operation.
    reusable: bool,
}

/// Drive one C-FIND or C-ECHO on `reused`, an idle association taken for
/// `key`, or on a new one, and keep the association for the next operation
/// with the same key afterwards.
///
/// A PACS may close an idle association without a word. A request on a
/// reused association that failed before any response is therefore sent
/// once more, on a new association; C-FIND and C-ECHO are idempotent, which
/// makes that safe. Only a successful operation leaves its association in
/// the pool: after an error or a failure status its state is not worth the
/// risk.
#[allow(clippy::too_many_arguments)]
fn on_pooled_association<T>(
    cfg: &DimseClientConfig,
    assocs: &OutboundAssocs,
    idle: &IdlePool,
    key: PoolKey,
    slot: Slot,
    reused: Option<Open>,
    open: impl Fn() -> crate::error::Result<Conn>,
    mut drive: impl FnMut(&mut Open) -> Pooled<T>,
) -> Result<T> {
    let mut fresh = reused.is_none();
    let mut assoc = match reused {
        Some(assoc) => assoc,
        None => Open::establish(cfg, assocs, &open)?,
    };
    loop {
        let Pooled { out, answered, reusable } = assoc.drive(&mut drive);
        if let Err(e) = &out
            && !answered
            && !fresh
        {
            info!(error = %e, "A reused DIMSE association failed before any response; \
                               retrying on a new one");
            drop(assoc);
            assoc = Open::establish(cfg, assocs, &open)?;
            fresh = true;
            continue;
        }
        match (&out, reusable) {
            (Ok(_), true) => idle.put(key, assoc, slot.permit),
            (Ok(_), false) => assoc.release(),
            (Err(_), _) => drop(assoc),
        }
        return out;
    }
}

fn open_find(cfg: &DimseClientConfig, token: Option<&str>) -> crate::error::Result<Conn> {
    if cfg.use_tls_enabled() {
        establish_association_tls(cfg, token).map(Conn::Tls)
    } else {
        establish_association(cfg, token).map(Conn::Plain)
    }
}

fn open_echo(cfg: &DimseClientConfig, token: Option<&str>) -> crate::error::Result<Conn> {
    if cfg.use_tls_enabled() {
        establish_association_echo_tls(cfg, token).map(Conn::Tls)
    } else {
        establish_association_echo(cfg, token).map(Conn::Plain)
    }
}

fn open_cget(
    cfg: &DimseClientConfig,
    contexts: &StorageContexts,
    token: Option<&str>,
) -> crate::error::Result<Conn> {
    if cfg.use_tls_enabled() {
        establish_association_cget_tls(cfg, contexts, token).map(Conn::Tls)
    } else {
        establish_association_cget(cfg, contexts, token).map(Conn::Plain)
    }
}

/// A failure status the PACS answered with: the association it came on is
/// still in a known state, unlike after a broken exchange.
fn refused(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<GatewayError>(),
        Some(GatewayError::DimseStatus(_) | GatewayError::BadQuery(_))
    )
}

/// Open one association to the PACS and drive it, filing it as an outbound
/// association of the backend: how long negotiation took (the *associate*
/// phase), what it carried, and how it ended.
///
/// Every way out leaves a row — the meter records itself when dropped — and a
/// rejected association is filed as a failed negotiation, which is what makes
/// a PACS at its limit visible in the Associations table.
fn on_association<A, T>(
    cfg: &DimseClientConfig,
    assocs: &OutboundAssocs,
    open: impl FnOnce() -> crate::error::Result<A>,
    drive: impl FnOnce(A) -> Result<T>,
) -> Result<T> {
    let mut meter = assocs.start(format!("{}:{}", cfg.host, cfg.port), &cfg.called_ae_title);
    let before = perf::dimse::tally();
    let assoc = open()?;
    if let Some(meter) = &mut meter {
        meter.established(&cfg.called_ae_title);
    }
    let out = drive(assoc);
    if let Some(meter) = &mut meter {
        let (instances, bytes) = perf::dimse::tally();
        meter.carried(instances - before.0, bytes - before.1);
        meter.set_outcome(if out.is_ok() { AssocOutcome::Released } else { AssocOutcome::Aborted });
    }
    out
}

/// The DIMSE status an error carries, for the operation's row: the status the
/// PACS answered with, or the warning that stands for failed sub-operations.
fn status_of(e: &anyhow::Error) -> Option<u16> {
    match e.downcast_ref::<GatewayError>() {
        Some(GatewayError::DimseStatus(status)) => Some(*status),
        Some(GatewayError::SubOperationsFailed(_)) => Some(0xB000),
        _ => None,
    }
}

/// File how one DIMSE operation ended on its row.
fn note<T>(req: &mut BackendRequest, outcome: &Result<T>) {
    match outcome {
        Ok(_) => {
            req.dimse_status(0x0000);
            req.complete();
        }
        Err(e) => {
            if let Some(status) = status_of(e) {
                req.dimse_status(status);
            }
            req.failed(e);
        }
    }
}

pub(super) async fn echo(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    idle: &Arc<IdlePool>,
    assocs: &OutboundAssocs,
    token: Option<&str>,
) -> Result<()> {
    let phases = BackendPhases::dimse();
    let mut req = phases.request(RequestKind::CEcho);
    // No client request stands behind an echo, so the fallback token is the
    // only credential available — a PACS that requires one would otherwise
    // reject the probe and look unreachable.
    let key = PoolKey { service: Service::Echo, token: token.map(String::from) };
    let (slot, reused) = phases.permit(pooled_slot(config, pool, idle, &key)).await?;
    let cfg = Arc::clone(config);
    let idle = Arc::clone(idle);
    let assocs = assocs.clone();
    phases
        .spawn_blocking(move || -> Result<()> {
            let _driving = req.driver().enter();
            let token = key.token.clone();
            let out = on_pooled_association(
                &cfg, &assocs, &idle, key, slot, reused,
                || open_echo(&cfg, token.as_deref()),
                do_echo,
            );
            note(&mut req, &out);
            out
        })
        .await??;
    Ok(())
}

pub(super) async fn find(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    idle: &Arc<IdlePool>,
    assocs: &OutboundAssocs,
    query: &FindQuery,
    token: Option<&str>,
) -> Result<Vec<InMemDicomObject>> {
    let phases = BackendPhases::dimse();
    let mut req = phases.request(RequestKind::CFind);
    req.scope(&query.level.to_lowercase());
    let key = PoolKey { service: Service::Find, token: token.map(String::from) };
    let (slot, reused) = phases.permit(pooled_slot(config, pool, idle, &key)).await?;
    let cfg = Arc::clone(config);
    let idle = Arc::clone(idle);
    let assocs = assocs.clone();
    // Encoded only on the association, for the syntax the PACS accepted there.
    let identifier = query.identifier.clone();
    let max_results = query.max_results;
    phases
        .spawn_blocking(move || -> Result<Vec<InMemDicomObject>> {
            let _driving = req.driver().enter();
            let token = key.token.clone();
            let out = on_pooled_association(
                &cfg, &assocs, &idle, key, slot, reused,
                || open_find(&cfg, token.as_deref()),
                |assoc| do_cfind(assoc, &identifier, max_results),
            );
            note(&mut req, &out);
            out
        })
        .await?
}

/// Places the learned classes have: what the base list — Study Root GET and
/// FIND, the built-in storage classes and `extra_sop_classes` — leaves of the
/// association.
pub(super) fn learned_capacity(config: &DimseClientConfig) -> usize {
    base_contexts(config, &[]).remaining()
}

/// What a C-GET proposes when the requester did not say what it can receive:
/// Study Root FIND for the inventory a split or a recovery takes, the
/// built-in storage classes, the configured extras, then the learned
/// classes, most recently needed first, until the association is full.
fn base_contexts(config: &DimseClientConfig, learned: &[String]) -> StorageContexts {
    let mut contexts = StorageContexts::new(1);
    if config.service_enabled(DimseService::CFind) {
        contexts = contexts.with_find();
    }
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
/// and Study Root GET always fit; Study Root FIND, for a split's inventory,
/// only where a context is left over.
fn requester_contexts(config: &DimseClientConfig, classes: &[String]) -> StorageContexts {
    let mut contexts = StorageContexts::new(1);
    for class in classes {
        contexts.add_class(class);
    }
    if config.splits_retrieves() {
        contexts = contexts.with_find();
    }
    contexts
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn retrieve(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    learned: &Arc<LearnedClasses>,
    assocs: &OutboundAssocs,
    move_listener: Option<&Arc<CMoveListener>>,
    id: &InstanceId,
    token: Option<&str>,
    options: &RetrieveOptions,
) -> Result<mpsc::Receiver<Result<InstanceData>>> {
    let method = config.effective_retrieve_method()
        .ok_or_else(|| super::service_disabled("DIMSE", "C-GET and C-MOVE"))?;
    let phases = BackendPhases::dimse();
    let slot = phases.permit(acquire_permit(config, pool)).await?;
    let cfg = Arc::clone(config);
    let learned = Arc::clone(learned);
    let assocs = assocs.clone();
    let move_listener = move_listener.cloned();
    let tok = token.map(String::from);
    let id = id.clone();
    let requester = options.storage_classes.clone();
    // Bounded channel: each instance is forwarded as its C-STORE sub-operation
    // arrives, and its acknowledgement waits for the send — a slow consumer
    // throttles the PACS via DIMSE flow control. Errors (association setup,
    // mid-transfer failures) are delivered as channel items.
    let (tx, rx) = mpsc::channel(RETRIEVE_READ_AHEAD);
    // The channel depth is in instances; the budget also caps it in bytes, so
    // a series of large RT Doses is not held that deep.
    let budget = super::ReadAheadBudget::new();
    let handoffs = phases.clone();
    let inner = phases.clone();
    phases.spawn_detached(move || {
        let phases = inner;
        // The association slot is held for the whole transfer, recovery
        // included; a split retrieve takes its further permits on the same lease.
        let slot = slot;
        let forward = |r: CGetResult| {
            let CGetResult { sop_class_uid, sop_instance_uid, transfer_syntax_uid, dataset_bytes } = r;
            let dataset = budget.admit_blocking(dataset_bytes.into());
            // The wait above is the consumer's, not the PACS's; from here the
            // instance is ready and only the operation's task has to pick it up.
            handoffs.handoff();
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
                    &Scu {
                        cfg: &cfg,
                        phases: &phases,
                        assocs: &assocs,
                        token: tok.as_deref(),
                        lease: &slot.lease,
                    },
                    &learned, &id, requester.as_deref(), &forward,
                ),
                RetrieveMethod::CMove => {
                    // Bound at startup, so a port already in use was reported
                    // then rather than here — see `Backend::dimse`.
                    let listener = move_listener.as_ref().ok_or_else(|| {
                        anyhow!("retrieve_method = \"c_move\" requires move_aet")
                    })?;
                    let mut req = phases.request(RequestKind::CMove);
                    req.scope(&scope_path(&id));
                    let _driving = req.driver().enter();
                    // Registered before the C-MOVE-RQ goes out: its Message ID
                    // is what the PACS copies into each sub-operation, and what
                    // the listener routes by.
                    let ticket = listener.register();
                    let id_bytes = instance_id_to_bytes(&id);
                    let out = if cfg.use_tls_enabled() {
                        on_association(
                            &cfg, &assocs,
                            || establish_association_cmove_tls(&cfg, tok.as_deref()),
                            |a| do_cmove_streaming(a, id_bytes, &ticket, forward),
                        )
                    } else {
                        on_association(
                            &cfg, &assocs,
                            || establish_association_cmove(&cfg, tok.as_deref()),
                            |a| do_cmove_streaming(a, id_bytes, &ticket, forward),
                        )
                    };
                    note(&mut req, &out);
                    out
                }
            }
        })();
        if let Err(e) = outcome {
            handoffs.handoff();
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
    pool: &Arc<FairPool>,
    assocs: &OutboundAssocs,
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

    let phases = BackendPhases::dimse();
    let mut req = phases.request(RequestKind::CStore);
    req.scope(&format!("{n} instances"));
    let permit = match phases.permit(acquire_permit(config, pool)).await {
        Ok(p) => p,
        Err(e) => {
            note(&mut req, &Err::<(), _>(e.context("C-STORE batch")));
            return all_err("no outbound DIMSE association free".to_string());
        }
    };
    let cfg = Arc::clone(config);
    let assocs = assocs.clone();
    let tok = token.map(String::from);

    let mut sop_pairs: Vec<(String, String)> = instances
        .iter()
        .map(|i| (i.sop_class_uid.clone(), i.transfer_syntax.clone()))
        .collect();
    sop_pairs.sort();
    sop_pairs.dedup();

    let items: Vec<InstanceData> = instances.to_vec(); // Bytes clones — no payload copy

    let joined = phases
        .spawn_blocking(move || -> Vec<Result<()>> {
            let _permit = permit;
            let _driving = req.driver().enter();
            // TLS and plain associations carry different socket types, hence
            // the two arms; both feed the same generic delivery loop.
            let out = if cfg.use_tls_enabled() {
                on_association(
                    &cfg, &assocs,
                    || establish_association_cstore_tls(&cfg, &sop_pairs, tok.as_deref()),
                    |assoc| Ok(deliver_batch(assoc, items)),
                )
            } else {
                on_association(
                    &cfg, &assocs,
                    || establish_association_cstore(&cfg, &sop_pairs, tok.as_deref()),
                    |assoc| Ok(deliver_batch(assoc, items)),
                )
            };
            note(&mut req, &out);
            out.unwrap_or_else(|e| {
                (0..n).map(|_| Err(anyhow!("C-STORE association failed: {e}"))).collect()
            })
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
        outcomes.push(store_one(&mut assoc, &instance, (idx as u16).wrapping_add(1)));
    }
    let _ = assoc.release();
    outcomes
}

/// The presentation context to send `instance` on: the one negotiated for its
/// own transfer syntax where there is one — distinct syntaxes of one SOP class
/// propose distinct contexts — otherwise any context for its SOP class.
fn context_for<S>(
    assoc: &ClientAssociation<S>,
    instance: &InstanceData,
) -> Option<(u8, String)>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let contexts = assoc.presentation_contexts();
    contexts
        .iter()
        .find(|pc| {
            pc.abstract_syntax == instance.sop_class_uid
                && pc.transfer_syntax == instance.transfer_syntax
        })
        .or_else(|| contexts.iter().find(|pc| pc.abstract_syntax == instance.sop_class_uid))
        .map(|pc| (pc.id, pc.transfer_syntax.clone()))
}

/// Send one instance on an established association, transcoded to the syntax
/// its context was accepted with.
fn store_one<S>(
    assoc: &mut ClientAssociation<S>,
    instance: &InstanceData,
    message_id: u16,
) -> Result<()>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let Some((pc_id, accepted_ts)) = context_for(assoc, instance) else {
        return Err(anyhow!("No presentation context for {}", instance.sop_class_uid));
    };
    let bytes = instance
        .payload
        .bytes()
        .map_err(|e| anyhow!("Cannot read instance {}: {e}", instance.sop_instance_uid))
        .and_then(|bytes| transcode_dataset(bytes, &instance.transfer_syntax, &accepted_ts))?;
    execute_cstore(
        assoc,
        pc_id,
        &instance.sop_class_uid,
        &instance.sop_instance_uid,
        bytes,
        message_id,
        None,
    )
    .map_err(anyhow::Error::from)
}

/// Store instances as they arrive, one outcome per instance in order.
///
/// A STOW-RS is parsed as its body arrives, so the first C-STORE leaves the
/// gateway while the client is still uploading, and nothing but what the
/// read-ahead budget admits is held in memory. The whole stream goes over as few
/// associations as the instances allow — see [`deliver_stream`].
pub(super) async fn store_stream(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    assocs: &OutboundAssocs,
    instances: mpsc::Receiver<InstanceData>,
    outcomes: mpsc::Sender<Result<Stored>>,
    token: Option<&str>,
) {
    let phases = BackendPhases::dimse();
    let mut req = phases.request(RequestKind::CStore);
    req.scope("streamed");
    let slot = phases.permit(acquire_permit(config, pool)).await;
    let cfg = Arc::clone(config);
    let assocs = assocs.clone();
    let tok = token.map(String::from);
    let handoffs = phases.clone();

    let _ = phases
        .spawn_blocking(move || {
            let mut instances = instances;
            // Every instance gets an answer, so a client whose request the pool
            // turned away still hears about each one rather than hanging.
            let _slot = match slot {
                Ok(slot) => slot,
                Err(e) => {
                    note(&mut req, &Err::<(), _>(anyhow!("{e}")));
                    while instances.blocking_recv().is_some() {
                        handoffs.handoff();
                        if outcomes.blocking_send(Err(anyhow!("{e}"))).is_err() {
                            return;
                        }
                    }
                    return;
                }
            };
            let _driving = req.driver().enter();
            let answer = |outcome: Result<()>| {
                handoffs.handoff();
                outcomes.blocking_send(outcome.map(|()| Stored::New)).is_ok()
            };
            let out = if cfg.use_tls_enabled() {
                deliver_stream(
                    |pairs| establish_association_cstore_tls(&cfg, pairs, tok.as_deref())
                        .map_err(anyhow::Error::from),
                    &cfg, &assocs, &mut instances, &answer,
                )
            } else {
                deliver_stream(
                    |pairs| establish_association_cstore(&cfg, pairs, tok.as_deref())
                        .map_err(anyhow::Error::from),
                    &cfg, &assocs, &mut instances, &answer,
                )
            };
            note(&mut req, &out);
        })
        .await;
}

/// Send instances as they arrive over as few associations as possible.
///
/// One association carries every instance whose `(SOP class, transfer syntax)`
/// pair it negotiated. An instance of a pair it does not carry is sent on a new
/// association proposing every pair seen so far, so a STOW-RS of one series
/// costs one association and a mixed one costs a handful — never one per
/// instance, and never a buffer of the whole request.
fn deliver_stream<S, O>(
    mut open: O,
    cfg: &DimseClientConfig,
    assocs: &OutboundAssocs,
    instances: &mut mpsc::Receiver<InstanceData>,
    answer: &dyn Fn(Result<()>) -> bool,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ClientAssociation<S>: SyncAssociation<S>,
    O: FnMut(&[(String, String)]) -> Result<ClientAssociation<S>>,
{
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut open_assoc: Option<(ClientAssociation<S>, Option<AssocMeter>)> = None;
    let mut message_id: u16 = 0;
    let mut stored: u64 = 0;
    let mut last_error: Option<anyhow::Error> = None;

    while let Some(instance) = instances.blocking_recv() {
        let carried = open_assoc
            .as_ref()
            .is_some_and(|(assoc, _)| context_for(assoc, &instance).is_some());
        if !carried {
            // Release the one in hand before proposing a wider set: a PACS at
            // its association limit would otherwise refuse the replacement.
            if let Some((assoc, mut meter)) = open_assoc.take() {
                let _ = assoc.release();
                if let Some(meter) = &mut meter {
                    meter.set_outcome(AssocOutcome::Released);
                }
            }
            let pair = (instance.sop_class_uid.clone(), instance.transfer_syntax.clone());
            if !pairs.contains(&pair) {
                pairs.push(pair);
            }
            let mut meter = assocs.start(format!("{}:{}", cfg.host, cfg.port), &cfg.called_ae_title);
            match perf::dimse::associating(|| open(&pairs)) {
                Ok(assoc) => {
                    if let Some(meter) = &mut meter {
                        meter.established(&cfg.called_ae_title);
                    }
                    open_assoc = Some((assoc, meter));
                }
                Err(e) => {
                    let reported = anyhow!("C-STORE association failed: {e}");
                    last_error = Some(anyhow!("{reported}"));
                    if !answer(Err(reported)) {
                        return Err(e);
                    }
                    continue;
                }
            }
        }
        let Some((assoc, meter)) = open_assoc.as_mut() else { continue };
        message_id = message_id.wrapping_add(1);
        let outcome = store_one(assoc, &instance, message_id);
        match &outcome {
            Ok(()) => {
                stored += 1;
                if let Some(meter) = meter {
                    meter.stored(Some(instance.payload.len()));
                }
            }
            Err(e) => last_error = Some(anyhow!("{e}")),
        }
        if !answer(outcome) {
            break;
        }
    }

    if let Some((assoc, mut meter)) = open_assoc.take() {
        let _ = assoc.release();
        if let Some(meter) = &mut meter {
            meter.set_outcome(AssocOutcome::Released);
        }
    }
    // The row is the stream as a whole: a failure only when nothing was stored.
    match last_error {
        Some(e) if stored == 0 => Err(e),
        _ => Ok(()),
    }
}

pub(super) async fn store(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    assocs: &OutboundAssocs,
    instance: &InstanceData,
    token: Option<&str>,
) -> Result<()> {
    let phases = BackendPhases::dimse();
    let mut req = phases.request(RequestKind::CStore);
    req.scope(&format!("instance/{}", instance.sop_instance_uid));
    let permit = phases.permit(acquire_permit(config, pool)).await?;
    let cfg = Arc::clone(config);
    let assocs = assocs.clone();
    let tok = token.map(String::from);
    let sop_classes = vec![(
        instance.sop_class_uid.clone(),
        instance.transfer_syntax.clone(),
    )];
    let instance = instance.clone(); // no payload copy
    phases
        .spawn_blocking(move || -> Result<()> {
            let _permit = permit;
            let _driving = req.driver().enter();
            let out = if cfg.use_tls_enabled() {
                on_association(
                    &cfg, &assocs,
                    || establish_association_cstore_tls(&cfg, &sop_classes, tok.as_deref()),
                    |a| do_cstore_single(a, &instance),
                )
            } else {
                on_association(
                    &cfg, &assocs,
                    || establish_association_cstore(&cfg, &sop_classes, tok.as_deref()),
                    |a| do_cstore_single(a, &instance),
                )
            };
            note(&mut req, &out);
            out
        })
        .await??;
    Ok(())
}

// ── Association drivers ─────────────────────────────────────────────────────────

fn do_echo(assoc: &mut Open) -> Pooled<()> {
    let message_id = assoc.next_message_id();
    let out = on_conn!(&mut assoc.conn, a => execute_cecho(a, message_id));
    // A status is an answer; a broken exchange may have been a dead association.
    let answered = matches!(&out, Ok(()) | Err(GatewayError::DimseStatus(_)));
    Pooled { reusable: out.is_ok(), answered, out: out.map_err(anyhow::Error::from) }
}

fn do_cfind(
    assoc: &mut Open,
    identifier: &InMemDicomObject,
    max_results: Option<usize>,
) -> Pooled<Vec<InMemDicomObject>> {
    let message_id = assoc.next_message_id();
    let mut exchange = FindExchange::default();
    let out = on_conn!(&mut assoc.conn, a => find_study_root_pc(a).and_then(|pc_id| {
        execute_cfind_with(a, pc_id, message_id, Identifier::Object(identifier), max_results, &mut exchange)
    }));
    Pooled {
        // A cancel the PACS did not confirm may still be acted on: not on an
        // association another search will use.
        reusable: out.is_ok() && !exchange.cancel_unconfirmed,
        answered: exchange.answered,
        out: out.map_err(anyhow::Error::from),
    }
}

// ── C-GET with recovery ─────────────────────────────────────────────────────────

/// What the C-GET path needs to reach the PACS and to be measured: the
/// configuration, the credential, the operation's phases — which every
/// association's request row is opened from — where those associations are
/// filed, and the retrieve's lease on the association pool.
struct Scu<'a> {
    cfg: &'a DimseClientConfig,
    phases: &'a BackendPhases,
    assocs: &'a OutboundAssocs,
    token: Option<&'a str>,
    /// This retrieve's place in the outbound-association pool: an extra
    /// association of a split retrieve takes another permit on the same lease,
    /// so the pool's fair share bounds the retrieve as a whole.
    lease: &'a Arc<PoolLease>,
}

impl Scu<'_> {
    /// A permit for one more association of this retrieve, if the pool has
    /// one free right now.
    fn try_permit(&self) -> Option<PoolPermit> {
        self.lease.try_acquire()
    }
}

/// Retrieve `id` by C-GET, proposing the requester's classes when it named
/// them and the base list otherwise.
///
/// A base-list C-GET the PACS finishes with failed sub-operations may have
/// lost instances of classes the list lacks: [`recover`] fetches those. A
/// requester's own list needs no recovery — an instance of any other class
/// could not be delivered to it anyway.
fn cget_retrieve(
    scu: &Scu<'_>,
    learned: &LearnedClasses,
    id: &InstanceId,
    requester: Option<&[String]>,
    forward: &(dyn Fn(CGetResult) -> bool + Send + Sync),
) -> Result<()> {
    let cfg = scu.cfg;
    let contexts = match requester {
        Some(classes) => {
            let contexts = requester_contexts(cfg, classes);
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

    // Shared: with a split retrieve several associations report into it at once.
    let delivered: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
    let tracking = |r: CGetResult| {
        if requester.is_none() {
            learned.needed(&r.sop_class_uid);
        }
        delivered.lock().unwrap_or_else(PoisonError::into_inner).insert(r.sop_instance_uid.clone());
        forward(r)
    };

    // A large scope is split over several associations, which needs its
    // inventory; a recovery pass then reuses the same one. It is taken on the
    // first C-GET association, which then goes on to the C-GET.
    let (mut inventory, mut first) = take_inventory(scu, id, &contexts)?;
    let failed = match inventory.as_mut().filter(|i| i.shares.len() > 1) {
        Some(split) => run_split_cget(
            scu, id, &contexts, std::mem::take(&mut split.shares), first.take(), &tracking,
        )?,
        None => {
            let request =
                CGetRequest { identifier: instance_id_to_bytes(id), per_instance: Vec::new() };
            let requests = std::slice::from_ref(&request);
            let (outcomes, assoc) =
                run_cget(scu, &contexts, id, requests, &mut |r| tracking(r), first.take())?;
            let outcome = outcomes[0];
            if outcome.failed == 0 {
                assoc.release();
                return if outcome.completed() {
                    Ok(())
                } else {
                    Err(GatewayError::DimseStatus(outcome.status).into())
                };
            }
            // Kept up: a recovery pass may take its inventory on it.
            first = Some(assoc);
            u64::from(outcome.failed)
        }
    };
    // Recovery takes an inventory by C-FIND, which the PACS may be configured
    // not to be asked.
    if failed == 0 || requester.is_some() || !cfg.service_enabled(DimseService::CFind) {
        if let Some(assoc) = first {
            assoc.release();
        }
        return failed_subops(clamped(failed));
    }
    let known = inventory.map(|i| i.items);
    recover(scu, learned, id, &contexts, failed, &delivered, known, first, &tracking)
}

/// What one inventory C-FIND told us about a retrieve's scope: every instance in
/// it, and how the scope is split over associations.
///
/// Taken up front only when the configuration says a retrieve may be worth
/// splitting. A failed inventory is not a failed retrieve — it means the
/// single-association path, and a recovery pass paying for its own C-FIND.
struct Inventory {
    items: Vec<InventoryItem>,
    /// One share per association. Fewer than two means the scope is not worth
    /// splitting and the plain scope-level C-GET is used.
    shares: Vec<Share>,
}

/// One association's share of a split retrieve.
struct Share {
    /// Instances it asks for — the failure count if its association is lost.
    instances: usize,
    requests: Vec<CGetRequest>,
    /// Associations already spent on it. A share goes back to the queue once,
    /// so one refused association does not quietly cost the retrieve its
    /// instances.
    attempts: u8,
}

/// Take the inventory a split needs, on the retrieve's first C-GET
/// association — which is returned, still open, for the C-GET to go on with.
///
/// The association is opened under the inventory's row, the first thing it
/// carries, so the C-GET's row then shows no setup of its own. A PACS that
/// refuses Study Root FIND beside C-GET gets the inventory on an association
/// of its own instead, after this one is released: a retrieve holds one
/// association until it splits.
fn take_inventory(
    scu: &Scu<'_>,
    id: &InstanceId,
    contexts: &StorageContexts,
) -> Result<(Option<Inventory>, Option<Open>)> {
    if !scu.cfg.splits_retrieves() {
        return Ok((None, None));
    }
    // An instance-level retrieve is one instance: never worth splitting, and
    // never worth the round trip of asking what is in it.
    if matches!(id, InstanceId::Instance { .. }) {
        return Ok((None, None));
    }
    let Scu { cfg, phases, assocs, token, .. } = *scu;
    let mut req = phases.request(RequestKind::CFind);
    req.scope(&scope_path(id));
    let _driving = req.driver().enter();
    let mut assoc = match Open::establish(cfg, assocs, || open_cget(cfg, contexts, token)) {
        Ok(assoc) => assoc,
        Err(e) => {
            let out = Err(e);
            note(&mut req, &out);
            return out;
        }
    };
    let (items, assoc) = if assoc.conn.accepted(STUDY_ROOT_FIND) {
        let items = assoc.drive(|a| do_inventory(a, id));
        // A refused query leaves the association as it was; a broken exchange
        // may not have.
        let fit = items.as_ref().map_or_else(refused, |_| true);
        (items, fit.then_some(assoc))
    } else {
        debug!("PACS refused Study Root FIND beside C-GET; inventory on an association of its own");
        assoc.release();
        (own_inventory(scu, id), None)
    };
    note(&mut req, &items);
    let items = match items {
        Ok(items) => items,
        Err(e) => {
            warn!(error = %e, "Inventory C-FIND for a parallel retrieve failed; \
                               retrieving over one association");
            return Ok((None, assoc));
        }
    };
    let associations = scu.cfg.retrieve_associations_for(items.len());
    let shares = if associations > 1 {
        let study_uid = scope_study_uid(id);
        share_out(&items, associations)
            .into_iter()
            .map(|share| Share {
                instances: share.len(),
                requests: uid_list_requests(study_uid, &share),
                attempts: 0,
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok((Some(Inventory { items, shares }), assoc))
}

/// Split a scope's instances over `associations` shares: whole series where they
/// fit, and a series larger than a share cut into runs of one share.
///
/// Largest piece first into the emptiest share, so a study of one huge series
/// and a few small ones still spreads evenly. Empty shares are left out, so a
/// scope with fewer pieces than associations opens fewer of them.
fn share_out(items: &[InventoryItem], associations: usize) -> Vec<Vec<&InventoryItem>> {
    let mut series: Vec<(&str, Vec<&InventoryItem>)> = Vec::new();
    for item in items {
        match series.iter_mut().find(|(uid, _)| *uid == item.series_uid) {
            Some((_, group)) => group.push(item),
            None => series.push((&item.series_uid, vec![item])),
        }
    }
    // Never more associations than there are instances to put in them.
    let associations = associations.min(items.len()).max(1);
    let share = items.len().div_ceil(associations).max(1);
    let mut pieces: Vec<Vec<&InventoryItem>> = series
        .into_iter()
        .flat_map(|(_, group)| {
            group.chunks(share).map(<[&InventoryItem]>::to_vec).collect::<Vec<_>>()
        })
        .collect();
    pieces.sort_by_key(|piece| std::cmp::Reverse(piece.len()));

    let mut shares: Vec<Vec<&InventoryItem>> = vec![Vec::new(); associations];
    for piece in pieces {
        let emptiest =
            shares.iter_mut().min_by_key(|share| share.len()).expect("associations >= 1");
        emptiest.extend(piece);
    }
    shares.retain(|share| !share.is_empty());
    shares
}

/// Retrieve one scope over several C-GET associations at once, each with its own
/// share of the instances. Returns the failed sub-operations.
///
/// A share whose association the PACS refuses goes back to the queue once, so
/// the remaining associations finish it; no further extras are opened after
/// that. A share no association could take counts its instances as failed, and
/// a retrieve that delivered nothing at all fails outright, as a
/// single-association one does.
///
/// `first` is the association the inventory was taken on, if it is still up:
/// the first worker's first share goes on it.
fn run_split_cget(
    scu: &Scu<'_>,
    id: &InstanceId,
    contexts: &StorageContexts,
    shares: Vec<Share>,
    first: Option<Open>,
    on_instance: &(dyn Fn(CGetResult) -> bool + Send + Sync),
) -> Result<u64> {
    let associations = shares.len();
    let requests: usize = shares.iter().map(|share| share.instances).sum();
    info!(associations, instances = requests, scope = %scope_uid(id),
          "C-GET split over several associations");

    // Popped from the back, so the shares are taken in the order they were built
    // — largest first.
    let pending: Mutex<Vec<Share>> = Mutex::new(shares.into_iter().rev().collect());
    let delivered = AtomicU64::new(0);
    let failed = AtomicU64::new(0);
    let extras_wanted = AtomicBool::new(true);
    let error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let first = Mutex::new(first);

    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..associations)
            .map(|worker| {
                let (pending, delivered, failed) = (&pending, &delivered, &failed);
                let (extras_wanted, error, first) = (&extras_wanted, &error, &first);
                scope.spawn(move || loop {
                    if worker > 0 && !extras_wanted.load(Ordering::Relaxed) {
                        return;
                    }
                    // The first worker's association is the one the operation's
                    // own permit stands for. Each further one needs a permit of
                    // its own, taken before a share so that a busy pool leaves
                    // the work to the associations already open: waiting for a
                    // permit would hold the retrieve up to the acquire timeout,
                    // and with a pool of one it could never be granted.
                    let permit = if worker == 0 {
                        None
                    } else {
                        match scu.try_permit() {
                            Some(permit) => Some(permit),
                            None => {
                                if extras_wanted.swap(false, Ordering::Relaxed) {
                                    info!(worker, "No free association for another share of a split retrieve");
                                }
                                return;
                            }
                        }
                    };
                    let Some(mut share) =
                        pending.lock().unwrap_or_else(PoisonError::into_inner).pop()
                    else {
                        return;
                    };
                    share.attempts += 1;
                    let open = if worker == 0 {
                        first.lock().unwrap_or_else(PoisonError::into_inner).take()
                    } else {
                        None
                    };
                    let out = run_cget(scu, contexts, id, &share.requests, &mut |r| {
                        delivered.fetch_add(1, Ordering::Relaxed);
                        on_instance(r)
                    }, open);
                    // Released before its permit goes back: the PACS counts the
                    // association until A-RELEASE-RP.
                    let out = out.map(|(outcomes, assoc)| {
                        assoc.release();
                        outcomes
                    });
                    drop(permit);
                    match out {
                        Ok(outcomes) => {
                            for outcome in &outcomes {
                                // A request the PACS did not complete lost at
                                // least one instance even when it reports none;
                                // recovery reconciles the exact set against the
                                // inventory.
                                let lost = if outcome.completed() {
                                    u64::from(outcome.failed)
                                } else {
                                    u64::from(outcome.failed).max(1)
                                };
                                failed.fetch_add(lost, Ordering::Relaxed);
                            }
                        }
                        Err(e) => {
                            // One association the PACS would not give is not the
                            // retrieve's failure: the share goes back for another
                            // to take, and no more extras are opened.
                            extras_wanted.store(false, Ordering::Relaxed);
                            let retry = share.attempts < 2;
                            if retry {
                                pending
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .push(share);
                            } else {
                                failed.fetch_add(share.instances as u64, Ordering::Relaxed);
                            }
                            info!(worker, retry, error = %e,
                                  "A C-GET association of a split retrieve failed");
                            *error.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                            return;
                        }
                    }
                })
            })
            .collect();
        for worker in workers {
            let _ = worker.join();
        }
    });

    // Shares nobody was left to take: their instances are missing.
    let orphaned: u64 = pending
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|share| share.instances as u64)
        .sum();
    failed.fetch_add(orphaned, Ordering::Relaxed);

    let error = error.into_inner().unwrap_or_else(PoisonError::into_inner);
    match error {
        // Nothing arrived at all: the PACS turned the retrieve away, which is
        // an error the frontend reports rather than a partial answer.
        Some(e) if delivered.load(Ordering::Relaxed) == 0 => Err(e),
        _ => Ok(failed.load(Ordering::Relaxed)),
    }
}

/// A failed-sub-operation count as a DIMSE status carries it.
fn clamped(failed: u64) -> u16 {
    u16::try_from(failed).unwrap_or(u16::MAX)
}

/// One C-GET-RQ identifier, and what to ask instead when the PACS refuses it
/// outright.
struct CGetRequest {
    identifier: Vec<u8>,
    /// One identifier per instance, for a PACS that answers a UID list with a
    /// failure and no sub-operations. Empty when there is no alternative.
    per_instance: Vec<Vec<u8>>,
}

/// Issue `requests` in turn on one C-GET association proposing `contexts`:
/// `open` when the retrieve has one already, a new one otherwise. The
/// association comes back still open with the outcomes; the caller releases
/// it, after any inventory a recovery pass takes on it.
///
/// One association is one row in the operation's backend requests, so a
/// retrieve that needed a recovery pass shows both, and — with parallel
/// retrieve — a study split over several associations shows one row each.
fn run_cget(
    scu: &Scu<'_>,
    contexts: &StorageContexts,
    scope: &InstanceId,
    requests: &[CGetRequest],
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
    open: Option<Open>,
) -> Result<(Vec<CGetOutcome>, Open)> {
    let Scu { cfg, phases, assocs, token, .. } = *scu;
    let mut req = phases.request(RequestKind::CGet);
    req.scope(&scope_path(scope));
    let _driving = req.driver().enter();
    let out = (|| {
        let mut assoc = match open {
            Some(assoc) => assoc,
            None => Open::establish(cfg, assocs, || open_cget(cfg, contexts, token))?,
        };
        let outcomes = assoc.drive(|a| do_cget_requests(a, requests, on_instance))?;
        Ok((outcomes, assoc))
    })();
    // The worst status of the association's requests is the row's: a refused
    // C-GET among them is what the waterfall has to show.
    match &out {
        Ok((outcomes, _)) => {
            let worst = outcomes.iter().find(|o| !o.completed()).or_else(|| outcomes.first());
            match worst {
                Some(o) if !o.completed() => req.dimse_status(o.status),
                Some(o) => {
                    req.dimse_status(o.status);
                    req.complete();
                }
                None => req.complete(),
            }
        }
        Err(_) => note(&mut req, &out),
    }
    out
}

fn do_cget_requests(
    assoc: &mut Open,
    requests: &[CGetRequest],
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
) -> Result<Vec<CGetOutcome>> {
    let Open { conn, message_id, .. } = assoc;
    on_conn!(conn, a => cget_requests_on(a, message_id, requests, on_instance))
}

fn cget_requests_on<S>(
    assoc: &mut ClientAssociation<S>,
    message_id: &mut u16,
    requests: &[CGetRequest],
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
) -> Result<Vec<CGetOutcome>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let pc_id = find_study_root_get_pc(assoc)?;
    let mut outcomes = Vec::with_capacity(requests.len());
    for request in requests {
        *message_id = message_id.wrapping_add(1);
        let outcome = execute_cget_with(assoc, pc_id, *message_id, request.identifier.clone(), on_instance)?;
        let refused = !outcome.completed() && outcome.received == 0 && outcome.failed == 0;
        if refused && !request.per_instance.is_empty() {
            info!(status = format!("0x{:04X}", outcome.status), instances = request.per_instance.len(),
                  "PACS refused a C-GET for a list of instances; asking for each one");
            for single in &request.per_instance {
                *message_id = message_id.wrapping_add(1);
                outcomes.push(execute_cget_with(assoc, pc_id, *message_id, single.clone(), on_instance)?);
            }
        } else {
            outcomes.push(outcome);
        }
    }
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
///
/// `assoc` is the association that just finished the C-GET, if it is still
/// up: an inventory not taken up front is taken on it, and it is released
/// before any recovery C-GET opens another.
#[allow(clippy::too_many_arguments)]
fn recover(
    scu: &Scu<'_>,
    learned: &LearnedClasses,
    id: &InstanceId,
    proposed: &StorageContexts,
    failed: u64,
    delivered: &Mutex<HashSet<String>>,
    known: Option<Vec<InventoryItem>>,
    assoc: Option<Open>,
    on_instance: &(dyn Fn(CGetResult) -> bool + Send + Sync),
) -> Result<()> {
    // A split retrieve already took the inventory to decide how to split, so
    // recovering after one costs no extra C-FIND.
    let inventory = match (known, assoc) {
        (Some(items), assoc) => {
            if let Some(assoc) = assoc {
                assoc.release();
            }
            Ok(items)
        }
        (None, Some(assoc)) if assoc.conn.accepted(STUDY_ROOT_FIND) => inventory_on(scu, id, assoc),
        (None, assoc) => {
            if let Some(assoc) = assoc {
                assoc.release();
            }
            inventory(scu, id)
        }
    };
    let inventory = match inventory {
        Ok(items) => items,
        Err(e) => {
            warn!(failed, error = %e,
                  "C-GET failed sub-operations; recovery not possible, the inventory C-FIND failed");
            return failed_subops(clamped(failed));
        }
    };

    let missing: Vec<InventoryItem> = {
        let delivered = delivered.lock().unwrap_or_else(PoisonError::into_inner);
        let mut seen = HashSet::new();
        inventory
            .into_iter()
            .filter(|i| !delivered.contains(&i.sop_instance_uid) && seen.insert(i.sop_instance_uid.clone()))
            .collect()
    };
    if missing.is_empty() {
        info!(failed, "C-GET reported failed sub-operations, but every instance of the scope \
                       arrived; reporting success");
        return Ok(());
    }
    if missing.iter().any(|i| i.sop_class_uid.is_none()) {
        warn!(failed, missing = missing.len(),
              "C-GET failed sub-operations; recovery not possible, the PACS returned no SOPClassUID");
        return failed_subops(clamped(failed));
    }

    let class_of = |i: &InventoryItem| i.sop_class_uid.clone().unwrap_or_default();
    let unproposed: Vec<&InventoryItem> = missing.iter().filter(|i| !proposed.contains(&class_of(i))).collect();
    if unproposed.is_empty() {
        info!(failed, missing = missing.len(),
              "C-GET failed sub-operations of proposed SOP classes; nothing to recover");
        return failed_subops(clamped(missing.len() as u64));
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
        let requests = uid_list_requests(study_uid, &items);
        match run_cget(scu, &contexts, id, &requests, &mut |r| on_instance(r), None) {
            Ok((_, assoc)) => assoc.release(),
            Err(e) => {
                warn!(error = %e, "Recovery C-GET failed");
                break;
            }
        }
    }

    let delivered = delivered.lock().unwrap_or_else(PoisonError::into_inner);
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
    let still_failed = failed.max(missing.len() as u64).saturating_sub(recovered);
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

    failed_subops(clamped(still_failed))
}

/// IMAGE-level C-GET identifiers for `items`, one per series, naming the
/// instances as a UID list (PS3.4 C.4.2.2.1) — with one identifier per
/// instance as the fallback.
///
/// Used both by a recovery pass and by a split retrieve's shares: in each case
/// the caller knows exactly which instances one association should ask for.
fn uid_list_requests(study_uid: &str, items: &[&InventoryItem]) -> Vec<CGetRequest> {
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
fn inventory(scu: &Scu<'_>, id: &InstanceId) -> Result<Vec<InventoryItem>> {
    let mut req = scu.phases.request(RequestKind::CFind);
    req.scope(&scope_path(id));
    let _driving = req.driver().enter();
    let out = own_inventory(scu, id);
    note(&mut req, &out);
    out
}

/// The inventory on an association opened for it alone, under the row the
/// caller has entered.
fn own_inventory(scu: &Scu<'_>, id: &InstanceId) -> Result<Vec<InventoryItem>> {
    let Scu { cfg, assocs, token, .. } = *scu;
    let mut assoc = Open::establish(cfg, assocs, || open_find(cfg, token))?;
    let items = assoc.drive(|a| do_inventory(a, id))?;
    assoc.release();
    Ok(items)
}

/// The inventory on `assoc`, an association that accepted Study Root FIND,
/// as a row of its own; the association is released after it.
fn inventory_on(scu: &Scu<'_>, id: &InstanceId, mut assoc: Open) -> Result<Vec<InventoryItem>> {
    let mut req = scu.phases.request(RequestKind::CFind);
    req.scope(&scope_path(id));
    let _driving = req.driver().enter();
    let out = assoc.drive(|a| do_inventory(a, id));
    note(&mut req, &out);
    match &out {
        Ok(_) => assoc.release(),
        Err(e) if refused(e) => assoc.release(),
        Err(_) => drop(assoc),
    }
    out
}

fn do_inventory(assoc: &mut Open, id: &InstanceId) -> Result<Vec<InventoryItem>> {
    let Open { conn, message_id, .. } = assoc;
    on_conn!(conn, a => inventory_on_assoc(a, message_id, id))
}

fn inventory_on_assoc<S>(
    assoc: &mut ClientAssociation<S>,
    message_id: &mut u16,
    id: &InstanceId,
) -> Result<Vec<InventoryItem>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    const SERIES_UID: dicom_core::Tag = dicom_core::Tag(0x0020, 0x000E);
    const SOP_INSTANCE_UID: dicom_core::Tag = dicom_core::Tag(0x0008, 0x0018);
    const SOP_CLASS_UID: dicom_core::Tag = dicom_core::Tag(0x0008, 0x0016);

    let pc_id = find_study_root_pc(assoc)?;
    let mut query = |assoc: &mut ClientAssociation<S>, identifier: Vec<u8>| {
        *message_id = message_id.wrapping_add(1);
        execute_cfind(assoc, pc_id, *message_id, identifier)
    };

    let (study_uid, series, sop_uid) = match id {
        InstanceId::Study { study_uid } => {
            let found = query(assoc, encode_identifier_dataset(&[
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
        let found = query(assoc, encode_identifier_dataset(&[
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
    debug!(series = series.len(), instances = items.len(), "C-FIND inventory of a retrieve scope");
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

/// The scope a retrieve names, as a row shows it. UIDs are not patient data,
/// so nothing is redacted.
fn scope_path(id: &InstanceId) -> String {
    match id {
        InstanceId::Study { study_uid } => format!("study/{study_uid}"),
        InstanceId::Series { series_uid, .. } => format!("series/{series_uid}"),
        InstanceId::Instance { sop_uid, .. } => format!("instance/{sop_uid}"),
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
    ticket: &MoveTicket,
    on_instance: F,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ClientAssociation<S>: SyncAssociation<S>,
    F: FnMut(CGetResult) -> bool + Send,
{
    let pc_id = find_study_root_move_pc(&assoc)?;
    let failed = execute_cmove_with(&mut assoc, pc_id, ticket, id_bytes, on_instance)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn item(series: &str, sop: &str) -> InventoryItem {
        InventoryItem {
            series_uid: series.to_string(),
            sop_instance_uid: sop.to_string(),
            sop_class_uid: Some("1.2.840.10008.5.1.4.1.1.2".to_string()),
        }
    }

    fn scope(items: &[InventoryItem], associations: usize) -> Vec<Vec<String>> {
        share_out(items, associations)
            .into_iter()
            .map(|share| share.iter().map(|i| i.sop_instance_uid.clone()).collect())
            .collect()
    }

    /// One series per association where the series fit, so each association
    /// asks one series for its own instances.
    #[test]
    fn series_are_shared_out_whole_where_they_fit() {
        let items: Vec<InventoryItem> = ["a", "b", "c"]
            .iter()
            .flat_map(|s| (1..=2).map(move |n| item(s, &format!("{s}.{n}"))))
            .collect();
        let shares = scope(&items, 3);
        assert_eq!(shares.len(), 3);
        for share in &shares {
            assert_eq!(share.len(), 2, "{shares:?}");
            let series: Vec<&str> = share.iter().map(|uid| &uid[..1]).collect();
            assert_eq!(series[0], series[1], "a share of one series: {share:?}");
        }
    }

    /// A series larger than one share is cut into runs of one share, so a study
    /// that is all one series still spreads over every association.
    #[test]
    fn a_series_larger_than_its_share_is_cut_up() {
        let items: Vec<InventoryItem> =
            (1..=7).map(|n| item("s", &format!("s.{n}"))).collect();
        let shares = scope(&items, 3);
        assert_eq!(shares.len(), 3);
        let mut sizes: Vec<usize> = shares.iter().map(Vec::len).collect();
        sizes.sort();
        assert_eq!(sizes, [1, 3, 3], "seven instances in runs of three");
        let mut all: Vec<&String> = shares.iter().flatten().collect();
        all.sort();
        assert_eq!(all.len(), 7, "every instance is asked for exactly once");
        all.dedup();
        assert_eq!(all.len(), 7);
    }

    /// Never more shares than instances, and never an empty one: a scope
    /// smaller than `retrieve_associations` opens fewer associations than the
    /// ceiling allows.
    #[test]
    fn a_small_scope_opens_no_more_associations_than_it_has_instances() {
        let items = vec![item("s", "s.1"), item("s", "s.2")];
        let shares = scope(&items, 4);
        assert!(shares.len() <= items.len(), "{shares:?}");
        assert!(shares.iter().all(|share| !share.is_empty()), "{shares:?}");
    }

    /// The threshold decides, and `0` switches splitting off altogether.
    #[test]
    fn the_threshold_decides_how_many_associations_a_retrieve_uses() {
        let mut cfg = DimseClientConfig {
            host: "h".into(),
            port: 104,
            calling_ae_title: "A".into(),
            called_ae_title: "B".into(),
            max_connections: 10,
            acquire_timeout_secs: 300,
            max_pdu_length: 262_144,
            parallel_retrieve_threshold: 50,
            retrieve_associations: 4,
            idle_association_secs: 0,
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
            disabled_services: Vec::new(),
            cache: crate::config::RetrieveCacheConfig::off(),
        };
        assert_eq!(cfg.retrieve_associations_for(49), 1);
        assert_eq!(cfg.retrieve_associations_for(50), 4);
        assert!(cfg.splits_retrieves());

        cfg.parallel_retrieve_threshold = 0;
        assert_eq!(cfg.retrieve_associations_for(5000), 1);
        assert!(!cfg.splits_retrieves(), "nothing is asked of the PACS up front");

        // Without C-FIND there is no inventory to split by.
        cfg.parallel_retrieve_threshold = 50;
        cfg.disabled_services = vec![DimseService::CFind];
        assert!(!cfg.splits_retrieves());
    }
}
