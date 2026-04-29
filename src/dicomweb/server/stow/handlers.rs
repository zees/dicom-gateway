//! Axum route handler for STOW-RS (PS3.18 §6.6).

use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::SystemTime;

use axum::{
    body::Bytes,
    extract::{ConnectInfo, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use dicom_object::from_reader;
use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;
use futures_util::stream::once;
use tracing::{debug, error, info, warn};

use dicom_ul::association::CloseSocket;
use std::io::{Read, Write};

use crate::{
    archive::store::extract_instance_metadata,
    backend::Backend,
    dimse::scu::{
        client::{establish_association_cstore, establish_association_cstore_tls},
        cstore::{execute_cstore, find_pc_for_abstract_syntax},
    },
    error::BrokerError,
    tui::state::TransferEntry,
    AppState,
};

struct StowInstance {
    sop_class_uid: String,
    sop_instance_uid: String,
    study_instance_uid: String,
    series_instance_uid: String,
    transfer_syntax_uid: String,
    dataset_bytes: Vec<u8>,
}

async fn parse_instances(
    content_type: &str,
    body: Bytes,
) -> Result<Vec<StowInstance>, BrokerError> {
    use dicom_core::Tag;
    const STUDY_UID:  Tag = Tag(0x0020, 0x000D);
    const SERIES_UID: Tag = Tag(0x0020, 0x000E);

    let boundary = multer::parse_boundary(content_type)
        .map_err(|e| BrokerError::Config(format!("Cannot parse multipart boundary: {e}")))?;

    let stream = once(async move { Ok::<Bytes, std::io::Error>(body) });
    let mut mp = multer::Multipart::new(stream, boundary);

    let mut instances = Vec::new();

    while let Some(field) = mp
        .next_field()
        .await
        .map_err(|e| BrokerError::Config(format!("Multipart read error: {e}")))?
    {
        let part = field
            .bytes()
            .await
            .map_err(|e| BrokerError::Config(format!("Failed to read part: {e}")))?;

        let dicom_obj = from_reader(Cursor::new(&part))
            .map_err(|e| BrokerError::DicomParse(format!("Not a valid DICOM file: {e}")))?;

        let sop_class = dicom_obj
            .meta()
            .media_storage_sop_class_uid()
            .trim_end_matches('\0')
            .to_string();
        let sop_instance = dicom_obj
            .meta()
            .media_storage_sop_instance_uid()
            .trim_end_matches('\0')
            .to_string();

        let inner = dicom_obj.into_inner();
        let study = inner.element_opt(STUDY_UID)
            .ok().flatten().and_then(|e| e.to_str().ok().map(|s| s.trim().to_string()))
            .unwrap_or_default();
        let series = inner.element_opt(SERIES_UID)
            .ok().flatten().and_then(|e| e.to_str().ok().map(|s| s.trim().to_string()))
            .unwrap_or_default();

        let ts = EXPLICIT_VR_LITTLE_ENDIAN.erased();
        let mut dataset_bytes = Vec::new();
        inner
            .write_dataset_with_ts(&mut dataset_bytes, &ts)
            .map_err(|e| BrokerError::DicomParse(format!("Failed to encode dataset: {e}")))?;

        instances.push(StowInstance {
            sop_class_uid: sop_class,
            sop_instance_uid: sop_instance,
            study_instance_uid: study,
            series_instance_uid: series,
            transfer_syntax_uid: EXPLICIT_VR_LITTLE_ENDIAN.uid().to_string(),
            dataset_bytes,
        });
    }

    Ok(instances)
}

// ─── Core blocking task ───────────────────────────────────────────────────────

fn run_cstore_inner<S: Read + Write + CloseSocket>(
    mut assoc: dicom_ul::ClientAssociation<S>,
    instances: Vec<StowInstance>,
) -> crate::error::Result<(Vec<String>, Vec<String>)> {
    let mut succeeded: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    for (msg_id, instance) in instances.into_iter().enumerate() {
        let pc_id = match find_pc_for_abstract_syntax(&assoc, &instance.sop_class_uid) {
            Some(id) => id,
            None => {
                warn!(sop_class = %instance.sop_class_uid, "No accepted presentation context");
                failed.push(instance.sop_instance_uid);
                continue;
            }
        };
        match execute_cstore(
            &mut assoc,
            pc_id,
            &instance.sop_class_uid,
            &instance.sop_instance_uid,
            instance.dataset_bytes,
            (msg_id + 1) as u16,
            None,
        ) {
            Ok(()) => {
                info!(sop_instance = %instance.sop_instance_uid, "Stored instance");
                succeeded.push(instance.sop_instance_uid);
            }
            Err(e) => {
                warn!(sop_instance = %instance.sop_instance_uid, error = %e, "Failed to store");
                failed.push(instance.sop_instance_uid);
            }
        }
    }

    assoc.release().map_err(|e| BrokerError::Dimse(e.to_string()))?;
    Ok((succeeded, failed))
}

// ─── Backend dispatch ─────────────────────────────────────────────────────────

async fn run_store(
    state: Arc<AppState>,
    instances: Vec<StowInstance>,
    peer_addr: String,
) -> crate::error::Result<(Vec<String>, Vec<String>)> {
    match state.backend.as_ref() {
        Backend::Dimse { config, semaphore } => {
            let config = Arc::clone(config);
            let mut sop_classes: Vec<(String, String)> = instances
                .iter()
                .map(|i| (i.sop_class_uid.clone(), i.transfer_syntax_uid.clone()))
                .collect();
            sop_classes.sort();
            sop_classes.dedup();

            let permit = Arc::clone(semaphore)
                .acquire_owned()
                .await
                .map_err(|_| BrokerError::Config("DIMSE semaphore closed".into()))?;

            let broker = Arc::clone(&state.broker);
            let transfer_meta: Vec<_> = instances.iter().map(|i| (
                i.sop_instance_uid.clone(),
                i.sop_class_uid.clone(),
                i.study_instance_uid.clone(),
                i.series_instance_uid.clone(),
            )).collect();
            let peer_addr_clone = peer_addr.clone();

            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                debug!("Establishing C-STORE association");
                if config.tls_server_name.is_some() {
                    run_cstore_inner(
                        establish_association_cstore_tls(&config, &sop_classes)?,
                        instances,
                    )
                } else {
                    run_cstore_inner(
                        establish_association_cstore(&config, &sop_classes)?,
                        instances,
                    )
                }
            })
            .await
            .map_err(|e| BrokerError::Config(format!("spawn_blocking join error: {e}")))?;

            if let Ok((ref succeeded, _)) = result {
                let succeeded_set: std::collections::HashSet<&str> =
                    succeeded.iter().map(|s| s.as_str()).collect();
                for (sop_instance, sop_class, study, series) in transfer_meta {
                    if succeeded_set.contains(sop_instance.as_str()) {
                        broker.push_incoming(TransferEntry {
                            seq: broker.next_seq(),
                            sop_instance_uid: sop_instance,
                            sop_class_uid: sop_class,
                            study_instance_uid: study,
                            series_instance_uid: series,
                            peer_aet: String::new(),
                            peer_addr: peer_addr_clone.clone(),
                            incoming: true,
                            time: SystemTime::now(),
                        });
                    }
                }
            }
            result
        }

        Backend::LocalArchive(store) => {
            let store = Arc::clone(store);
            let broker = Arc::clone(&state.broker);
            let transfer_meta: Vec<_> = instances.iter().map(|i| (
                i.sop_instance_uid.clone(),
                i.sop_class_uid.clone(),
                i.study_instance_uid.clone(),
                i.series_instance_uid.clone(),
            )).collect();

            let result = tokio::task::spawn_blocking(move || {
                let mut succeeded: Vec<String> = Vec::new();
                let mut failed: Vec<String> = Vec::new();

                for instance in instances {
                    let ts = EXPLICIT_VR_LITTLE_ENDIAN.erased();
                    let obj = match dicom_object::InMemDicomObject::read_dataset_with_ts(
                        std::io::Cursor::new(&instance.dataset_bytes),
                        &ts,
                    ) {
                        Ok(o) => o,
                        Err(e) => {
                            warn!(sop_instance = %instance.sop_instance_uid, error = %e, "Failed to parse DICOM dataset");
                            failed.push(instance.sop_instance_uid);
                            continue;
                        }
                    };

                    let meta = match extract_instance_metadata(&obj) {
                        Ok(m) => m,
                        Err(e) => {
                            warn!(sop_instance = %instance.sop_instance_uid, error = %e, "Failed to extract metadata");
                            failed.push(instance.sop_instance_uid);
                            continue;
                        }
                    };

                    match store.store_instance(&instance.dataset_bytes, &instance.transfer_syntax_uid, &meta) {
                        Ok(()) => {
                            info!(sop_instance = %instance.sop_instance_uid, "Stored instance in archive");
                            succeeded.push(instance.sop_instance_uid);
                        }
                        Err(e) => {
                            warn!(sop_instance = %instance.sop_instance_uid, error = %e, "Failed to store in archive");
                            failed.push(instance.sop_instance_uid);
                        }
                    }
                }

                Ok((succeeded, failed))
            })
            .await
            .map_err(|e| BrokerError::Config(format!("spawn_blocking join error: {e}")))?;

            if let Ok((ref succeeded, _)) = result {
                let succeeded_set: std::collections::HashSet<&str> =
                    succeeded.iter().map(|s| s.as_str()).collect();
                for (sop_instance, sop_class, study, series) in transfer_meta {
                    if succeeded_set.contains(sop_instance.as_str()) {
                        broker.push_incoming(TransferEntry {
                            seq: broker.next_seq(),
                            sop_instance_uid: sop_instance,
                            sop_class_uid: sop_class,
                            study_instance_uid: study,
                            series_instance_uid: series,
                            peer_aet: String::new(),
                            peer_addr: peer_addr.clone(),
                            incoming: true,
                            time: SystemTime::now(),
                        });
                    }
                }
            }
            result
        }

        Backend::DicomWeb { .. } => Err(BrokerError::Config(
            "DICOMWeb client backend is not supported for STOW store".into(),
        )),
    }
}

