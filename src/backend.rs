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
//! Backend abstraction: DICOMWeb forwarding, DIMSE SCU, or local file archive.

use std::sync::Arc;

use anyhow::Result;
#[cfg(test)]
use anyhow::anyhow;
use dicom_object::InMemDicomObject;
use tokio::sync::mpsc;

pub mod tls;

mod archive;
mod dicomweb;
mod dimse;
mod dimse_assoc;
pub mod learned;
mod payload;
mod readahead;
pub mod retrieve_cache;
pub mod token;

pub use learned::LearnedClasses;
pub use payload::{FileSlice, Payload, FILE_CHUNK};
pub(crate) use readahead::ReadAheadBudget;
pub use dicomweb::BULKDATA_RELAY;
pub use retrieve_cache::RetrieveCache;
pub use token::{Credential, FallbackToken};

use crate::{
    archive::ArchiveStore,
    dicomweb::{json::{BulkUris, TagPath}, part10_read::BulkValue},
    config::{BackendEncoding, DicomWebConfig, DicomWebService, DimseClientConfig, DimseService},
    error::GatewayError,
    dicomweb::client::{qido::QidoClient, stow::StowClient, wado::WadoClient},
    limits::FairPool,
};

/// Instances a backend without a streaming store of its own takes at a time.
/// Big enough that a store is not one round trip per instance, small enough that
/// the first instances are stored while the rest are still arriving.
pub const STREAM_BATCH: usize = 16;

// ── Shared data types ──────────────────────────────────────────────────────────

/// Protocol-neutral query for a find/search operation.
pub struct FindQuery {
    pub level: String,
    pub identifier: InMemDicomObject,
    /// Results the caller will use at most: a QIDO page's `offset + limit`,
    /// plus one that proves more exist. The DIMSE backend asks the PACS to
    /// stop there (C-CANCEL); the others may return more. `None` wants all.
    pub max_results: Option<usize>,
}

/// Hierarchical scope for a retrieve operation.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum InstanceId {
    Study   { study_uid: String },
    Series  { study_uid: String, series_uid: String },
    Instance { study_uid: String, series_uid: String, sop_uid: String },
}

impl InstanceId {
    /// The study the scope lies in.
    pub fn study_uid(&self) -> &str {
        match self {
            InstanceId::Study { study_uid } | InstanceId::Series { study_uid, .. } | InstanceId::Instance { study_uid, .. } => {
                study_uid
            }
        }
    }
}

/// One instance, by all three of its UIDs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InstanceUids {
    pub study_uid: String,
    pub series_uid: String,
    pub sop_uid: String,
}

impl InstanceUids {
    pub fn id(&self) -> InstanceId {
        InstanceId::Instance {
            study_uid: self.study_uid.clone(),
            series_uid: self.series_uid.clone(),
            sop_uid: self.sop_uid.clone(),
        }
    }
}

/// Bulk data or frames as a backend has them.
pub enum BulkResponse {
    /// Read from a Part-10 file (archive, DIMSE retrieve cache); the frontend
    /// negotiates the media type against the request's `Accept`.
    Parts(BulkValue),
    /// A DICOMweb backend's answer, relayed as it is.
    Relayed(reqwest::Response),
}

/// What the requester of a retrieve said about itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RetrieveOptions {
    /// Storage classes the requester can receive, when it said so: the
    /// storage contexts accepted on a DIMSE C-GET requester's association.
    pub storage_classes: Option<Vec<String>>,
    /// Whether a scope WADO-RS `/metadata` retrieved completely may be served
    /// from the backend's retrieve cache. Only WADO-RS asks; C-GET and C-MOVE
    /// through the DIMSE frontend always go to the server.
    pub from_cache: bool,
}

/// A single DICOM instance with its key identifiers.
///
/// `payload` holds the bare dataset (no preamble / file meta group) encoded in
/// `transfer_syntax`: in memory, or — for a large instance from the archive —
/// still in its file, read as it is sent. Cloning an instance or handing its
/// payload to another task never copies the data.
/// What a successful store did. The local archive keeps the first copy of an
/// instance (plan 32): a second copy with the same SOP Instance UID is
/// answered as stored but dropped, and the frontends announce only
/// [`Stored::New`] to the change feed and FHIR subscriptions. The proxy
/// backends always report `New`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    New,
    AlreadyStored,
}

#[derive(Clone)]
pub struct InstanceData {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    pub transfer_syntax: String,
    pub payload: Payload,
}

/// What a retrieve scope holds, from metadata alone: its distinct SOP Class
/// UIDs and how many instances there are.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScopeInventory {
    pub sop_classes: Vec<String>,
    pub instances: usize,
}

