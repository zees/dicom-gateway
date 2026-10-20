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
//! Short-lived cache of what a backend without JSON of its own retrieved for
//! WADO-RS `/metadata`: a DIMSE backend (plan 28, Phase 4), or a DICOMweb
//! backend that only speaks Part-10 (plan 30).
//!
//! Such a server has no headers-only retrieve: `/metadata` is a full C-GET or
//! WADO-RS retrieve, and a viewer asks for the pixel data of every instance
//! right after it. Without a cache that is a second full retrieve of the same
//! data. The instances are kept
//! as Part-10 files, so bulk data and frames are read from them exactly as
//! from the archive.
//!
//! An entry is served only to a request with the same token as the one that
//! filled it (Decision 6): with the relayed token the server decides access
//! per token, and a shared entry would hand data to a caller it never checked.
//! The backend's fallback token is the exception: it stands for the gateway's
//! own identity whatever its current value, so its entries survive a rotation
//! through the admin API (plan 40). Replacing it with a token of *another*
//! identity still serves what the old one filled until the entries expire.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::{Credential, InstanceData, InstanceId, InstanceUids, Payload};
use crate::config::RetrieveCacheConfig;
use crate::dicomweb::json::{BulkUris, TagPath};
use crate::dicomweb::part10::part10_header;
use crate::dicomweb::part10_read::{self, BulkValue, InstanceMeta};
use crate::error::GatewayError;

/// How often expired entries are removed.
const SWEEP_EVERY: Duration = Duration::from_secs(30);

/// `retrieve_cache_*` of `[dimse_client]` or `[dicomweb]`.
#[derive(Debug, Clone, Copy)]
pub struct CacheLimits {
    pub max_bytes: u64,
    /// Expiry after the last access.
    pub idle: Duration,
    /// Expiry after the retrieve, whatever the accesses: bounds how stale the
    /// data can be relative to the server.
    pub max_age: Duration,
}

impl CacheLimits {
    pub fn of(config: &RetrieveCacheConfig) -> Self {
        Self {
            max_bytes: config.retrieve_cache_max_bytes,
            idle: Duration::from_secs(config.retrieve_cache_idle_secs),
            max_age: Duration::from_secs(config.retrieve_cache_max_age_secs),
        }
    }
}

/// The cache at a glance, for the Performance tab.
pub type CacheStats = dicom_gateway::snapshot::RetrieveCacheDto;

/// Whose request filled an entry: SHA-256 of a client's bearer token,
/// [`FALLBACK`] for the backend's fallback token, empty without one.
type Fingerprint = String;

/// The fingerprint of every fallback token: not hex, so no client token's.
const FALLBACK: &str = "fallback";

fn fingerprint(cred: &Credential<'_>) -> Fingerprint {
    match cred {
        Credential::Client(token) => hex::encode(Sha256::digest(token.as_bytes())),
        Credential::Fallback(_) => FALLBACK.to_string(),
        Credential::None => String::new(),
    }
}

/// A cached instance file; deleted when the last holder drops it, so an
/// entry evicted while a response still reads it stays readable until then.
pub struct CachedFile {
    path: PathBuf,
    graveyard: Arc<Mutex<Vec<PathBuf>>>,
}

impl Drop for CachedFile {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            // Retried by the sweep.
            debug!(path = %self.path.display(), error = %e, "Retrieve cache file not deleted yet");
            self.graveyard.lock().unwrap_or_else(PoisonError::into_inner).push(self.path.clone());
        }
    }
}

/// One cached instance.
#[derive(Clone)]
pub struct Cached {
    pub meta: Arc<InstanceMeta>,
    pub sop_class_uid: String,
    pub sop_uid: String,
    pub study_uid: String,
    pub series_uid: String,
    pub transfer_syntax: String,
    /// Where the dataset starts in the file, after the Part-10 header.
    dataset_offset: u64,
    size: u64,
    /// Declared last: dropped after `meta`'s open file.
    file: Arc<CachedFile>,
}

impl Cached {
    fn keep(&self, mut value: BulkValue) -> BulkValue {
        value.guard = Some(Arc::clone(&self.file) as Arc<dyn std::any::Any + Send + Sync>);
        value
    }

    pub fn read_bulk(&self, path: &TagPath) -> Result<BulkValue> {
        self.meta.read_bulk(path).map(|v| self.keep(v))
    }

