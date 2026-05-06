/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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

use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_core::Tag;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::{EXPLICIT_VR_LITTLE_ENDIAN, IMPLICIT_VR_LITTLE_ENDIAN};
use dicom_transfer_syntax_registry::TransferSyntaxIndex;
use dicom_ul::association::{CloseSocket, SyncAssociation};
use dicom_ul::ClientAssociation;
use futures_util::future::join_all;
use tokio::sync::{mpsc, Semaphore};
use tracing::warn;

pub mod tls;

use crate::{
    archive::store::ArchiveStore,
    config::{aet_implied_port, DicomWebConfig, DimseClientConfig, RetrieveMethod},
    dicomweb::client::{
        echo::echo_dicomweb, qido::QidoClient, stow::StowClient, wado::WadoClient,
    },
    dimse::scp::mapping::{cfind_to_qido_params, qido_match_to_cfind_dataset},
    dimse::scu::{
        cfind::{execute_cfind, find_study_root_pc},
        cget::{execute_cget, find_study_root_get_pc, CGetResult},
        client::{
            establish_association, establish_association_cget, establish_association_cget_tls,
            establish_association_cmove, establish_association_cmove_tls,
            establish_association_cstore, establish_association_cstore_tls,
            establish_association_echo, establish_association_echo_tls, establish_association_tls,
        },
        cmove::{execute_cmove, find_study_root_move_pc},
        cstore::{execute_cstore, find_pc_for_abstract_syntax},
        echo::execute_cecho,
        encode::{encode_identifier_dataset, encode_str, encode_uid},
    },
};

// ── Shared data types ──────────────────────────────────────────────────────────

/// Protocol-neutral query for a find/search operation.
pub struct FindQuery {
    pub level: String,
    pub identifier: InMemDicomObject,
}

/// Hierarchical scope for a retrieve operation.
pub enum InstanceId {
    Study   { study_uid: String },
    Series  { study_uid: String, series_uid: String },
    Instance { study_uid: String, series_uid: String, sop_uid: String },
}

/// A single DICOM instance as raw bytes with its key identifiers.
#[derive(Clone)]
pub struct InstanceData {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    pub transfer_syntax: String,
    pub bytes: Vec<u8>,
}

impl From<CGetResult> for InstanceData {
    fn from(r: CGetResult) -> Self {
        Self {
            sop_class_uid: r.sop_class_uid,
            sop_instance_uid: r.sop_instance_uid,
            transfer_syntax: r.transfer_syntax_uid,
            bytes: r.dataset_bytes,
        }
    }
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
    /// Forward to a DICOMWeb server (used by DIMSE SCP frontend).
    DicomWeb {
        config: Arc<DicomWebConfig>,
        qido: Arc<QidoClient>,
        wado: Arc<WadoClient>,
        stow: Arc<StowClient>,
    },
    /// Reach a PACS via DIMSE SCU (used by DICOMWeb HTTP frontend or DIMSE SCP proxy).
    Dimse {
        config: Arc<DimseClientConfig>,
        semaphore: Arc<Semaphore>,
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
    },
}

// ── BackendTrait ───────────────────────────────────────────────────────────────

pub trait BackendTrait: Send + Sync {
    async fn echo(&self) -> Result<()>;
    async fn find(&self, query: &FindQuery, token: Option<&str>) -> Result<Vec<InMemDicomObject>>;
    async fn retrieve(&self, id: &InstanceId, token: Option<&str>) -> Result<mpsc::Receiver<Result<InstanceData>>>;
    async fn store(&self, instance: &InstanceData, token: Option<&str>) -> Result<()>;
}

// ── impl BackendTrait for Backend ──────────────────────────────────────────────

impl BackendTrait for Backend {
    // ── echo ──────────────────────────────────────────────────────────────────

    async fn echo(&self) -> Result<()> {
        match self {
            Backend::DicomWeb { config, .. } => {
                echo_dicomweb(config).await?;
                Ok(())
            }
            Backend::Dimse { config, semaphore } => {
                let _permit = semaphore.acquire().await?;
                let cfg = Arc::clone(config);
                tokio::task::spawn_blocking(move || -> Result<()> {
                    if cfg.use_tls_enabled() {
                        do_echo(establish_association_echo_tls(&cfg, None)?)
                    } else {
                        do_echo(establish_association_echo(&cfg, None)?)
                    }
                })
                .await??;
                Ok(())
            }
            Backend::LocalArchive(store) => {
                let store = Arc::clone(store);
                tokio::task::spawn_blocking(move || store.ping()).await??;
                Ok(())
            }
            #[cfg(test)]
            Backend::Test { echo_ok, .. } => {
                if *echo_ok { Ok(()) } else { Err(anyhow!("test echo failure")) }
            }
        }
    }