// ── SEND-RS types ──────────────────────────────────────────────────────────────

/// Terminal / intermediate status of a SEND-RS transaction (mirrors C-MOVE status codes).
#[derive(Default, Clone, PartialEq)]
pub enum SendStatus {
    #[default]
    Pending,
    Success,
    Warning,
    Failure,
}

/// Running counters for a SEND-RS transaction (Annex @, Table @.1-1).
#[derive(Default, Clone)]
pub struct SendResult {
    pub status:      SendStatus,
    pub remaining:   u16,
    pub completed:   u16,
    pub failed:      u16,
    pub warning:     u16,
    pub failed_uids: Vec<String>,
}

// ── Backend enum ───────────────────────────────────────────────────────────────

pub enum Backend {
    /// Forward to a DICOMWeb server (behind either frontend).
    DicomWeb {
        config: Arc<DicomWebConfig>,
        qido: Arc<QidoClient>,
        wado: Arc<WadoClient>,
        stow: Arc<StowClient>,
        /// Shared HTTP client (same pool as the QIDO/WADO/STOW clients);
        /// used directly for the echo health check.
        http: reqwest::Client,
        /// Process-wide pool for the instance-level WADO-RS GETs issued by the
        /// parallel retrieve path. Built once per backend so
        /// `max_parallel_connections` bounds the whole gateway; a per-call
        /// pool would let N concurrent retrieves fan out to
        /// N x max_parallel_connections in-flight requests. Shares itself
        /// between concurrent retrieves so a large one cannot monopolise it.
        retrieve_pool: Arc<FairPool>,
        /// Instance-level QIDO-RS queries in flight, shared by concurrent
        /// callers asking the same.
        listings: Arc<dicomweb::InstanceListings>,
        /// What WADO-RS `/metadata` retrieved, when the server only speaks
        /// Part-10 (`encoding = "binary"`) and the frontend offers JSON (plan
        /// 30). `None` everywhere else.
        cache: Option<Arc<RetrieveCache>>,
        /// What a request without a client token presents (plan 17),
        /// replaceable at runtime (plan 40).
        token: Arc<FallbackToken>,
    },
    /// Reach a PACS via DIMSE SCU (used by DICOMWeb HTTP frontend or DIMSE SCP proxy).
    Dimse {
        config: Arc<DimseClientConfig>,
        /// Every association the backend opens takes a permit from here, so
        /// `max_connections` bounds them all; each operation holds one lease, so
        /// a study retrieve over several associations cannot leave a query
        /// queued behind it for the whole transfer.
        pool: Arc<FairPool>,
        /// Where the sub-operations of every C-MOVE retrieve arrive, bound once
        /// for the process's life. `None` unless the backend retrieves by
        /// C-MOVE.
        move_listener: Option<Arc<dimse::CMoveListener>>,
        /// Storage classes a C-GET recovered that the base list lacks; see
        /// [`LearnedClasses`].
        learned: Arc<LearnedClasses>,
        /// C-FIND and C-ECHO associations kept open between operations, on
        /// permits of `pool`.
        idle: Arc<dimse_assoc::IdlePool>,
        /// Where the associations this backend opens are filed — see
        /// [`Backend::recording_assocs`]. Records nothing until set.
        assocs: crate::perf::OutboundAssocs,
        /// What WADO-RS `/metadata` retrieved, for the bulk data and frames
        /// requests that follow it. `None` when switched off or without an
        /// instance directory.
        cache: Option<Arc<RetrieveCache>>,
        /// What an operation without a client token presents (plan 17),
        /// replaceable at runtime (plan 40).
        token: Arc<FallbackToken>,
    },
    /// Local file archive backed by SQLite (used by both frontends).
    LocalArchive(Arc<ArchiveStore>),
    /// Controllable stub used only in tests — never compiled into production binaries.
    #[cfg(test)]
    Test {
        echo_ok:         bool,
        find_result:     Arc<std::sync::Mutex<Vec<InMemDicomObject>>>,
        find_fail:       bool,
        retrieve_result: Arc<std::sync::Mutex<Vec<InstanceData>>>,
        store_calls:     Arc<std::sync::Mutex<Vec<InstanceData>>>,
        /// When set, the first `retrieve` call returns this receiver instead
        /// of the pre-collected `retrieve_result` — lets tests drive a live,
        /// gated instance stream.
        retrieve_stream: Arc<std::sync::Mutex<Option<mpsc::Receiver<Result<InstanceData>>>>>,
        /// The options of every `retrieve` call, in order.
        retrieve_options: Arc<std::sync::Mutex<Vec<RetrieveOptions>>>,
        /// What `list_sop_classes` answers; `None` has no cheap listing.
        inventory: Option<ScopeInventory>,
    },
}