    pub fn read_frames(&self, frames: &[u32]) -> Result<BulkValue> {
        self.meta.read_frames(frames).map(|v| self.keep(v))
    }

    pub fn json(&self, uris: &BulkUris) -> serde_json::Value {
        self.meta.to_json(&uris.instance(&self.study_uid, &self.series_uid, &self.sop_uid))
    }

    fn instance_data(&self) -> InstanceData {
        InstanceData {
            sop_class_uid: self.sop_class_uid.clone(),
            sop_instance_uid: self.sop_uid.clone(),
            transfer_syntax: self.transfer_syntax.clone(),
            payload: Payload::File(self.meta.file().tail(self.dataset_offset)),
        }
    }
}

struct Entry {
    cached: Cached,
    created: Instant,
    last_access: Instant,
}

/// A retrieve scope whose every instance was cached.
struct Scope {
    sops: Vec<String>,
    finished: Instant,
}

#[derive(Default)]
struct Index {
    entries: HashMap<(Fingerprint, String), Entry>,
    scopes: HashMap<(Fingerprint, InstanceId), Scope>,
    bytes: u64,
}

type FlightKey = (Fingerprint, InstanceId);

pub struct RetrieveCache {
    dir: PathBuf,
    limits: CacheLimits,
    index: Mutex<Index>,
    /// Retrieves in progress; a second miss for the same scope waits for the
    /// first instead of starting another C-GET.
    flights: Mutex<HashMap<FlightKey, Arc<tokio::sync::Mutex<()>>>>,
    next_file: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    graveyard: Arc<Mutex<Vec<PathBuf>>>,
}

impl RetrieveCache {
    /// Where the cache lives in an instance directory.
    pub fn dir_in(instance_dir: &Path) -> PathBuf {
        instance_dir.join("retrieve-cache")
    }

    /// Open the cache in `dir`, wiping what an earlier run left there, and
    /// start its sweep when a runtime is running.
    pub fn open(dir: PathBuf, limits: CacheLimits) -> Result<Arc<Self>> {
        wipe(&dir);
        std::fs::create_dir_all(&dir).with_context(|| format!("Cannot create {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("Cannot restrict {}", dir.display()))?;
        }
        let cache = Arc::new(Self {
            dir,
            limits,
            index: Mutex::new(Index::default()),
            flights: Mutex::new(HashMap::new()),
            next_file: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            graveyard: Arc::new(Mutex::new(Vec::new())),
        });
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(sweep_task(Arc::downgrade(&cache)));
        }
        info!(dir = %cache.dir.display(), max_bytes = limits.max_bytes, "WADO-RS retrieve cache ready");
        Ok(cache)
    }

