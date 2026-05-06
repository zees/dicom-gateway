# Plan 04 — Archive Backend Robustness for Connectathon Use

## Motivation

The archive backend is used once a year at an RT connectathon: ~10 vendors, each
exchanging ~20 datasets (CT series + RTStruct + RTPlan + RTDose + Registration),
totalling ~1,500 DICOM instances. Peak load means up to 10 concurrent DICOM
associations, all storing or retrieving simultaneously.

Two structural issues make the current implementation unreliable at this scale:

1. **Single `Mutex<Connection>`** — all DB operations serialize through one lock.
   Concurrent C-STOREs from multiple vendors will queue and can trigger association
   timeouts on the sender side.

2. **Retrieve-all-into-memory** — `backend.retrieve()` reads every matching file
   into a `Vec<InstanceData>` before returning. A study-level C-GET of a CT series
   can allocate 200+ MB; with several concurrent retrievals this becomes a memory
   problem.

## Change 1 — SQLite Connection Pool

### Goal
Allow concurrent DB access (reads in parallel, writes serialized by SQLite WAL).

### Approach
Replace `Mutex<Connection>` in `ArchiveStore` with a small `deadpool-sqlite` pool
(pool size 6, matching a plausible `max_associations` default).

`deadpool-sqlite` is the preferred crate because:
- async-native `pool.get().await` — fits the `spawn_blocking` call sites without
  introducing a second blocking layer
- built on `rusqlite`, so no ORM migration needed
- pool size and connection init hook (for PRAGMA setup) are straightforward to configure

### Files changed
- `Cargo.toml` — add `deadpool-sqlite`
- `src/archive/store.rs`
  - `ArchiveStore.db: Mutex<Connection>` → `db: deadpool_sqlite::Pool`
  - `ArchiveStore::open` — build pool, run PRAGMA and schema migration on the
    first connection obtained from the pool
  - Every method: replace `self.db.lock()?` with
    `self.db.get().await?` (inside a new `async fn`) or keep methods sync and
    obtain the connection from the caller
  - Because all public methods are currently sync and called from
    `spawn_blocking`, the simplest path is to change them to accept an already-
    obtained `&mut PooledConnection` parameter rather than locking internally.
    The pool `.get()` call happens once per `spawn_blocking` closure.
- `src/backend.rs` — the three `spawn_blocking` closures that call archive
  methods acquire a connection from the pool before entering the closure and
  pass it through.

### Schema / migration
No changes — the pool uses the same SQLite file; WAL mode is already set.

### Test impact
`ArchiveStore::open` in tests uses `TempDir`; the pool init is transparent.
Existing unit tests in `store.rs` and `backend.rs` continue to work without
modification once the pool replaces the mutex.

---

## Change 2 — Streaming Retrieval for C-GET and C-MOVE

### Goal
Bound peak RSS to O(one instance) rather than O(all instances in a study),
regardless of CT series size or number of concurrent retrievals.

### Approach
Change `BackendTrait::retrieve` to return an async stream of `InstanceData`
instead of `Vec<InstanceData>`. Use `tokio::sync::mpsc` with a bounded buffer
(e.g. capacity 4) as the stream primitive — consistent with the WADO-RS path
which already uses `mpsc`.

```
// new signature
async fn retrieve(
    &self,
    id: &InstanceId,
    token: Option<&str>,
) -> Result<mpsc::Receiver<Result<InstanceData>>>;
```

The `LocalArchive` arm:
1. Query the DB for `StoredInstance` records (file paths + metadata).
2. Spawn a `spawn_blocking` task that iterates the paths, reads each file with
   `std::fs::read`, and sends `InstanceData` over the channel.
3. Return the receiver immediately — the SCP handler drains it while sending
   C-STORE sub-ops.

### Files changed
- `src/backend.rs`
  - `BackendTrait::retrieve` — new return type
  - All four `Backend` arms updated:
    - `LocalArchive`: two-phase (DB query then streaming file read as above)
    - `DicomWeb`: already uses a channel internally in the WADO client; surface
      that receiver directly
    - `Dimse`: wrap the existing blocking collect in a spawned task that sends
      results one by one
    - `Test`: send items from `retrieve_result` one by one into a channel
- `src/dimse/scp/handler.rs`
  - `handle_cget` — replace `for instance in &instances` with
    `while let Some(instance) = rx.recv().await`
  - `handle_cmove` — same pattern; build `items` incrementally from the receiver
- `src/dicomweb/server/wado/handlers.rs` — if it calls `retrieve`, update the
  call site

### Backpressure
The bounded channel (capacity 4) means the file-reading task pauses when the
network-send side falls behind. This naturally throttles disk reads to network
throughput without any explicit rate limiting.

---

## Order of implementation

1. **Change 1 first** — connection pool. Self-contained, all existing tests pass,
   directly fixes the most likely failure mode (association timeouts under
   concurrent C-STORE).

2. **Change 2 second** — streaming retrieval. Touches more call sites but the
   change to each call site is mechanical (loop → channel drain).

## What is explicitly out of scope

- Transaction batching across multiple C-STOREs within one association
  (marginal benefit at 1,500 instances, significant architectural complexity)
- Persistent connection across association lifetime (SQLite pool handles this)
- Any changes to the DICOMWeb or DIMSE SCU backend paths beyond what is needed
  to adapt the `retrieve` signature