// ── BackendTrait ───────────────────────────────────────────────────────────────

pub trait BackendTrait: Send + Sync {
    async fn echo(&self) -> Result<()>;
    async fn find(&self, query: &FindQuery, token: Option<&str>) -> Result<Vec<InMemDicomObject>>;
    /// `options` is a hint: only the DIMSE backend uses it, to propose what the
    /// requester can receive.
    async fn retrieve(
        &self,
        id: &InstanceId,
        token: Option<&str>,
        options: &RetrieveOptions,
    ) -> Result<mpsc::Receiver<Result<InstanceData>>>;
    async fn store(&self, instance: &InstanceData, token: Option<&str>) -> Result<Stored>;
    /// Distinct SOP Class UIDs and the instance count within a retrieve
    /// scope, answered from cheap metadata (e.g. one QIDO-RS query) without
    /// fetching any instance. `Ok(None)` means the backend has no cheap
    /// answer and the caller should fall back to a generic SOP-class list for
    /// association negotiation.
    async fn list_sop_classes(&self, id: &InstanceId, token: Option<&str>) -> Result<Option<ScopeInventory>>;
    /// Store several instances as one logical operation, returning one
    /// outcome per instance, in order. The DIMSE backend delivers the whole
    /// batch over a **single** association (instead of one per instance);
    /// the other backends store sequentially.
    async fn store_batch(&self, instances: &[InstanceData], token: Option<&str>) -> Vec<Result<Stored>>;
    /// Store instances as they arrive, sending one outcome per instance into
    /// `outcomes` in the order they were received.
    ///
    /// For a STOW-RS this is what lets the store overlap the upload: the first
    /// instance is on its way to the backend while the client is still sending
    /// the second, and only what the caller's read-ahead budget admits is held
    /// in memory. Returns once `instances` is closed and every outcome has been
    /// sent — or once the receiver of `outcomes` is gone.
    ///
    /// The DIMSE backend keeps as few associations open as the instances allow;
    /// the others fall back to [`store_batch`](Self::store_batch) over batches
    /// of [`STREAM_BATCH`], which is what it already does well.
    async fn store_stream(
        &self,
        instances: mpsc::Receiver<InstanceData>,
        outcomes: mpsc::Sender<Result<Stored>>,
        token: Option<&str>,
    );
    /// Delete every instance in scope (non-standard DICOMWeb extension).
    /// `Ok(Some(n))` means `n` instances were removed (0 = nothing matched);
    /// `Ok(None)` means the backend does not support deletion.
    async fn delete(&self, id: &InstanceId, token: Option<&str>) -> Result<Option<usize>>;
}

// ── impl BackendTrait for Backend ──────────────────────────────────────────────
//
// Each arm forwards to the matching per-backend submodule (`dicomweb`, `dimse`,
// `archive`); the protocol-specific logic lives there, not here. The `Test` stub
// stays inline — it is trivial and only exists under `cfg(test)`.

impl Backend {
    /// A DIMSE backend. Its learned SOP classes are kept in `instance_dir`,
    /// or only in memory without one.
    ///
    /// Fails when the backend retrieves by C-MOVE and its sub-operation
    /// listener cannot bind — a port already in use is a startup error with a
    /// clear message, rather than a retrieve that fails hours later.
    pub fn dimse(config: DimseClientConfig, instance_dir: Option<&std::path::Path>) -> Result<Self> {
        let identity = LearnedClasses::identity(&config);
        let capacity = dimse::learned_capacity(&config);
        let learned = match instance_dir {
            Some(dir) => LearnedClasses::load(LearnedClasses::path_in(dir), identity, capacity),
            None => LearnedClasses::in_memory(identity, capacity),
        };
        let cache = match instance_dir {
            Some(dir) if config.cache.retrieve_cache => {
                Some(RetrieveCache::open(RetrieveCache::dir_in(dir), retrieve_cache::CacheLimits::of(&config.cache))?)
            }
            _ => None,
        };
        let pool = FairPool::new(config.max_connections, config.acquire_timeout());
        let idle = dimse_assoc::IdlePool::new(
            &pool,
            std::time::Duration::from_secs(config.idle_association_secs),
        );
        let token = Arc::new(FallbackToken::new("dimse", config.auth_token.as_deref()));
        // No operation asks for the replaced token's idle associations again.
        let weak = Arc::downgrade(&idle);
        token.on_replace(move |old| {
            if let Some(idle) = weak.upgrade() {
                idle.release_token(old);
            }
        });
        Ok(Backend::Dimse {
            pool,
            idle,
            token,
            move_listener: dimse::bind_move_listener(&config)?,
            cache,
            config: Arc::new(config),
            learned: Arc::new(learned),
            assocs: crate::perf::OutboundAssocs::default(),
        })
    }