    fn index(&self) -> std::sync::MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn stats(&self) -> CacheStats {
        let index = self.index();
        CacheStats {
            instances: index.entries.len(),
            bytes: index.bytes,
            max_bytes: self.limits.max_bytes,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }

    fn expired(&self, entry: &Entry, now: Instant) -> bool {
        now.duration_since(entry.last_access) >= self.limits.idle
            || now.duration_since(entry.created) >= self.limits.max_age
    }

    /// Every instance of a scope retrieved completely under this token, in
    /// retrieve order, or `None`.
    fn complete(&self, fp: &Fingerprint, id: &InstanceId) -> Option<Vec<Cached>> {
        let now = Instant::now();
        let mut index = self.index();
        let key = (fp.clone(), id.clone());
        let scope = index.scopes.get(&key)?;
        if now.duration_since(scope.finished) >= self.limits.max_age {
            index.scopes.remove(&key);
            return None;
        }
        let sops = scope.sops.clone();
        let mut out = Vec::with_capacity(sops.len());
        for sop in &sops {
            match index.entries.get(&(fp.clone(), sop.clone())) {
                Some(entry) if !self.expired(entry, now) => out.push(entry.cached.clone()),
                // Evicted or expired: the scope is no longer complete.
                _ => {
                    index.scopes.remove(&key);
                    return None;
                }
            }
        }
        for sop in &sops {
            if let Some(entry) = index.entries.get_mut(&(fp.clone(), sop.clone())) {
                entry.last_access = now;
            }
        }
        Some(out)
    }

    fn get(&self, fp: &Fingerprint, sop: &str) -> Option<Cached> {
        let now = Instant::now();
        let mut index = self.index();
        let expired = {
            let entry = index.entries.get(&(fp.clone(), sop.to_string()))?;
            self.expired(entry, now)
        };
        if expired {
            remove_entry(&mut index, &(fp.clone(), sop.to_string()));
            return None;
        }
        let entry = index.entries.get_mut(&(fp.clone(), sop.to_string()))?;
        entry.last_access = now;
        Some(entry.cached.clone())
    }

    fn flight(&self, key: &FlightKey) -> Arc<tokio::sync::Mutex<()>> {
        let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(flights.entry(key.clone()).or_default())
    }

    fn end_flight(&self, key: &FlightKey) {
        let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        // The caller has let go of its handle: only the map's is left unless
        // someone else is waiting.
        if flights.get(key).is_some_and(|f| Arc::strong_count(f) == 1) {
            flights.remove(key);
        }
    }

    /// Flights under way for a scope that contains `id`.
    fn covering_flights(&self, fp: &Fingerprint, id: &InstanceUids) -> Vec<Arc<tokio::sync::Mutex<()>>> {
        let flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        flights
            .iter()
            .filter(|((f, scope), _)| f == fp && covers(scope, id))
            .map(|(_, lock)| Arc::clone(lock))
            .collect()
    }

    fn mark_complete(&self, fp: &Fingerprint, id: &InstanceId, sops: Vec<String>) {
        self.index().scopes.insert((fp.clone(), id.clone()), Scope { sops, finished: Instant::now() });
    }

    /// Write an instance to a file and index it, evicting the least recently
    /// used entries when the byte cap would be exceeded.
    async fn insert(self: &Arc<Self>, fp: &Fingerprint, instance: InstanceData) -> Result<Cached> {
        let n = self.next_file.fetch_add(1, Ordering::Relaxed);
        let path = self.dir.join(format!("{n}.dcm"));
        let graveyard = Arc::clone(&self.graveyard);
        let cached = tokio::task::spawn_blocking(move || -> Result<Cached> {
            let header = part10_header(&instance.sop_class_uid, &instance.sop_instance_uid, &instance.transfer_syntax)?;
            let dataset = instance.payload.bytes()?;
            let mut bytes = Vec::with_capacity(header.len() + dataset.len());
            bytes.extend_from_slice(&header);
            bytes.extend_from_slice(&dataset);
            std::fs::write(&path, &bytes).with_context(|| format!("Cannot write {}", path.display()))?;
            // From here on the file is deleted with its guard, also on error.
            let file = Arc::new(CachedFile { path: path.clone(), graveyard });
            let meta = part10_read::read_metadata(&path, &instance.transfer_syntax)?;
            let uid = |tag| meta.uid(tag).unwrap_or_default();
            Ok(Cached {
                study_uid: uid(dicom_core::Tag(0x0020, 0x000D)),
                series_uid: uid(dicom_core::Tag(0x0020, 0x000E)),
                sop_class_uid: instance.sop_class_uid,
                sop_uid: instance.sop_instance_uid,
                transfer_syntax: instance.transfer_syntax,
                dataset_offset: header.len() as u64,
                size: bytes.len() as u64,
                meta: Arc::new(meta),
                file,
            })
        })
        .await
        .map_err(|e| anyhow!("retrieve cache write task failed: {e}"))??;

        let key = (fp.clone(), cached.sop_uid.clone());
        let now = Instant::now();
        let mut index = self.index();
        remove_entry(&mut index, &key);
        while index.bytes + cached.size > self.limits.max_bytes {
            let Some(oldest) = index.entries.iter().min_by_key(|(_, e)| e.last_access).map(|(k, _)| k.clone()) else {
                break;
            };
            debug!(sop = %oldest.1, "Retrieve cache full; evicting");
            remove_entry(&mut index, &oldest);
        }
        index.bytes += cached.size;
        index.entries.insert(key, Entry { cached: cached.clone(), created: now, last_access: now });
        Ok(cached)
    }

    /// WADO-RS `/metadata` through the cache: from the cache when the scope
    /// was retrieved completely under this token, otherwise by `retrieve`,
    /// each instance's JSON sent as soon as it is cached.
    pub async fn metadata<F, Fut>(
        self: &Arc<Self>,
        id: &InstanceId,
        cred: &Credential<'_>,
        uris: &BulkUris,
        retrieve: F,
    ) -> Result<mpsc::Receiver<Result<serde_json::Value>>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<mpsc::Receiver<Result<InstanceData>>>>,
    {
        let fp = fingerprint(cred);
        if let Some(hit) = self.complete(&fp, id) {
            return Ok(self.serve_json(hit, uris));
        }
        let key = (fp.clone(), id.clone());
        let flight = self.flight(&key);
        let held = Arc::clone(&flight).lock_owned().await;
        drop(flight);
        // Filled by the retrieve this one waited for?
        if let Some(hit) = self.complete(&fp, id) {
            drop(held);
            self.end_flight(&key);
            return Ok(self.serve_json(hit, uris));
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        let mut instances = match retrieve().await {
            Ok(rx) => rx,
            Err(e) => {
                drop(held);
                self.end_flight(&key);
                return Err(e);
            }
        };
        let (tx, rx) = mpsc::channel(16);
        let cache = Arc::clone(self);
        let uris = uris.clone();
        let scope = id.clone();
        tokio::spawn(crate::perf::carry(async move {
            let mut sops = Vec::new();
            let mut complete = true;
            let mut client = Some(tx);
            while let Some(item) = instances.recv().await {
                let result = match item {
                    Ok(instance) => cache.insert(&fp, instance).await,
                    Err(e) => Err(e),
                };
                let failed = result.is_err();
                let json = result.map(|cached| {
                    sops.push(cached.sop_uid.clone());
                    cached.json(&uris)
                });
                // A client that went away does not stop the fill: the
                // viewer's next request is likely for this very data.
                if let Some(tx) = &client
                    && tx.send(json).await.is_err()
                {
                    client = None;
                }
                if failed {
                    complete = false;
                    break;
                }
            }
            // Nothing found is not cached: the instances may yet arrive.
            if complete && !sops.is_empty() {
                cache.mark_complete(&fp, &scope, sops);
            }
            drop(held);
            cache.end_flight(&(fp, scope));
        }));
        Ok(rx)
    }

    fn serve_json(&self, hit: Vec<Cached>, uris: &BulkUris) -> mpsc::Receiver<Result<serde_json::Value>> {
        self.hits.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(hit.len().max(1));
        for cached in hit {
            let _ = tx.try_send(Ok(cached.json(uris)));
        }
        rx
    }

    /// One instance, for bulk data or frames: from the cache, after any
    /// retrieve under way that will bring it, or by an instance-level
    /// `retrieve`.
    pub async fn instance<F, Fut>(self: &Arc<Self>, id: &InstanceUids, cred: &Credential<'_>, retrieve: F) -> Result<Cached>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<mpsc::Receiver<Result<InstanceData>>>>,
    {
        let fp = fingerprint(cred);
        let hit = |cache: &Self| {
            cache.get(&fp, &id.sop_uid).filter(|c| c.study_uid == id.study_uid && c.series_uid == id.series_uid)
        };
        if let Some(cached) = hit(self) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(cached);
        }
        // A `/metadata` still retrieving the series brings this instance too.
        for flight in self.covering_flights(&fp, id) {
            drop(flight.lock().await);
            if let Some(cached) = hit(self) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(cached);
            }
        }
        let key = (fp.clone(), id.id());
        let flight = self.flight(&key);
        let held = Arc::clone(&flight).lock_owned().await;
        drop(flight);
        let result = async {
            if let Some(cached) = hit(self) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(cached);
            }
            self.misses.fetch_add(1, Ordering::Relaxed);
            let mut instances = retrieve().await?;
            let mut found = None;
            let mut sops = Vec::new();
            while let Some(item) = instances.recv().await {
                let cached = self.insert(&fp, item?).await?;
                sops.push(cached.sop_uid.clone());
                if cached.sop_uid == id.sop_uid {
                    found = Some(cached);
                }
            }
            if !sops.is_empty() {
                self.mark_complete(&fp, &key.1, sops);
            }
            found.ok_or_else(|| GatewayError::NotFound(format!("the backend has no instance {}", id.sop_uid)).into())
        }
        .await;
        drop(held);
        self.end_flight(&key);
        result
    }

