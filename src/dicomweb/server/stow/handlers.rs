//! Axum route handler for STOW-RS (PS3.18 §6.6).

use std::io::Cursor;
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use dicom_object::from_reader;
use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;
use futures_util::stream::once;
use tracing::{debug, error, info, warn};

use crate::{
    dimse::scu::{
        client::establish_association_cstore,
        cstore::{execute_cstore, find_pc_for_abstract_syntax},
    },
    error::BrokerError,
    AppState,
};

struct StowInstance {
    sop_class_uid: String,
    sop_instance_uid: String,
    transfer_syntax_uid: String,
    dataset_bytes: Vec<u8>,
}

async fn parse_instances(
    content_type: &str,
    body: Bytes,
) -> Result<Vec<StowInstance>, BrokerError> {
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

        let ts = EXPLICIT_VR_LITTLE_ENDIAN.erased();
        let mut dataset_bytes = Vec::new();
        dicom_obj
            .into_inner()
            .write_dataset_with_ts(&mut dataset_bytes, &ts)
            .map_err(|e| BrokerError::DicomParse(format!("Failed to encode dataset: {e}")))?;

        instances.push(StowInstance {
            sop_class_uid: sop_class,
            sop_instance_uid: sop_instance,
            transfer_syntax_uid: EXPLICIT_VR_LITTLE_ENDIAN.uid().to_string(),
            dataset_bytes,
        });
    }

    Ok(instances)
}

/// `POST /dicomweb/studies`
pub async fn store_instances(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    info!("STOW-RS: store instances");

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

    let mut sop_classes: Vec<(String, String)> = instances
        .iter()
        .map(|i| (i.sop_class_uid.clone(), i.transfer_syntax_uid.clone()))
        .collect();
    sop_classes.sort();
    sop_classes.dedup();

    let permit = match Arc::clone(&state.dimse_semaphore).acquire_owned().await {
        Ok(p) => p,
        Err(_) => return BrokerError::Config("DIMSE semaphore closed".into()).into_response(),
    };

    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;

        debug!("Establishing C-STORE association");
        let mut assoc = establish_association_cstore(&state.config.dimse, &sop_classes)?;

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
        Ok::<_, BrokerError>((succeeded, failed))
    })
    .await;

    match result {
        Ok(Ok((succeeded, failed))) => {
            let status = if failed.is_empty() {
                StatusCode::OK
            } else if succeeded.is_empty() {
                StatusCode::CONFLICT
            } else {
                StatusCode::ACCEPTED
            };
            (status, Json(serde_json::json!({ "succeeded": succeeded, "failed": failed }))).into_response()
        }
        Ok(Err(e)) => { error!(error = %e, "STOW-RS C-STORE failed"); e.into_response() }
        Err(e) => {
            error!("spawn_blocking join error: {e}");
            BrokerError::Config(format!("spawn_blocking join error: {e}")).into_response()
        }
    }
}