    /// A DICOMweb backend. `instance_dir` is given where the frontend offers
    /// JSON; a retrieve cache is kept there only when the server speaks
    /// Part-10 alone (`encoding = "binary"`) and `retrieve_cache` is on, since
    /// that is the one case where `/metadata`, bulk data and frames have to be
    /// made from retrieved instances (plan 30, Decision 5).
    pub fn dicomweb(config: DicomWebConfig, instance_dir: Option<&std::path::Path>) -> Result<Self> {
        // One HTTP client shared across QIDO / WADO / STOW / echo: one
        // connection pool, so TCP+TLS connections are reused between the
        // request kinds and HTTP/2 can multiplex parallel GETs.
        let http = crate::dicomweb::client::build_http_client(&config)
            .map_err(|e| anyhow::anyhow!("Failed to build DICOMWeb HTTP client: {e}"))?;
        let cache = match instance_dir {
            Some(dir) if config.encoding == BackendEncoding::Binary && config.cache.retrieve_cache => Some(RetrieveCache::open(
                RetrieveCache::dir_in(dir),
                retrieve_cache::CacheLimits::of(&config.cache),
            )?),
            _ => None,
        };
        Ok(Backend::DicomWeb {
            qido: Arc::new(QidoClient::with_client(&config, http.clone())),
            wado: Arc::new(WadoClient::with_client(&config, http.clone())),
            stow: Arc::new(StowClient::with_client(&config, http.clone())),
            http,
            // One semaphore for the whole backend: the parallel retrieve
            // cap is process-wide, not per request.
            retrieve_pool: FairPool::new(config.max_parallel_connections, config.acquire_timeout()),
            listings: Default::default(),
            cache,
            token: Arc::new(FallbackToken::new("dicomweb", config.auth_token.as_deref())),
            config: Arc::new(config),
        })
    }

    /// File the associations a DIMSE backend opens with the gateway's
    /// recorder, so they show up in the Performance tab's Associations table,
    /// and report either proxy backend's retrieve cache there. Without it the
    /// associations are opened just the same, only not recorded.
    pub fn recording_assocs(mut self, outbound: crate::perf::OutboundAssocs) -> Self {
        if let (Some(cache), Some(perf)) = (self.retrieve_cache(), outbound.recorder()) {
            perf.watch_retrieve_cache(cache);
        }
        if let Backend::Dimse { assocs, .. } = &mut self {
            *assocs = outbound;
        }
        self
    }

    /// The WADO-RS retrieve cache, when this backend keeps one.
    fn retrieve_cache(&self) -> Option<&Arc<RetrieveCache>> {
        match self {
            Backend::Dimse { cache, .. } | Backend::DicomWeb { cache, .. } => cache.as_ref(),
            _ => None,
        }
    }

    /// Whether WADO-RS `/metadata`, bulk data and frames can be answered: a
    /// source of JSON (the archive, a JSON DICOMweb server) or a retrieve
    /// cache that makes it from Part-10. Without, those routes answer 501 and
    /// the capabilities document leaves them out.
    pub fn serves_metadata(&self) -> bool {
        match self {
            Backend::LocalArchive(_) => true,
            Backend::DicomWeb { config, .. } if config.encoding == BackendEncoding::Json => true,
            Backend::DicomWeb { .. } | Backend::Dimse { .. } => self.retrieve_cache().is_some(),
            #[cfg(test)]
            Backend::Test { .. } => true,
        }
    }