    /// A WADO-RS retrieve of a scope `/metadata` retrieved completely under
    /// this token, served from the cached files.
    pub fn complete_scope_instances(&self, id: &InstanceId, cred: &Credential<'_>) -> Option<mpsc::Receiver<Result<InstanceData>>> {
        let hit = self.complete(&fingerprint(cred), id)?;
        self.hits.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(hit.len().max(1));
        for cached in hit {
            let _ = tx.try_send(Ok(cached.instance_data()));
        }
        Some(rx)
    }

    /// Remove expired entries and scopes, and retry deletes that failed.
    fn sweep(&self) {
        let now = Instant::now();
        {
            let mut index = self.index();
            let expired: Vec<_> = index
                .entries
                .iter()
                .filter(|(_, e)| self.expired(e, now))
                .map(|(k, _)| k.clone())
                .collect();
            for key in &expired {
                remove_entry(&mut index, key);
            }
            let max_age = self.limits.max_age;
            index.scopes.retain(|_, s| now.duration_since(s.finished) < max_age);
            if !expired.is_empty() {
                debug!(expired = expired.len(), "Retrieve cache sweep");
            }
        }
        let retry: Vec<PathBuf> = std::mem::take(&mut *self.graveyard.lock().unwrap_or_else(PoisonError::into_inner));
        for path in retry {
            if let Err(e) = std::fs::remove_file(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                self.graveyard.lock().unwrap_or_else(PoisonError::into_inner).push(path);
            }
        }
    }
}

