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
//! Local file archive backend backed by SQLite.

use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_object::InMemDicomObject;
use tokio::sync::mpsc;

use crate::archive::ArchiveStore;

use super::{FindQuery, InstanceData, InstanceId};

pub(super) async fn echo(store: &Arc<ArchiveStore>) -> Result<()> {
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || store.ping()).await??;
    Ok(())
}

pub(super) async fn find(
    store: &Arc<ArchiveStore>,
    query: &FindQuery,
) -> Result<Vec<InMemDicomObject>> {
    use crate::archive::{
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

pub(super) async fn retrieve(
    store: &Arc<ArchiveStore>,
    id: &InstanceId,
) -> Result<mpsc::Receiver<Result<InstanceData>>> {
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
            // Files are stored as Part-10; return the bare dataset
            // bytes the message paths expect (legacy bare files pass
            // through unchanged).
            let result = crate::archive::read_instance_bytes(&si.file_path)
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

/// Distinct SOP Class UIDs within a retrieve scope, answered from the
/// SQLite index — the archive is the one backend that knows the stored
/// classes exactly.
pub(super) async fn list_sop_classes(
    store: &Arc<ArchiveStore>,
    id: &InstanceId,
) -> Result<Vec<String>> {
    use crate::archive::ScopeColumn;
    let store = Arc::clone(store);
    let (column, uid) = match id {
        InstanceId::Study { study_uid } => (ScopeColumn::Study, study_uid.clone()),
        InstanceId::Series { series_uid, .. } => (ScopeColumn::Series, series_uid.clone()),
        InstanceId::Instance { sop_uid, .. } => (ScopeColumn::Instance, sop_uid.clone()),
    };
    tokio::task::spawn_blocking(move || store.list_sop_classes(column, &uid)).await?
}

pub(super) async fn store(
    store: &Arc<ArchiveStore>,
    instance: &InstanceData,
) -> Result<()> {
    use crate::archive::{extract_instance_metadata, ARCHIVE_INDEXED_TAGS};
    use crate::dimse::scp::mapping::TAG_TREATMENT_SITE;
    use crate::dimse::scp::pdu::read_sparse_dataset;

    let store = Arc::clone(store);
    let bytes = instance.bytes.clone();
    let ts = instance.transfer_syntax.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        // Sparse read: only the indexed attributes are materialized; the
        // scan stops before PixelData, so indexing costs the header region
        // of the dataset, not the instance size.
        let obj = read_sparse_dataset(&bytes, &ts, ARCHIVE_INDEXED_TAGS, TAG_TREATMENT_SITE)
            .map_err(|e| anyhow!("Failed to decode dataset: {e}"))?;
        let meta = extract_instance_metadata(&obj)?;
        store.store_instance(&bytes, &ts, &meta)?;
        Ok(())
    })
    .await??;
    Ok(())
}