    /// Short name of the backend kind, as the Performance tab shows it.
    pub fn label(&self) -> &'static str {
        match self {
            Backend::DicomWeb { .. } => "dicomweb",
            Backend::Dimse { .. } => "dimse",
            Backend::LocalArchive(_) => "archive",
            #[cfg(test)]
            Backend::Test { .. } => "test",
        }
    }

    /// Whether this backend relays to another server, so that its failures are
    /// that server's rather than the gateway's own
    /// (see [`GatewayError::from_backend`](crate::error::GatewayError::from_backend)).
    pub fn is_relay(&self) -> bool {
        match self {
            Backend::DicomWeb { .. } | Backend::Dimse { .. } => true,
            Backend::LocalArchive(_) => false,
            #[cfg(test)]
            Backend::Test { .. } => true,
        }
    }

    /// Classes the DIMSE backend learned its PACS holds beyond the base list,
    /// most recently needed first; empty for every other backend.
    pub fn learned_sop_classes(&self) -> Vec<String> {
        match self {
            Backend::Dimse { learned, .. } => learned.classes(),
            _ => Vec::new(),
        }
    }

    /// A relaying backend with no fallback token at the moment: work that
    /// has no client token behind it reaches the remote side without one.
    pub fn relays_without_fallback_token(&self) -> bool {
        self.fallback_token().is_some_and(|token| token.current().is_none())
    }

    /// A relaying backend's fallback token, for the admin API to replace.
    /// `None` for the archive, which presents no token.
    pub fn fallback_token(&self) -> Option<&Arc<FallbackToken>> {
        match self {
            Backend::DicomWeb { token, .. } | Backend::Dimse { token, .. } => Some(token),
            _ => None,
        }
    }

    /// Credential to present to the backend for this operation.
    ///
    /// A client that authenticated for itself keeps its own identity: its token
    /// is relayed unchanged. The fallback token is only for clients (typically
    /// legacy DIMSE SCUs) that cannot present one at all.
    fn effective_token<'a>(&self, client_token: Option<&'a str>) -> Credential<'a> {
        match (client_token, self.fallback_token()) {
            (Some(token), _) => Credential::Client(token),
            (None, Some(fallback)) => fallback.current().map_or(Credential::None, Credential::Fallback),
            (None, None) => Credential::None,
        }
    }

    /// The server a relaying backend talks to, as an audit participant;
    /// `None` for the archive, which is the gateway itself.
    pub fn audit_node(&self) -> Option<crate::audit::Actor> {
        match self {
            Backend::DicomWeb { config, .. } => Some(crate::audit::context::url_node(&config.base_url)),
            Backend::Dimse { config, .. } => {
                Some(crate::audit::Actor::dicom_node(&config.called_ae_title, Some(config.host.clone()), None))
            }
            Backend::LocalArchive(_) => None,
            #[cfg(test)]
            Backend::Test { .. } => None,
        }
    }

    /// The credential this operation presents when it is not the client's
    /// own: the fallback token (plans 17 and 40). An audit record lists it
    /// beside the requestor so the backend's own records can be matched.
    pub fn audit_credential(&self, client_token: Option<&str>) -> Option<crate::audit::Actor> {
        match self.effective_token(client_token) {
            Credential::Fallback(_) => Some(crate::audit::Actor {
                user_id: "fallback-token".into(),
                ae_title: None,
                user_name: None,
                address: None,
            }),
            Credential::Client(_) | Credential::None => None,
        }
    }
}

tokio::task_local! {
    /// Set when an operation reached the relayed server rather than being
    /// answered from the gateway's retrieve cache.
    static RELAYED: std::cell::Cell<bool>;
}

/// Run `operation` and tell whether it reached the relayed server, for the
/// backend leg of its audit record (plan 43): a retrieve cache hit has none.
/// The cache fills on a miss in the caller's task, so the miss is seen here.
pub async fn track_relay<F: std::future::Future>(operation: F) -> (F::Output, bool) {
    RELAYED
        .scope(std::cell::Cell::new(false), async {
            let output = operation.await;
            (output, RELAYED.with(std::cell::Cell::get))
        })
        .await
}

/// Note that the current operation contacted the relayed server.
fn note_relayed() {
    let _ = RELAYED.try_with(|r| r.set(true));
}

#[cfg(test)]
mod relay_tracking_tests {
    use super::*;

    #[tokio::test]
    async fn only_an_operation_that_contacted_the_server_is_relayed() {
        assert_eq!(track_relay(async { 7 }).await, (7, false));
        assert_eq!(track_relay(async { note_relayed() }).await, ((), true));
        // Outside a tracked operation nothing is noted, and nothing breaks.
        note_relayed();
        assert!(!track_relay(async {}).await.1, "tracking starts fresh each time");
    }
}

/// The error for an operation whose backend service is switched off in
/// `disabled_services`.
pub(crate) fn service_disabled(backend: &str, service: &str) -> anyhow::Error {
    GatewayError::ServiceDisabled(format!("{service} is disabled for the {backend} backend")).into()
}

/// Fail unless the DIMSE backend may use `service`.
fn dimse_allows(config: &DimseClientConfig, service: DimseService) -> Result<()> {
    if config.service_enabled(service) {
        Ok(())
    } else {
        Err(service_disabled("DIMSE", service.label()))
    }
}

/// Fail unless the DICOMweb backend may use `service`.
fn dicomweb_allows(config: &DicomWebConfig, service: DicomWebService) -> Result<()> {
    if config.service_enabled(service) {
        Ok(())
    } else {
        Err(service_disabled("DICOMweb", service.label()))
    }
}