impl Drop for RetrieveCache {
    /// Nothing survives a shutdown; the next start wipes whatever did.
    fn drop(&mut self) {
        wipe(&self.dir);
    }
}

fn remove_entry(index: &mut Index, key: &(Fingerprint, String)) {
    if let Some(entry) = index.entries.remove(key) {
        index.bytes = index.bytes.saturating_sub(entry.cached.size);
    }
}

fn covers(scope: &InstanceId, id: &InstanceUids) -> bool {
    match scope {
        InstanceId::Study { study_uid } => *study_uid == id.study_uid,
        InstanceId::Series { study_uid, series_uid } => *study_uid == id.study_uid && *series_uid == id.series_uid,
        InstanceId::Instance { sop_uid, .. } => *sop_uid == id.sop_uid,
    }
}

fn wipe(dir: &Path) {
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(dir = %dir.display(), error = %e, "Could not wipe the retrieve cache");
    }
}

async fn sweep_task(cache: Weak<RetrieveCache>) {
    let mut interval = tokio::time::interval(SWEEP_EVERY);
    interval.tick().await;
    loop {
        interval.tick().await;
        match cache.upgrade() {
            Some(cache) => cache.sweep(),
            None => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dicomweb::part10_read::tests::image;
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use std::sync::atomic::AtomicUsize;

    const EXPLICIT: &str = "1.2.840.10008.1.2.1";

    fn instance(series: &str, sop: &str, pixels: usize) -> InstanceData {
        let mut obj = image(sop, 1);
        obj.put(DataElement::new(Tag(0x0020, 0x000E), VR::UI, PrimitiveValue::from(series)));
        obj.put(DataElement::new(Tag(0x7FE0, 0x0010), VR::OW, PrimitiveValue::from(vec![1u8; pixels])));
        let ts = dicom_transfer_syntax_registry::TransferSyntaxRegistry.get(EXPLICIT).unwrap();
        let mut bytes = Vec::new();
        obj.write_dataset_with_ts(&mut bytes, ts).unwrap();
        InstanceData {
            sop_class_uid: crate::dicomweb::part10_read::tests::CT.into(),
            sop_instance_uid: sop.into(),
            transfer_syntax: EXPLICIT.into(),
            payload: bytes.into(),
        }
    }
    use dicom_transfer_syntax_registry::TransferSyntaxIndex;

    fn limits() -> CacheLimits {
        CacheLimits { max_bytes: 1 << 30, idle: Duration::from_secs(600), max_age: Duration::from_secs(3600) }
    }

    fn series() -> InstanceId {
        InstanceId::Series { study_uid: "1.2.3".into(), series_uid: "S".into() }
    }

    fn uids(sop: &str) -> InstanceUids {
        InstanceUids { study_uid: "1.2.3".into(), series_uid: "S".into(), sop_uid: sop.into() }
    }

    /// A retrieve of `sops` that counts how often it runs.
    fn counting(count: &Arc<AtomicUsize>, sops: &[&str]) -> impl Future<Output = Result<mpsc::Receiver<Result<InstanceData>>>> + use<> {
        retrieve_of(count, sops.iter().map(|s| instance("S", s, 8)).collect())
    }

    fn retrieve_of(count: &Arc<AtomicUsize>, items: Vec<InstanceData>) -> impl Future<Output = Result<mpsc::Receiver<Result<InstanceData>>>> + use<> {
        count.fetch_add(1, Ordering::SeqCst);
        async move {
            let (tx, rx) = mpsc::channel(items.len().max(1));
            for item in items {
                tx.send(Ok(item)).await.unwrap();
            }
            Ok(rx)
        }
    }

    async fn drain(mut rx: mpsc::Receiver<Result<serde_json::Value>>) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        while let Some(item) = rx.recv().await {
            out.push(item.unwrap());
        }
        out
    }

    fn uris() -> BulkUris {
        BulkUris::new("http://gw/dicomweb")
    }

    #[tokio::test]
    async fn metadata_then_many_frame_requests_is_one_retrieve() {
        let dir = tempfile::tempdir().unwrap();
        let cache = RetrieveCache::open(dir.path().join("rc"), limits()).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let sops: Vec<String> = (0..5).map(|i| format!("1.{i}")).collect();
        let refs: Vec<&str> = sops.iter().map(String::as_str).collect();

        let json = drain(cache.metadata(&series(), &Credential::Client("t1"), &uris(), || counting(&count, &refs)).await.unwrap()).await;
        assert_eq!(json.len(), 5);
        assert!(json[0]["7FE00010"]["BulkDataURI"].as_str().unwrap().contains("/series/S/instances/1.0/bulkdata/"));

        for i in 0..50 {
            let sop = &sops[i % 5];
            let cached = cache.instance(&uids(sop), &Credential::Client("t1"), || counting(&count, &[])).await.unwrap();
            let frames = cached.read_frames(&[1]).unwrap();
            assert_eq!(frames.len(), 8);
        }
        // And the metadata again, from the complete scope.
        assert_eq!(drain(cache.metadata(&series(), &Credential::Client("t1"), &uris(), || counting(&count, &refs)).await.unwrap()).await.len(), 5);
        assert_eq!(count.load(Ordering::SeqCst), 1, "one retrieve for everything");
        assert!(cache.complete_scope_instances(&series(), &Credential::Client("t1")).is_some());
    }

    #[tokio::test]
    async fn another_token_retrieves_again() {
        let dir = tempfile::tempdir().unwrap();
        let cache = RetrieveCache::open(dir.path().join("rc"), limits()).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        drain(cache.metadata(&series(), &Credential::Client("t1"), &uris(), || counting(&count, &["1.1"])).await.unwrap()).await;
        drain(cache.metadata(&series(), &Credential::Client("t2"), &uris(), || counting(&count, &["1.1"])).await.unwrap()).await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(cache.complete_scope_instances(&series(), &Credential::None).is_none());
        cache.instance(&uids("1.1"), &Credential::None, || counting(&count, &["1.1"])).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 3, "no token is a token of its own");
    }

    #[tokio::test]
    async fn a_rotated_fallback_token_keeps_its_entries() {
        let dir = tempfile::tempdir().unwrap();
        let cache = RetrieveCache::open(dir.path().join("rc"), limits()).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let (old, new) = (Credential::Fallback("token-a".into()), Credential::Fallback("token-b".into()));
        drain(cache.metadata(&series(), &old, &uris(), || counting(&count, &["1.1"])).await.unwrap()).await;
        assert!(cache.complete_scope_instances(&series(), &new).is_some(), "hit after a rotation");
        cache.instance(&uids("1.1"), &new, || counting(&count, &[])).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);

        assert!(cache.complete_scope_instances(&series(), &Credential::Client("token-b")).is_none(),
                "a client presenting the fallback's value is still a client");
        assert!(cache.complete_scope_instances(&series(), &Credential::Client("t1")).is_none());
    }

    #[tokio::test]
    async fn entries_expire_when_idle_and_when_old() {
        let dir = tempfile::tempdir().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        for limits in [
            CacheLimits { idle: Duration::from_millis(50), ..limits() },
            CacheLimits { max_age: Duration::from_millis(50), ..limits() },
        ] {
            let cache = RetrieveCache::open(dir.path().join("rc"), limits).unwrap();
            cache.instance(&uids("1.1"), &Credential::None, || counting(&count, &["1.1"])).await.unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            cache.sweep();
            assert_eq!(cache.stats().instances, 0);
            assert_eq!(std::fs::read_dir(dir.path().join("rc")).unwrap().count(), 0, "expired files are deleted");
        }
    }

    #[tokio::test]
    async fn the_least_recently_used_entry_is_evicted_at_the_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        // Instances of a little over 10 KB: room for two, not three.
        let big = |sop: &str| vec![instance("S", sop, 10_000)];
        let cache = RetrieveCache::open(dir.path().join("rc"), CacheLimits { max_bytes: 25_000, ..limits() }).unwrap();
        for sop in ["1.1", "1.2"] {
            cache.instance(&uids(sop), &Credential::None, || retrieve_of(&count, big(sop))).await.unwrap();
        }
        // 1.1 is used again, so 1.2 is the least recently used.
        cache.instance(&uids("1.1"), &Credential::None, || counting(&count, &[])).await.unwrap();
        cache.instance(&uids("1.3"), &Credential::None, || retrieve_of(&count, big("1.3"))).await.unwrap();
        assert!(cache.get(&fingerprint(&Credential::None), "1.2").is_none());
        assert!(cache.get(&fingerprint(&Credential::None), "1.1").is_some());
        assert!(cache.stats().bytes <= 25_000);
        assert_eq!(cache.stats().instances, 2);
    }

    #[tokio::test]
    async fn an_evicted_file_stays_readable_while_held() {
        let dir = tempfile::tempdir().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let cache = RetrieveCache::open(dir.path().join("rc"), limits()).unwrap();
        let cached = cache.instance(&uids("1.1"), &Credential::None, || counting(&count, &["1.1"])).await.unwrap();
        let frames = cached.read_frames(&[1]).unwrap();
        let path = cached.file.path.clone();
        drop(cached);
        remove_entry(&mut cache.index(), &(fingerprint(&Credential::None), "1.1".into()));
        assert!(path.exists(), "a response still reads it");
        assert_eq!(frames.parts[0][0].bytes().unwrap().len(), 8);
        drop(frames);
        assert!(!path.exists(), "deleted with its last holder");
    }

    #[tokio::test]
    async fn concurrent_misses_share_one_retrieve() {
        let dir = tempfile::tempdir().unwrap();
        let cache = RetrieveCache::open(dir.path().join("rc"), limits()).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let (cache, count) = (Arc::clone(&cache), Arc::clone(&count));
                tokio::spawn(async move {
                    cache
                        .instance(&uids("1.1"), &Credential::None, || async {
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            counting(&count, &["1.1"]).await
                        })
                        .await
                        .unwrap()
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_frame_request_during_metadata_waits_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let cache = RetrieveCache::open(dir.path().join("rc"), limits()).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel(4);
        count.fetch_add(1, Ordering::SeqCst);
        let json = cache.metadata(&series(), &Credential::None, &uris(), || async { Ok(rx) }).await.unwrap();
        let waiting = {
            let (cache, count) = (Arc::clone(&cache), Arc::clone(&count));
            tokio::spawn(async move { cache.instance(&uids("1.2"), &Credential::None, || counting(&count, &["1.2"])).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        tx.send(Ok(instance("S", "1.1", 8))).await.unwrap();
        tx.send(Ok(instance("S", "1.2", 8))).await.unwrap();
        drop(tx);
        assert_eq!(drain(json).await.len(), 2);
        assert_eq!(waiting.await.unwrap().unwrap().sop_uid, "1.2");
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn opening_wipes_what_an_earlier_run_left() {
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join("rc");
        std::fs::create_dir_all(&rc).unwrap();
        std::fs::write(rc.join("7.dcm"), b"left over").unwrap();
        let cache = RetrieveCache::open(rc.clone(), limits()).unwrap();
        assert_eq!(std::fs::read_dir(&rc).unwrap().count(), 0);
        drop(cache);
        assert!(!rc.exists(), "a shutdown wipes it too");
    }

}