    // ── find ──────────────────────────────────────────────────────────────────

    async fn find(&self, query: &FindQuery, token: Option<&str>) -> Result<Vec<InMemDicomObject>> {
        match self {
            Backend::DicomWeb { qido, .. } => {
                let filters = cfind_to_qido_params(&query.identifier);
                let level = query.level.as_str();
                let resp_level = match level {
                    "PATIENT" => "STUDY",
                    "IMAGE"   => "IMAGE",
                    other     => other,
                };
                let matches = match level {
                    "STUDY" | "PATIENT" => qido.query_studies(&filters, token).await?,
                    "SERIES"            => qido.query_series(&filters, token).await?,
                    "IMAGE"             => qido.query_instances(&filters, token).await?,
                    other => {
                        warn!(level = other, "Unknown QR level; defaulting to STUDY");
                        qido.query_studies(&filters, token).await?
                    }
                };
                matches
                    .iter()
                    .map(|m| qido_match_to_cfind_dataset(m, resp_level))
                    .collect()
            }

            Backend::Dimse { config, semaphore } => {
                let permit = Arc::clone(semaphore).acquire_owned().await?;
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

            Backend::LocalArchive(store) => {
                use crate::archive::store::{
                    cfind_to_archive_filters, instance_row_to_cfind_dataset,
                    requested_tags, series_row_to_cfind_dataset, study_row_to_cfind_dataset,
                };
                let store = Arc::clone(store);
                let filters = cfind_to_archive_filters(&query.identifier);
                let req = requested_tags(&query.identifier);
                let level = query.level.clone();
                tokio::task::spawn_blocking(move || -> Result<Vec<InMemDicomObject>> {
                    let rows: Vec<InMemDicomObject> = match level.as_str() {
                        "SERIES" => store
                            .find_series(&filters)?
                            .iter()
                            .filter_map(|r| series_row_to_cfind_dataset(r, &req).ok())
                            .collect(),
                        "IMAGE" | "INSTANCE" => store
                            .find_instances(&filters)?
                            .iter()
                            .filter_map(|r| instance_row_to_cfind_dataset(r, &req).ok())
                            .collect(),
                        _ => store
                            .find_studies(&filters)?
                            .iter()
                            .filter_map(|r| study_row_to_cfind_dataset(r, &req).ok())
                            .collect(),
                    };
                    Ok(rows)
                })
                .await?
            }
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

    // ── retrieve ──────────────────────────────────────────────────────────────

    async fn retrieve(&self, id: &InstanceId, token: Option<&str>) -> Result<mpsc::Receiver<Result<InstanceData>>> {
        match self {
            Backend::DicomWeb { config, qido, wado, .. } => {
                const STUDY_UID_TAG: Tag = Tag(0x0020, 0x000D);
                const SERIES_UID_TAG: Tag = Tag(0x0020, 0x000E);
                const SOP_INSTANCE_UID_TAG: Tag = Tag(0x0008, 0x0018);

                // Parallel path: for large series, pre-fetch instance UIDs via QIDO
                // and issue concurrent instance-level WADO-RS GETs.
                if let InstanceId::Series { study_uid, series_uid } = id
                    && let Some(threshold) = config.parallel_retrieve_threshold {
                        let max_conn = config.max_parallel_connections;
                        match qido.query_instances(&[
                            (STUDY_UID_TAG, study_uid.clone()),
                            (SERIES_UID_TAG, series_uid.clone()),
                        ], token).await {
                            Err(e) => warn!(
                                error = %e,
                                "QIDO-RS instance pre-fetch failed, falling back to serial WADO-RS"
                            ),
                            Ok(instances) if instances.len() >= threshold => {
                                let sop_uids: Vec<String> = instances
                                    .iter()
                                    .filter_map(|obj| obj.element(SOP_INSTANCE_UID_TAG).ok())
                                    .filter_map(|e| e.value().to_str().ok().map(|s| s.to_string()))
                                    .collect();
                                return retrieve_series_parallel(
                                    Arc::clone(wado),
                                    study_uid.clone(),
                                    series_uid.clone(),
                                    sop_uids,
                                    max_conn,
                                    token.map(String::from),
                                ).await.map(vec_to_receiver);
                            }
                            Ok(_) => {} // below threshold — fall through to serial path
                        }
                    }

                // Serial path: single WADO-RS request returning a multipart stream.
                let mut rx = match id {
                    InstanceId::Study { study_uid } =>
                        wado.retrieve_study(study_uid, token).await?,
                    InstanceId::Series { study_uid, series_uid } =>
                        wado.retrieve_series(study_uid, series_uid, token).await?,
                    InstanceId::Instance { study_uid, series_uid, sop_uid } =>
                        wado.retrieve_instance(study_uid, series_uid, sop_uid, token).await?,
                };
                let ts = EXPLICIT_VR_LITTLE_ENDIAN.erased();
                let mut results = Vec::new();
                while let Some(item) = rx.recv().await {
                    match item {
                        Err(e) => warn!(error = %e, "WADO-RS instance error during retrieve"),
                        Ok(wi) => {
                            let mut bytes = Vec::new();
                            wi.object
                                .write_dataset_with_ts(&mut bytes, &ts)
                                .map_err(|e| anyhow!("Failed to encode WADO-RS instance: {e}"))?;
                            results.push(InstanceData {
                                sop_class_uid: wi.sop_class_uid,
                                sop_instance_uid: wi.sop_instance_uid,
                                transfer_syntax: EXPLICIT_VR_LITTLE_ENDIAN.uid().to_string(),
                                bytes,
                            });
                        }
                    }
                }
                Ok(vec_to_receiver(results))
            }

            Backend::Dimse { config, semaphore } => {
                let permit = Arc::clone(semaphore).acquire_owned().await?;
                let cfg = Arc::clone(config);
                let tok = token.map(String::from);
                let id_bytes = instance_id_to_bytes(id);
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let results: Vec<CGetResult> = match &cfg.retrieve_method {
                        RetrieveMethod::CGet => {
                            if cfg.use_tls_enabled() {
                                do_cget(establish_association_cget_tls(&cfg, tok.as_deref())?, id_bytes)
                            } else {
                                do_cget(establish_association_cget(&cfg, tok.as_deref())?, id_bytes)
                            }?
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
                                do_cmove(establish_association_cmove_tls(&cfg, tok.as_deref())?, id_bytes, &move_aet, move_port)
                            } else {
                                do_cmove(establish_association_cmove(&cfg, tok.as_deref())?, id_bytes, &move_aet, move_port)
                            }?
                        }
                    };
                    Ok(vec_to_receiver(results.into_iter().map(InstanceData::from).collect()))
                })
                .await?
            }

            Backend::LocalArchive(store) => {
                let store = Arc::clone(store);
                let id = match id {
                    InstanceId::Study   { study_uid }    => ("study",    study_uid.clone(),  String::new(), String::new()),
                    InstanceId::Series  { series_uid, .. } => ("series",   series_uid.clone(), String::new(), String::new()),
                    InstanceId::Instance { sop_uid, .. }  => ("instance", sop_uid.clone(),    String::new(), String::new()),
                };
                // Phase 1: DB query — returns only metadata (file paths), no file bytes.
                let stored = tokio::task::spawn_blocking(move || {
                    match id.0 {
                        "study"    => store.get_instances_for_study(&id.1),
                        "series"   => store.get_instances_for_series(&id.1),
                        _          => store.get_instance(&id.1),
                    }
                })
                .await??;
                // Phase 2: Stream file reads over a bounded channel. The sender
                // pauses when the receiver is not consuming, bounding peak memory
                // to a small number of in-flight instances regardless of study size.
                let (tx, rx) = mpsc::channel(4);
                tokio::task::spawn_blocking(move || {
                    for si in stored {
                        let result = std::fs::read(&si.file_path)
                            .map_err(|e| anyhow!("Cannot read archive file: {e}"))
                            .map(|bytes| InstanceData {
                                sop_class_uid: si.sop_class_uid,
                                sop_instance_uid: si.sop_instance_uid,
                                transfer_syntax: si.transfer_syntax,
                                bytes,
                            });
                        if tx.blocking_send(result).is_err() {
                            break; // receiver dropped; stop reading
                        }
                    }
                });
                Ok(rx)
            }
            #[cfg(test)]
            Backend::Test { retrieve_result, .. } => {
                Ok(vec_to_receiver(retrieve_result.lock().unwrap().clone()))
            }
        }
    }