impl BackendTrait for Backend {
    async fn echo(&self) -> Result<()> {
        match self {
            // No client request stands behind an echo: the fallback token is
            // the only credential there is.
            Backend::DicomWeb { config, http, token, .. } => dicomweb::echo(config, http, token.current().as_deref()).await,
            Backend::Dimse { config, pool, idle, assocs, token, .. } => {
                dimse_allows(config, DimseService::CEcho)?;
                dimse::echo(config, pool, idle, assocs, token.current().as_deref()).await
            }
            Backend::LocalArchive(store) => archive::echo(store).await,
            #[cfg(test)]
            Backend::Test { echo_ok, .. } => {
                if *echo_ok { Ok(()) } else { Err(anyhow!("test echo failure")) }
            }
        }
    }

    async fn find(&self, query: &FindQuery, token: Option<&str>) -> Result<Vec<InMemDicomObject>> {
        let cred = self.effective_token(token);
        let token = cred.as_deref();
        match self {
            Backend::DicomWeb { config, qido, .. } => {
                dicomweb_allows(config, DicomWebService::Qido)?;
                dicomweb::find(qido, query, token).await
            }
            Backend::Dimse { config, pool, idle, assocs, .. } => {
                dimse_allows(config, DimseService::CFind)?;
                dimse::find(config, pool, idle, assocs, query, token).await
            }
            Backend::LocalArchive(store) => archive::find(store, query).await,
            #[cfg(test)]
            Backend::Test { find_result, find_fail, .. } => {
                if *find_fail {
                    Err(anyhow!("test find error"))
                } else {
                    Ok(find_result.lock().unwrap().clone())
                }
            }
        }
    }

    async fn retrieve(
        &self,
        id: &InstanceId,
        token: Option<&str>,
        options: &RetrieveOptions,
    ) -> Result<mpsc::Receiver<Result<InstanceData>>> {
        let cred = self.effective_token(token);
        let token = cred.as_deref();
        match self {
            Backend::DicomWeb { config, qido, wado, retrieve_pool, listings, cache, .. } => {
                dicomweb_allows(config, DicomWebService::Wado)?;
                if let Some(rx) = complete_scope(cache.as_ref(), options, id, &cred) {
                    return Ok(rx);
                }
                note_relayed();
                dicomweb::retrieve(config, qido, wado, retrieve_pool, listings, id, token).await
            }
            // C-GET or C-MOVE, whichever is enabled; decided there.
            Backend::Dimse { config, pool, learned, assocs, move_listener, cache, .. } => {
                if let Some(rx) = complete_scope(cache.as_ref(), options, id, &cred) {
                    return Ok(rx);
                }
                note_relayed();
                dimse::retrieve(
                    config, pool, learned, assocs, move_listener.as_ref(), id, token, options,
                )
                .await
            }
            Backend::LocalArchive(store) => archive::retrieve(store, id).await,
            #[cfg(test)]
            Backend::Test { retrieve_result, retrieve_stream, retrieve_options, .. } => {
                retrieve_options.lock().unwrap().push(options.clone());
                if let Some(rx) = retrieve_stream.lock().unwrap().take() {
                    return Ok(rx);
                }
                Ok(vec_to_receiver(retrieve_result.lock().unwrap().clone()))
            }
        }
    }

    async fn store(&self, instance: &InstanceData, token: Option<&str>) -> Result<Stored> {
        let cred = self.effective_token(token);
        let token = cred.as_deref();
        match self {
            Backend::DicomWeb { config, stow, .. } => {
                dicomweb_allows(config, DicomWebService::Stow)?;
                dicomweb::store(config, stow, instance, token).await.map(|()| Stored::New)
            }
            Backend::Dimse { config, pool, assocs, .. } => {
                dimse_allows(config, DimseService::CStore)?;
                dimse::store(config, pool, assocs, instance, token).await.map(|()| Stored::New)
            }
            Backend::LocalArchive(store) => archive::store(store, instance).await,
            #[cfg(test)]
            Backend::Test { store_calls, .. } => {
                store_calls.lock().unwrap().push(instance.clone());
                Ok(Stored::New)
            }
        }
    }

    async fn list_sop_classes(&self, id: &InstanceId, token: Option<&str>) -> Result<Option<ScopeInventory>> {
        let cred = self.effective_token(token);
        let token = cred.as_deref();
        match self {
            // Without QIDO-RS there is no cheap listing either.
            Backend::DicomWeb { config, .. } if !config.service_enabled(DicomWebService::Qido) => Ok(None),
            Backend::DicomWeb { qido, listings, .. } =>
                dicomweb::list_sop_classes(qido, listings, id, token).await.map(Some),
            Backend::LocalArchive(store) =>
                archive::list_sop_classes(store, id).await.map(Some),
            // No metadata-only listing for the DIMSE backend; callers fall
            // back to proposing the standard storage SOP classes.
            Backend::Dimse { .. } => Ok(None),
            #[cfg(test)]
            Backend::Test { inventory, .. } => Ok(inventory.clone()),
        }
    }