// ─── Route handler ────────────────────────────────────────────────────────────

/// `POST /dicomweb/studies`
pub async fn store_instances(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    info!("STOW-RS: store instances");

    let peer_addr = addr.to_string();

    let content_type = match headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        Some(ct) => ct.to_string(),
        None => return (StatusCode::BAD_REQUEST, "Missing Content-Type header").into_response(),
    };

    let instances = match parse_instances(&content_type, body).await {
        Ok(i) if i.is_empty() => {
            return (StatusCode::BAD_REQUEST, "No DICOM instances found in request body")
                .into_response()
        }
        Ok(i) => i,
        Err(e) => {
            error!(error = %e, "Failed to parse STOW-RS request body");
            return e.into_response();
        }
    };

    info!(count = instances.len(), "Parsed {} DICOM instances for STOW-RS", instances.len());

    match run_store(state, instances, peer_addr).await {
        Ok((succeeded, failed)) => {
            let status = if failed.is_empty() {
                StatusCode::OK
            } else if succeeded.is_empty() {
                StatusCode::CONFLICT
            } else {
                StatusCode::ACCEPTED
            };
            (status, Json(serde_json::json!({ "succeeded": succeeded, "failed": failed }))).into_response()
        }
        Err(e) => { error!(error = %e, "STOW-RS failed"); e.into_response() }
    }
}