    // ── store ─────────────────────────────────────────────────────────────────

    async fn store(&self, instance: &InstanceData, token: Option<&str>) -> Result<()> {
        match self {
            Backend::DicomWeb { stow, .. } => {
                stow.store_instance(&instance.bytes, token).await?;
                Ok(())
            }

            Backend::Dimse { config, semaphore } => {
                let _permit = semaphore.acquire().await?;
                let cfg = Arc::clone(config);
                let tok = token.map(String::from);
                let sop_classes = vec![(
                    instance.sop_class_uid.clone(),
                    instance.transfer_syntax.clone(),
                )];
                let bytes = instance.bytes.clone();
                let sop_class = instance.sop_class_uid.clone();
                let sop_instance = instance.sop_instance_uid.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    if cfg.use_tls_enabled() {
                        do_cstore_single(establish_association_cstore_tls(&cfg, &sop_classes, tok.as_deref())?, &sop_class, &sop_instance, bytes)
                    } else {
                        do_cstore_single(establish_association_cstore(&cfg, &sop_classes, tok.as_deref())?, &sop_class, &sop_instance, bytes)
                    }
                })
                .await??;
                Ok(())
            }

            #[cfg(test)]
            Backend::Test { store_calls, .. } => {
                store_calls.lock().unwrap().push(instance.clone());
                Ok(())
            }
            Backend::LocalArchive(store) => {
                use crate::archive::store::extract_instance_metadata;
                let store = Arc::clone(store);
                let bytes = instance.bytes.clone();
                let ts = instance.transfer_syntax.clone();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let obj = {
                        let ts_entry = IMPLICIT_VR_LITTLE_ENDIAN.erased();
                        let ts_obj = dicom_transfer_syntax_registry::TransferSyntaxRegistry
                            .get(&ts)
                            .unwrap_or(&ts_entry);
                        InMemDicomObject::read_dataset_with_ts(
                            std::io::Cursor::new(&bytes),
                            ts_obj,
                        )
                        .map_err(|e| anyhow!("Failed to decode dataset: {e}"))?
                    };
                    let meta = extract_instance_metadata(&obj)?;
                    store.store_instance(&bytes, &ts, &meta)?;
                    Ok(())
                })
                .await??;
                Ok(())
            }
        }
    }
}