    async fn store_batch(&self, instances: &[InstanceData], token: Option<&str>) -> Vec<Result<Stored>> {
        let cred = self.effective_token(token);
        let token = cred.as_deref();
        match self {
            Backend::Dimse { config, .. } if !config.service_enabled(DimseService::CStore) =>
                instances.iter().map(|_| dimse_allows(config, DimseService::CStore).map(|()| Stored::New)).collect(),
            Backend::Dimse { config, pool, assocs, .. } =>
                dimse::store_batch(config, pool, assocs, instances, token).await
                    .into_iter().map(|o| o.map(|()| Stored::New)).collect(),
            Backend::LocalArchive(store) => archive::store_batch(store, instances).await,
            // Sequential per-instance stores; the DICOMweb client reuses its
            // pooled HTTP connection between them.
            _ => {
                let mut outcomes = Vec::with_capacity(instances.len());
                for instance in instances {
                    outcomes.push(self.store(instance, token).await);
                }
                outcomes
            }
        }
    }

    async fn store_stream(
        &self,
        mut instances: mpsc::Receiver<InstanceData>,
        outcomes: mpsc::Sender<Result<Stored>>,
        token: Option<&str>,
    ) {
        let cred = self.effective_token(token);
        let token = cred.as_deref();
        if let Backend::Dimse { config, pool, assocs, .. } = self
            && config.service_enabled(DimseService::CStore)
        {
            dimse::store_stream(config, pool, assocs, instances, outcomes, token).await;
            return;
        }
        // Everything else stores in batches as they arrive: the first batch is
        // on its way while the next instances are still being received.
        loop {
            let mut batch = Vec::with_capacity(STREAM_BATCH);
            while batch.len() < STREAM_BATCH {
                match instances.recv().await {
                    Some(instance) => batch.push(instance),
                    None => break,
                }
                // Take what has already arrived, but never wait for a full batch
                // while the sender has nothing more to give.
                if instances.is_empty() {
                    break;
                }
            }
            if batch.is_empty() {
                return;
            }
            for outcome in self.store_batch(&batch, token).await {
                if outcomes.send(outcome).await.is_err() {
                    return;
                }
            }
        }
    }

    async fn delete(&self, id: &InstanceId, _token: Option<&str>) -> Result<Option<usize>> {
        match self {
            Backend::LocalArchive(store) => archive::delete(store, id).await.map(Some),
            // Deletion is a local-archive-only extension; the proxy backends
            // (and the test stub) report it as unsupported.
            Backend::DicomWeb { .. } | Backend::Dimse { .. } => Ok(None),
            #[cfg(test)]
            Backend::Test { .. } => Ok(None),
        }
    }
}

// The JSON and bulk data side of WADO-RS (plan 28).
impl Backend {
    pub async fn metadata(
        &self,
        id: &InstanceId,
        token: Option<&str>,
        uris: &BulkUris,
    ) -> Result<mpsc::Receiver<Result<serde_json::Value>>> {
        let cred = self.effective_token(token);
        match self {
            Backend::LocalArchive(store) => archive::metadata(store, id, uris).await,
            Backend::DicomWeb { config, wado, .. } if config.encoding == BackendEncoding::Json => {
                dicomweb_allows(config, DicomWebService::Wado)?;
                note_relayed();
                dicomweb::metadata(wado, id, cred.as_deref(), uris).await
            }
            Backend::DicomWeb { .. } | Backend::Dimse { .. } => {
                let cache = self.retrieve_cache().ok_or_else(|| self.no_retrieve_cache())?;
                let options = RetrieveOptions::default();
                let retrieve = || self.retrieve(id, token, &options);
                cache.metadata(id, &cred, uris, retrieve).await
            }
            #[cfg(test)]
            Backend::Test { .. } => Err(anyhow!("the test backend has no metadata")),
        }
    }

