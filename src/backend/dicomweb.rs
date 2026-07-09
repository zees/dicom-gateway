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

use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_core::Tag;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;
use futures_util::future::join_all;
use tokio::sync::{mpsc, Semaphore};
use tracing::warn;

use crate::config::DicomWebConfig;
use crate::dicomweb::client::{
    echo::echo_dicomweb, qido::QidoClient, stow::StowClient, wado::WadoClient,
};
use crate::dimse::scp::mapping::{cfind_to_qido_params, qido_match_to_cfind_dataset};

use super::{vec_to_receiver, FindQuery, InstanceData, InstanceId};

pub(super) async fn echo(config: &Arc<DicomWebConfig>) -> Result<()> {
    echo_dicomweb(config).await?;
    Ok(())
}

pub(super) async fn find(
    qido: &Arc<QidoClient>,
    query: &FindQuery,
    token: Option<&str>,
) -> Result<Vec<InMemDicomObject>> {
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

pub(super) async fn retrieve(
    config: &Arc<DicomWebConfig>,
    qido: &Arc<QidoClient>,
    wado: &Arc<WadoClient>,
    id: &InstanceId,
    token: Option<&str>,
) -> Result<mpsc::Receiver<Result<InstanceData>>> {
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

pub(super) async fn store(
    stow: &Arc<StowClient>,
    instance: &InstanceData,
    token: Option<&str>,
) -> Result<()> {
    stow.store_instance(&instance.bytes, token).await?;
    Ok(())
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