// ── Helpers ────────────────────────────────────────────────────────────────────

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

fn do_cget<S>(mut assoc: ClientAssociation<S>, id_bytes: Vec<u8>) -> Result<Vec<CGetResult>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let pc_id = find_study_root_get_pc(&assoc)?;
    let results = execute_cget(&mut assoc, pc_id, 1, id_bytes)?;
    let _ = assoc.release();
    Ok(results)
}

fn do_cmove<S>(
    mut assoc: ClientAssociation<S>,
    id_bytes: Vec<u8>,
    move_aet: &str,
    move_port: u16,
) -> Result<Vec<CGetResult>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let pc_id = find_study_root_move_pc(&assoc)?;
    let results = execute_cmove(&mut assoc, pc_id, 1, id_bytes, move_aet, move_port)?;
    let _ = assoc.release();
    Ok(results)
}

fn do_cstore_single<S>(
    mut assoc: ClientAssociation<S>,
    sop_class: &str,
    sop_instance: &str,
    bytes: Vec<u8>,
) -> Result<()>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let pc_id = find_pc_for_abstract_syntax(&assoc, sop_class)
        .ok_or_else(|| anyhow!("No presentation context for {sop_class}"))?;
    execute_cstore(&mut assoc, pc_id, sop_class, sop_instance, bytes, 1, None)?;
    let _ = assoc.release();
    Ok(())
}

/// Wrap a pre-collected `Vec<InstanceData>` in an already-filled channel so that
/// backends which cannot stream (DicomWeb, Dimse) satisfy the `Receiver` return type.
fn vec_to_receiver(items: Vec<InstanceData>) -> mpsc::Receiver<Result<InstanceData>> {
    let (tx, rx) = mpsc::channel(items.len().max(1));
    for item in items {
        let _ = tx.try_send(Ok(item));
    }
    rx
}