    pub async fn bulkdata(
        &self,
        id: &InstanceUids,
        path: &TagPath,
        accept: Option<&str>,
        token: Option<&str>,
    ) -> Result<BulkResponse> {
        match self {
            Backend::LocalArchive(store) => archive::bulkdata(store, id, path).await.map(BulkResponse::Parts),
            Backend::DicomWeb { config, wado, .. } if config.encoding == BackendEncoding::Json => {
                dicomweb_allows(config, DicomWebService::Wado)?;
                let cred = self.effective_token(token);
                note_relayed();
                wado.bulkdata(id, path, accept, cred.as_deref()).await.map(BulkResponse::Relayed)
            }
            Backend::DicomWeb { .. } | Backend::Dimse { .. } =>
                self.cached_instance(id, token).await?.read_bulk(path).map(BulkResponse::Parts),
            #[cfg(test)]
            Backend::Test { .. } => Err(anyhow!("the test backend has no bulk data")),
        }
    }

    pub async fn frames(
        &self,
        id: &InstanceUids,
        frames: &[u32],
        accept: Option<&str>,
        token: Option<&str>,
    ) -> Result<BulkResponse> {
        match self {
            Backend::LocalArchive(store) => archive::frames(store, id, frames).await.map(BulkResponse::Parts),
            Backend::DicomWeb { config, wado, .. } if config.encoding == BackendEncoding::Json => {
                dicomweb_allows(config, DicomWebService::Wado)?;
                let cred = self.effective_token(token);
                note_relayed();
                wado.frames(id, frames, accept, cred.as_deref()).await.map(BulkResponse::Relayed)
            }
            Backend::DicomWeb { .. } | Backend::Dimse { .. } =>
                self.cached_instance(id, token).await?.read_frames(frames).map(BulkResponse::Parts),
            #[cfg(test)]
            Backend::Test { .. } => Err(anyhow!("the test backend has no frames")),
        }
    }

    /// One instance from the retrieve cache, for bulk data or frames; retrieved
    /// by this backend at instance level on a miss.
    async fn cached_instance(&self, id: &InstanceUids, token: Option<&str>) -> Result<retrieve_cache::Cached> {
        let cache = self.retrieve_cache().ok_or_else(|| self.no_retrieve_cache())?;
        let (scope, options) = (id.id(), RetrieveOptions::default());
        let retrieve = || self.retrieve(&scope, token, &options);
        cache.instance(id, &self.effective_token(token), retrieve).await
    }

    fn no_retrieve_cache(&self) -> anyhow::Error {
        let what = match self {
            Backend::DicomWeb { .. } => "a DICOMweb backend with encoding = \"binary\" need [dicomweb]",
            _ => "a DIMSE backend need [dimse_client]",
        };
        GatewayError::ServiceDisabled(format!(
            "WADO-RS metadata, bulk data and frames through {what} retrieve_cache and an instance directory"
        ))
        .into()
    }

    /// Relay a `BulkDataURI` a DICOMweb backend gave and `/metadata` rewrote
    /// to point at the gateway: `rest` is what followed the backend's
    /// `base_url`. Every other backend has no such URIs.
    pub async fn relay_bulkdata(&self, rest: &str, accept: Option<&str>, token: Option<&str>) -> Result<reqwest::Response> {
        let cred = self.effective_token(token);
        let token = cred.as_deref();
        match self {
            Backend::DicomWeb { config, wado, .. } => {
                dicomweb_allows(config, DicomWebService::Wado)?;
                note_relayed();
                wado.relay(rest, accept, token).await
            }
            _ => Err(GatewayError::NotFound("no relayed bulk data on this backend".into()).into()),
        }
    }

    /// The retrieve cache's current state, for the Performance tab.
    pub fn retrieve_cache_stats(&self) -> Option<retrieve_cache::CacheStats> {
        self.retrieve_cache().map(|cache| cache.stats())
    }
}

/// A WADO-RS retrieve of a scope `/metadata` retrieved completely, served from
/// the retrieve cache. C-GET and C-MOVE through the DIMSE frontend never ask.
fn complete_scope(
    cache: Option<&Arc<RetrieveCache>>,
    options: &RetrieveOptions,
    id: &InstanceId,
    cred: &Credential<'_>,
) -> Option<mpsc::Receiver<Result<InstanceData>>> {
    if !options.from_cache {
        return None;
    }
    cache?.complete_scope_instances(id, cred)
}

// ── Shared helpers ───────────────────────────────────────────────────────────────

/// Wrap a pre-collected `Vec<InstanceData>` in an already-filled channel —
/// used by the `Test` backend stub (all production backends stream).
#[cfg(test)]
fn vec_to_receiver(items: Vec<InstanceData>) -> mpsc::Receiver<Result<InstanceData>> {
    let (tx, rx) = mpsc::channel(items.len().max(1));
    for item in items {
        let _ = tx.try_send(Ok(item));
    }
    rx
}

#[cfg(test)]
#[path = "backend_tests.rs"]
mod tests;
