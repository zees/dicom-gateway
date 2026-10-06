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
//!
//! Every blocking task goes through [`BackendPhases`], which splits the
//! backend time an operation sees into database work, file work, the wait
//! for a worker thread and the wait for the operation to pick the result up.

use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_object::InMemDicomObject;
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tracing::info;

use crate::{
    archive::{ArchiveStore, StoredInstance},
    perf::BackendPhases,
};

use super::{FindQuery, InstanceData, InstanceId, InstanceUids, ScopeInventory, Stored};
use crate::dicomweb::json::{BulkUris, TagPath};
use crate::dicomweb::part10_read::{self, BulkValue, InstanceMeta};
use crate::error::GatewayError;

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
    let phases = BackendPhases::archive();
    let timing = phases.clone();
    phases.spawn_blocking(move || -> Result<Vec<InMemDicomObject>> {
        // Only the queries are database time; building the response datasets
        // from the rows is the gateway's own work.
        let rows: Vec<InMemDicomObject> = match level.as_str() {
            "SERIES" => timing
                .db(|| store.find_series(&filters))?
                .iter()
                .filter_map(|r| series_row_to_cfind_dataset(r, &req).ok())
                .collect(),
            "IMAGE" | "INSTANCE" => timing
                .db(|| store.find_instances(&filters))?
                .iter()
                .filter_map(|r| instance_row_to_cfind_dataset(r, &req).ok())
                .collect(),
            _ => timing
                .db(|| store.find_studies(&filters))?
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
    let phases = BackendPhases::archive();
    // Phase 1: DB query — returns only metadata (file paths), no file bytes.
    let timing = phases.clone();
    let stored = phases
        .spawn_blocking(move || {
            timing.db(|| match id.0 {
                "study"    => store.get_instances_for_study(&id.1),
                "series"   => store.get_instances_for_series(&id.1),
                _          => store.get_instance(&id.1),
            })
        })
        .await??;
    // Phase 2: Read the files several at a time, handed on in index order over
    // a bounded channel. Reading stops while the receiver is not consuming, so
    // at most READS_IN_FLIGHT reads plus the channel's capacity are held,
    // regardless of study size. Large files are only opened here; their bytes
    // are read while they are sent. The payload carries these phases along, so
    // those reads still count as this operation's file work and backend time,
    // not as delivery.
    //
    // The depth is READ_AHEAD_INSTANCES because a shallow queue makes the
    // reads wait for the consumer one by one even when it is keeping up; an
    // instance held in memory here is below STREAM_FROM_FILE_MIN, so the
    // queue is worth at most 64 MiB — the same ceiling as the read-ahead
    // budget the other two backends are bounded by.
    let (tx, rx) = mpsc::channel(READ_AHEAD_INSTANCES);
    let timing = phases.clone();
    let reads = futures_util::stream::iter(stored)
        .map(move |si| {
            let timing = phases.clone();
            phases.spawn_detached(move || read_instance(si, &timing))
        })
        .buffered(READS_IN_FLIGHT);
    tokio::spawn(async move {
        let mut reads = std::pin::pin!(reads);
        while let Some(read) = reads.next().await {
            let result = read.unwrap_or_else(|e| Err(anyhow!("Archive read task failed: {e}")));
            timing.handoff();
            if tx.send(result).await.is_err() {
                break; // receiver dropped; stop reading
            }
        }
        // Closing the channel is a handoff too: the stream's last wait ends here.
        timing.handoff();
    });
    Ok(rx)
}

/// The rows of a retrieve scope.
async fn scope_rows(store: &Arc<ArchiveStore>, id: &InstanceId, phases: &BackendPhases) -> Result<Vec<StoredInstance>> {
    let store = Arc::clone(store);
    let id = id.clone();
    let timing = phases.clone();
    phases
        .spawn_blocking(move || {
            timing.db(|| match &id {
                InstanceId::Study { study_uid } => store.get_instances_for_study(study_uid),
                InstanceId::Series { series_uid, .. } => store.get_instances_for_series(series_uid),
                InstanceId::Instance { sop_uid, .. } => store.get_instance(sop_uid),
            })
        })
        .await?
}

/// WADO-RS `/metadata`: each instance's DICOM JSON, built from its file with
/// the bulk values left in it. Files are read as many at a time as a
/// retrieve reads them, and handed on in index order.
pub(super) async fn metadata(
    store: &Arc<ArchiveStore>,
    id: &InstanceId,
    uris: &BulkUris,
) -> Result<mpsc::Receiver<Result<serde_json::Value>>> {
    let phases = BackendPhases::archive();
    let stored = scope_rows(store, id, &phases).await?;
    let (tx, rx) = mpsc::channel(READ_AHEAD_INSTANCES);
    let uris = uris.clone();
    let timing = phases.clone();
    let reads = futures_util::stream::iter(stored)
        .map(move |si| {
            let timing = phases.clone();
            let uris = uris.clone();
            phases.spawn_detached(move || {
                let meta = timing.file(|| part10_read::read_metadata(&si.file_path, &si.transfer_syntax))?;
                Ok(instance_json(&meta, &uris, &si.sop_instance_uid))
            })
        })
        .buffered(READS_IN_FLIGHT);
    tokio::spawn(async move {
        let mut reads = std::pin::pin!(reads);
        while let Some(read) = reads.next().await {
            let result = read.unwrap_or_else(|e| Err(anyhow!("Archive read task failed: {e}")));
            timing.handoff();
            if tx.send(result).await.is_err() {
                break;
            }
        }
        timing.handoff();
    });
    Ok(rx)
}

/// An instance's JSON, its `BulkDataURI`s under its own UIDs.
pub(crate) fn instance_json(meta: &InstanceMeta, uris: &BulkUris, sop_uid: &str) -> serde_json::Value {
    let study = meta.uid(dicom_core::Tag(0x0020, 0x000D)).unwrap_or_default();
    let series = meta.uid(dicom_core::Tag(0x0020, 0x000E)).unwrap_or_default();
    meta.to_json(&uris.instance(&study, &series, sop_uid))
}

/// Read one instance's metadata, failing with 404 unless it exists under
/// the study and series of the request.
async fn instance_meta(store: &Arc<ArchiveStore>, id: &InstanceUids) -> Result<(InstanceMeta, BackendPhases)> {
    let phases = BackendPhases::archive();
    let rows = scope_rows(store, &id.id(), &phases).await?;
    let si = rows
        .into_iter()
        .next()
        .ok_or_else(|| GatewayError::NotFound(format!("no instance {}", id.sop_uid)))?;
    let timing = phases.clone();
    let meta = phases
        .spawn_blocking(move || timing.file(|| part10_read::read_metadata(&si.file_path, &si.transfer_syntax)))
        .await??;
    let study = meta.uid(dicom_core::Tag(0x0020, 0x000D)).unwrap_or_default();
    let series = meta.uid(dicom_core::Tag(0x0020, 0x000E)).unwrap_or_default();
    if study != id.study_uid || series != id.series_uid {
        return Err(GatewayError::NotFound(format!(
            "instance {} is not in study {} / series {}",
            id.sop_uid, id.study_uid, id.series_uid
        ))
        .into());
    }
    Ok((meta, phases))
}

/// Time the reads of what is sent as this operation's file work.
fn timed(mut value: BulkValue, phases: &BackendPhases) -> BulkValue {
    for part in &mut value.parts {
        for payload in part.iter_mut() {
            *payload = std::mem::take(payload).timed_by(phases.clone());
        }
    }
    value
}

pub(super) async fn bulkdata(store: &Arc<ArchiveStore>, id: &InstanceUids, path: &TagPath) -> Result<BulkValue> {
    let (meta, phases) = instance_meta(store, id).await?;
    Ok(timed(meta.read_bulk(path)?, &phases))
}

pub(super) async fn frames(store: &Arc<ArchiveStore>, id: &InstanceUids, frames: &[u32]) -> Result<BulkValue> {
    let (meta, phases) = instance_meta(store, id).await?;
    Ok(timed(meta.read_frames(frames)?, &phases))
}

/// Instance files one retrieve reads at the same time. Opening a file is slow
/// where an on-access scanner inspects it — ~60 µs on Windows with Defender
/// against ~1 µs on Linux (see `tools/readbench`) — and one file at a time
/// lines those opens up end to end; so does an archive too large for the page
/// cache, with its device reads. Each read in flight holds one instance below
/// `STREAM_FROM_FILE_MIN` in memory, or one open file above it.
const READS_IN_FLIGHT: usize = 4;

/// Instances a retrieve hands on ahead of the consumer, at most
/// `STREAM_FROM_FILE_MIN` each.
const READ_AHEAD_INSTANCES: usize = 16;

/// Open one stored instance. Files are stored as Part-10; the payload is the
/// bare dataset the message paths expect (legacy bare files pass through
/// unchanged).
fn read_instance(si: StoredInstance, timing: &BackendPhases) -> Result<InstanceData> {
    timing
        .file(|| crate::archive::open_instance_payload(&si.file_path))
        .map(|payload| InstanceData {
            sop_class_uid: si.sop_class_uid,
            sop_instance_uid: si.sop_instance_uid,
            transfer_syntax: si.transfer_syntax,
            payload: payload.timed_by(timing.clone()),
        })
}

/// Distinct SOP Class UIDs and the instance count within a retrieve scope,
/// answered from the SQLite index — the archive is the one backend that
/// knows the stored classes exactly.
pub(super) async fn list_sop_classes(
    store: &Arc<ArchiveStore>,
    id: &InstanceId,
) -> Result<ScopeInventory> {
    use crate::archive::ScopeColumn;
    let store = Arc::clone(store);
    let (column, uid) = match id {
        InstanceId::Study { study_uid } => (ScopeColumn::Study, study_uid.clone()),
        InstanceId::Series { series_uid, .. } => (ScopeColumn::Series, series_uid.clone()),
        InstanceId::Instance { sop_uid, .. } => (ScopeColumn::Instance, sop_uid.clone()),
    };
    let phases = BackendPhases::archive();
    let timing = phases.clone();
    let counts = phases
        .spawn_blocking(move || timing.db(|| store.list_sop_classes(column, &uid)))
        .await??;
    Ok(ScopeInventory {
        instances: counts.iter().map(|(_, n)| n).sum(),
        sop_classes: counts.into_iter().map(|(class, _)| class).collect(),
    })
}

/// Delete every instance in scope (non-standard DICOMWeb extension); returns
/// the number of instances removed. All UIDs from the request path must
/// match, so a wrong parent UID deletes nothing.
pub(super) async fn delete(store: &Arc<ArchiveStore>, id: &InstanceId) -> Result<usize> {
    use crate::archive::DeleteScope;
    let store = Arc::clone(store);
    let id = id.clone();
    tokio::task::spawn_blocking(move || {
        let scope = match &id {
            InstanceId::Study { study_uid } => DeleteScope::Study { study_uid },
            InstanceId::Series { study_uid, series_uid } =>
                DeleteScope::Series { study_uid, series_uid },
            InstanceId::Instance { study_uid, series_uid, sop_uid } =>
                DeleteScope::Instance { study_uid, series_uid, sop_uid },
        };
        store.delete_scope(&scope)
    })
    .await?
}

/// Store a whole batch: per-instance metadata extraction and file writes,
/// then **one** SQLite transaction for all index rows (a single WAL commit
/// instead of one per instance). One bad instance fails only its own
/// outcome; its row is simply not part of the transaction.
pub(super) async fn store_batch(
    store: &Arc<ArchiveStore>,
    instances: &[InstanceData],
) -> Vec<Result<Stored>> {
    use crate::archive::{extract_instance_metadata, PendingRow, ARCHIVE_INDEXED_TAGS};
    use crate::dimse::scp::mapping::TAG_TREATMENT_SITE;
    use crate::dimse::scp::pdu::read_sparse_dataset;

    if instances.is_empty() {
        return Vec::new();
    }
    let store = Arc::clone(store);
    let items: Vec<InstanceData> = instances.to_vec(); // Bytes clones — no payload copy
    let n = items.len();

    let phases = BackendPhases::archive();
    let timing = phases.clone();
    let joined = phases.spawn_blocking(move || -> Vec<Result<Stored>> {
        // Phase 1: metadata + file writes, one outcome per instance. `None`
        // is an instance already stored: dropped, and no row to write.
        let prepared: Vec<Result<Option<PendingRow>>> = items
            .iter()
            .map(|instance| {
                let bytes = instance.payload.bytes()?;
                let obj = read_sparse_dataset(
                    &bytes,
                    &instance.transfer_syntax,
                    ARCHIVE_INDEXED_TAGS,
                    TAG_TREATMENT_SITE,
                )
                .map_err(|e| anyhow!("Failed to decode dataset: {e}"))?;
                let meta = extract_instance_metadata(&obj)?;
                let written = timing.file(|| {
                    store.write_instance_file(&bytes, &instance.transfer_syntax, &meta)
                })?;
                Ok(written.map(|file_path| PendingRow {
                    file_path,
                    transfer_syntax: instance.transfer_syntax.clone(),
                    meta,
                }))
            })
            .collect();

        // Phase 2: all new rows in one transaction.
        let rows = prepared.iter().filter_map(|r| r.as_ref().ok().and_then(Option::as_ref));
        let stored = |row: Option<PendingRow>| if row.is_some() { Stored::New } else { Stored::AlreadyStored };
        match timing.db(|| store.insert_rows_batch(rows)) {
            Ok(()) => prepared.into_iter().map(|r| r.map(stored)).collect(),
            Err(e) => prepared
                .into_iter()
                .map(|r| r.and_then(|row| match row {
                    Some(_) => Err(anyhow!("archive index insert failed: {e}")),
                    None => Ok(Stored::AlreadyStored),
                }))
                .collect(),
        }
    })
    .await;

    joined.unwrap_or_else(|e| {
        (0..n)
            .map(|_| Err(anyhow!("archive batch task failed: {e}")))
            .collect()
    })
}

pub(super) async fn store(
    store: &Arc<ArchiveStore>,
    instance: &InstanceData,
) -> Result<Stored> {
    use crate::archive::{extract_instance_metadata, ARCHIVE_INDEXED_TAGS};
    use crate::dimse::scp::mapping::TAG_TREATMENT_SITE;
    use crate::dimse::scp::pdu::read_sparse_dataset;

    let store = Arc::clone(store);
    let payload = instance.payload.clone();
    let ts = instance.transfer_syntax.clone();
    let phases = BackendPhases::archive();
    let timing = phases.clone();
    phases
        .spawn_blocking(move || -> Result<Stored> {
            let bytes = payload.bytes()?;
            // Sparse read: only the indexed attributes are materialized; the
            // scan stops before PixelData, so indexing costs the header region
            // of the dataset, not the instance size.
            let obj = read_sparse_dataset(&bytes, &ts, ARCHIVE_INDEXED_TAGS, TAG_TREATMENT_SITE)
                .map_err(|e| anyhow!("Failed to decode dataset: {e}"))?;
            let meta = extract_instance_metadata(&obj)?;
            // The two halves of `ArchiveStore::store_instance`, timed apart.
            let Some(file_path) = timing.file(|| store.write_instance_file(&bytes, &ts, &meta))? else {
                return Ok(Stored::AlreadyStored);
            };
            timing.db(|| store.insert_row(&file_path, &ts, &meta))?;
            info!(sop_instance = %meta.sop_instance_uid, study = %meta.study_instance_uid,
                  "Instance stored in archive");
            Ok(Stored::New)
        })
        .await?
}