/// Retrieve a set of instances in parallel, each via a dedicated WADO-RS instance-level GET.
///
/// Concurrency is bounded by `max_connections` via a semaphore. Individual instance errors
/// are logged as warnings and skipped, consistent with the serial path.
async fn retrieve_series_parallel(
    wado: Arc<WadoClient>,
    study_uid: String,
    series_uid: String,
    sop_uids: Vec<String>,
    max_connections: usize,
    token: Option<String>,
) -> Result<Vec<InstanceData>> {
    let sem = Arc::new(Semaphore::new(max_connections));

    let tasks: Vec<_> = sop_uids.into_iter().map(|sop_uid| {
        let wado = Arc::clone(&wado);
        let sem = Arc::clone(&sem);
        let study_uid = study_uid.clone();
        let series_uid = series_uid.clone();
        let tok = token.clone();
        tokio::spawn(async move {
            let _permit = sem.acquire_owned().await
                .map_err(|e| anyhow!("Parallel retrieve semaphore closed: {e}"))?;
            let mut rx = wado.retrieve_instance(&study_uid, &series_uid, &sop_uid, tok.as_deref()).await?;
            let wi = rx.recv().await
                .ok_or_else(|| anyhow!("WADO-RS returned no data for instance {sop_uid}"))??;
            let ts = EXPLICIT_VR_LITTLE_ENDIAN.erased();
            let mut bytes = Vec::new();
            wi.object
                .write_dataset_with_ts(&mut bytes, &ts)
                .map_err(|e| anyhow!("Failed to encode instance {sop_uid}: {e}"))?;
            Ok::<InstanceData, anyhow::Error>(InstanceData {
                sop_class_uid: wi.sop_class_uid,
                sop_instance_uid: wi.sop_instance_uid,
                transfer_syntax: EXPLICIT_VR_LITTLE_ENDIAN.uid().to_string(),
                bytes,
            })
        })
    }).collect();

    let mut results = Vec::with_capacity(tasks.len());
    for outcome in join_all(tasks).await {
        match outcome {
            Err(e) => warn!(error = %e, "WADO-RS parallel retrieve task panicked"),
            Ok(Err(e)) => warn!(error = %e, "WADO-RS parallel instance error"),
            Ok(Ok(instance)) => results.push(instance),
        }
    }
    Ok(results)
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
    use std::sync::Arc;

    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_object::InMemDicomObject;
    use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::archive::store::ArchiveStore;
    use crate::config::DicomWebConfig;
    use crate::dicomweb::client::{qido::QidoClient, stow::StowClient, wado::WadoClient};

    use super::{Backend, BackendTrait, FindQuery, InstanceData, InstanceId};

    // ── Shared helpers ────────────────────────────────────────────────────────

    fn dw_cfg(base_url: String) -> DicomWebConfig {
        DicomWebConfig {
            base_url,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 20,
        }
    }

    fn dicomweb_backend(cfg: &DicomWebConfig) -> Backend {
        Backend::DicomWeb {
            config: Arc::new(cfg.clone()),
            qido: Arc::new(QidoClient::new(cfg)),
            wado: Arc::new(WadoClient::new(cfg)),
            stow: Arc::new(StowClient::new(cfg)),
        }
    }

    /// Minimal dataset with the four mandatory UID tags.
    fn minimal_obj() -> InMemDicomObject {
        let mut obj = InMemDicomObject::new_empty();
        for (tag, vr, val) in [
            (Tag(0x0008, 0x0016), VR::UI, "1.2.840.10008.5.1.4.1.1.2"),
            (Tag(0x0008, 0x0018), VR::UI, "1.2.3.4.5"),
            (Tag(0x0020, 0x000D), VR::UI, "1.2.3"),
            (Tag(0x0020, 0x000E), VR::UI, "1.2.3.4"),
        ] {
            obj.put(DataElement::new(tag, vr, PrimitiveValue::Str(val.to_string())));
        }
        obj
    }

    /// Serialize `minimal_obj()` to IMPLICIT_VR_LE bytes, wrapped in InstanceData.
    fn minimal_instance() -> InstanceData {
        let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
        let mut bytes = Vec::new();
        minimal_obj().write_dataset_with_ts(&mut bytes, &ts).unwrap();
        InstanceData {
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
            sop_instance_uid: "1.2.3.4.5".to_string(),
            transfer_syntax: "1.2.840.10008.1.2".to_string(),
            bytes,
        }
    }

    async fn archive_backend(dir: &std::path::Path) -> Backend {
        let path = dir.to_path_buf();
        let store = tokio::task::spawn_blocking(move || ArchiveStore::open(path))
            .await
            .unwrap()
            .unwrap();
        Backend::LocalArchive(Arc::new(store))
    }

    // ── LocalArchive ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn local_archive_echo_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let backend = archive_backend(dir.path()).await;
        backend.echo().await.unwrap();
    }

    #[tokio::test]
    async fn local_archive_store_then_find_returns_study() {
        let dir = tempfile::tempdir().unwrap();
        let backend = archive_backend(dir.path()).await;

        backend.store(&minimal_instance(), None).await.unwrap();

        let query = FindQuery { level: "STUDY".to_string(), identifier: minimal_obj() };
        let results = backend.find(&query, None).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn local_archive_store_then_retrieve_by_study_uid() {
        let dir = tempfile::tempdir().unwrap();
        let backend = archive_backend(dir.path()).await;

        backend.store(&minimal_instance(), None).await.unwrap();

        let id = InstanceId::Study { study_uid: "1.2.3".to_string() };
        let mut rx = backend.retrieve(&id, None).await.unwrap();
        let instance = rx.recv().await.unwrap().unwrap();
        assert_eq!(instance.sop_instance_uid, "1.2.3.4.5");
        assert!(rx.recv().await.is_none());
    }

    // ── DicomWeb backend ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn dicomweb_backend_echo_calls_health_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        dicomweb_backend(&dw_cfg(server.uri())).echo().await.unwrap();
    }

    #[tokio::test]
    async fn dicomweb_backend_find_study_parses_qido_response() {
        let server = MockServer::start().await;
        let study_json = serde_json::json!([{
            "0020000D": {"vr": "UI", "Value": ["1.2.3"]},
            "00100010": {"vr": "PN", "Value": [{"Alphabetic": "Doe^John"}]}
        }]);
        Mock::given(method("GET"))
            .and(path("/studies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(study_json))
            .mount(&server)
            .await;

        let backend = dicomweb_backend(&dw_cfg(server.uri()));
        let query = FindQuery { level: "STUDY".to_string(), identifier: minimal_obj() };
        let results = backend.find(&query, None).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn dicomweb_backend_retrieve_instance_calls_wado() {
        use dicom_object::{meta::FileMetaTableBuilder, FileDicomObject};

        let server = MockServer::start().await;
        let sop_uid = "1.2.3.4.5";
        let sop_class = "1.2.840.10008.5.1.4.1.1.2";

        let meta = FileMetaTableBuilder::new()
            .media_storage_sop_class_uid(sop_class)
            .media_storage_sop_instance_uid(sop_uid)
            .transfer_syntax("1.2.840.10008.1.2.1")
            .build()
            .unwrap();
        let file_obj = FileDicomObject::new_empty_with_meta(meta);
        let mut part_bytes = Vec::new();
        file_obj.write_all(&mut part_bytes).unwrap();

        let boundary = "test_bnd";
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Type: application/dicom\r\n\r\n");
        body.extend_from_slice(&part_bytes);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        let ct = format!("multipart/related; type=\"application/dicom\"; boundary={boundary}");

        Mock::given(method("GET"))
            .and(path(format!("/studies/1.2.3/series/1.2.3.4/instances/{sop_uid}")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, &ct))
            .mount(&server)
            .await;

        let backend = dicomweb_backend(&dw_cfg(server.uri()));
        let id = InstanceId::Instance {
            study_uid: "1.2.3".to_string(),
            series_uid: "1.2.3.4".to_string(),
            sop_uid: sop_uid.to_string(),
        };
        let mut rx = backend.retrieve(&id, None).await.unwrap();
        let instance = rx.recv().await.unwrap().unwrap();
        assert_eq!(instance.sop_instance_uid, sop_uid);
    }

    #[tokio::test]
    async fn dicomweb_backend_store_posts_to_stow() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/studies"))
            .and(header("content-type", "application/dicom"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        dicomweb_backend(&dw_cfg(server.uri()))
            .store(&minimal_instance(), None)
            .await
            .unwrap();
    }
}
