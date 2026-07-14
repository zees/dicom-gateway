# Plan 10 — Archive Backend Performance

## Motivation

With plan 08 (DIMSE frontend ↔ DICOMweb backend) done and plan 09 (DICOMweb
frontend ↔ DIMSE backend) planned, the archive backend is the remaining
performance surface. It already streams retrieval over a bounded channel
(plan 04) and benefits from the shared handler-side work (plans 08/09), but
its own paths still pay costs the other backends no longer pay:

1. **Every stored instance is fully parsed** — `backend/archive.rs::store`
   decodes the complete dataset (`read_dataset_with_ts`, pixel data
   included) to extract ~38 indexed metadata attributes, all of which live
   at tags ≤ `(3010,0077)` TreatmentSite — *before* PixelData `(7FE0,0010)`.
   For a bulk C-STORE/STOW ingest this parse dominates CPU.
2. **Startup reconcile full-parses every unindexed file** —
   `index_existing_file` → `decode_stored_dataset` decodes whole files.
   Rebuilding the index over a large archive directory decodes every byte
   on disk when only the header region is needed.
3. **Redundant copies around the Part-10 wrap/unwrap** — `wrap_part10`
   concatenates preamble + meta + a full copy of the dataset into a new
   `Vec` before `fs::write`; `read_instance_bytes` reads the file and then
   copies the dataset out (`bytes[offset..].to_vec()`) instead of slicing
   the `Bytes` it already owns.
4. **C-MOVE / SEND-RS out of the archive negotiates blind** — the archive
   returns `None` from `list_sop_classes` (plan 08 change 6), so outbound
   associations propose the 89-class fallback list instead of the exact
   classes, which one indexed SQL query could provide.
5. **Batch stores pay per-instance transactions** — once plan 09 change 6
   introduces `store_batch`, the archive's default (sequential `store`
   calls) means one SQLite transaction — one WAL commit — per instance,
   plus one `spawn_blocking` hop each.

### Prerequisites / interaction with plan 09

Changes 1–4 below are independent of plan 09 and can land in any order
relative to it (change 3's header-synthesis dedupe wants plan 09 change 1's
shared `dicomweb::part10` module, but can keep `wrap_part10` local until it
exists). Change 5 requires the `store_batch` trait method from plan 09
change 6.

---

## Change 1 — Sparse metadata read: index without parsing pixel data

### Goal
Extracting `InstanceMetadata` costs the header region of the dataset, not
the whole instance.

### Approach
Add a shared sparse reader built on dicom-parser's `LazyDataSetReader`
(values are *not* materialized unless asked — `LazyDataToken::skip()`):

```rust
/// Read only `wanted` top-level elements from a dataset, skipping all other
/// values (including sequence contents) without materializing them, and
/// stopping once the top-level tag order passes `stop_after`.
pub(crate) fn read_sparse_dataset(
    data: &[u8], ts_uid: &str, wanted: &[Tag], stop_after: Tag,
) -> Result<InMemDicomObject>
```

- Token loop: decode values only for top-level headers whose tag is in
  `wanted`; call `token.skip()` for everything else — crucially including
  values *inside* sequences, so an RT Structure Set's contour data is never
  materialized. Stop at top-level tag > `stop_after` or
  `PixelSequenceStart`.
- Location: next to `extract_transfer_uids` in `src/dimse/scp/pdu.rs`
  (`pub(crate)`, same visibility pattern); if the codec helpers keep
  growing, extracting them into their own module is a follow-up, not part
  of this change.
- `backend/archive.rs::store`: replace the full `read_dataset_with_ts` with
  `read_sparse_dataset(&bytes, &ts, ARCHIVE_INDEXED_TAGS, TAG_TREATMENT_SITE)`
  and feed the sparse object to `extract_instance_metadata` **unchanged**
  (its required-UID validation — the corrupted-instance rejection — is
  preserved). `ARCHIVE_INDEXED_TAGS` is a const slice next to
  `metadata.rs`, listing exactly the tags `extract_instance_metadata`
  reads.
- Optional tidy-up: reimplement `extract_transfer_uids` on top of
  `read_sparse_dataset` (two wanted tags, `stop_after = (0020,000E)`).

### Files changed
- `src/dimse/scp/pdu.rs` (new helper + tests)
- `src/archive/metadata.rs` (tag-list const), `src/backend/archive.rs`

### Test impact
- Equality test: sparse-extracted `InstanceMetadata` == full-parse-extracted
  metadata for a synthetic instance carrying every indexed attribute plus
  large PixelData.
- Skip test: a large unwanted element inside a sequence (contour-data
  shaped) does not appear in the sparse object and does not break
  extraction of later wanted tags (e.g. `(3010,0077)`).
- Existing `store_tests.rs` round trips keep passing unchanged.

---

## Change 2 — Reconcile indexes from headers, not whole files

### Goal
Startup reconcile cost proportional to per-file header bytes, not archive
size.

### Approach
`decode_stored_dataset` (src/archive/part10.rs) currently full-decodes:

- **Part-10 files**: the transfer syntax already comes from the File Meta
  group (`parse_part10_header`); switch the dataset decode to
  `read_sparse_dataset` over `bytes[offset..]`.
- **Legacy bare files**: the TS inference (try Explicit then Implicit VR LE,
  validate via `extract_instance_metadata`) works identically on the sparse
  object — a mis-decode still fails the required-UID check.
- Robustness: on sparse-read error, fall back to the current full decode
  with a `warn!` — reconcile's per-file error tolerance stays as is.

Return type becomes the metadata (or sparse object) + TS; `reconcile` and
`index_existing_file` need no structural change.

### Files changed
- `src/archive/part10.rs`, `src/archive/reconcile.rs`

### Test impact
`reconcile_*` tests in `store_tests.rs` keep passing (they exercise both
Part-10 and legacy files). Add: reconcile indexes a file whose PixelData is
truncated (sparse read never reaches it) — pins the "headers only" claim,
mirroring the plan 08 change 3 test trick.

---

## Change 3 — Zero-copy Part-10 wrap and unwrap

### Goal
No full-instance memcopies between `InstanceData.bytes` and disk, in either
direction. **The on-disk format is unchanged**: files remain self-describing
Part-10 (preamble + `DICM` + File Meta + dataset), byte-identical to what
`wrap_part10` produces today — only the intermediate in-memory concatenation
of the whole instance goes away.

### Approach
- **Write** (`store_instance`, src/archive/ingest.rs): replace
  `wrap_part10` + `fs::write` with two writes on one `File`: the
  synthesized header (preamble + `DICM` + meta, a few hundred bytes) and
  the dataset `Bytes` verbatim. The header synthesis is the same code as
  the STOW client's `part10_header` — once plan 09 change 1 creates
  `dicomweb::part10`, generalize its signature to
  `(sop_class, sop_instance, ts) -> Result<Vec<u8>>` and delete the
  archive-local `wrap_part10`.
- **Read** (`read_instance_bytes`, src/archive/part10.rs): return
  `Bytes::from(vec).slice(offset..)` instead of `to_vec()` — the unwrap
  becomes a refcount, `backend/archive.rs` drops its `.into()`. Legacy bare
  files: `Bytes::from(vec)` whole.

### Files changed
- `src/archive/ingest.rs`, `src/archive/part10.rs`,
  `src/backend/archive.rs`; `src/dicomweb/part10.rs` once it exists

### Test impact
`store_tests.rs` already pins byte-identical store→retrieve round trips
(including the Part-10 wrap-on-write / strip-on-read losslessness) — those
are the regression guards; no semantic change expected.

---

## Change 4 — `list_sop_classes` from the index

### Goal
C-MOVE / SEND-RS out of the archive proposes the exact SOP classes in
scope, not the 89-class fallback.

### Approach
One indexed query on `ArchiveStore`:

```sql
SELECT DISTINCT sop_class_uid FROM instances
WHERE study_instance_uid = ?1
  [AND series_instance_uid = ?2] [AND sop_instance_uid = ?3]
```

(`idx_study_uid` / `idx_series_uid` already exist.) Wire the
`Backend::LocalArchive` arm of `list_sop_classes` to it (via
`spawn_blocking`, like the other archive calls), replacing today's
`Ok(None)`.

Bonus available from the same query: also select `DISTINCT transfer_syntax`
so the proposed presentation contexts carry the *stored* syntaxes rather
than the first-instance heuristic from plan 08 change 6 — the archive is
the one backend that knows them exactly. `negotiate_sop_pairs` needs no
change if the backend keeps returning classes only; extend the trait method
to pairs only if the TS bonus is taken (decide at implementation time,
default: classes only, matching the existing trait signature).

### Files changed
- `src/archive/retrieve.rs` (or a small new query fn), `src/backend.rs`

### Test impact
Unit test on `ArchiveStore` (store two classes in one study → both listed,
scoped by series → one). The `push.rs` streaming tests continue to cover
the fallback path via `Backend::Test`.

---

## Change 5 — `store_batch`: one transaction per STOW request

*Depends on plan 09 change 6 (trait method).*

### Goal
An N-instance STOW-RS burst into the archive costs one `spawn_blocking`
task and one SQLite transaction, not N of each.

### Approach
Override `store_batch` for `Backend::LocalArchive`:

- one `spawn_blocking` task for the whole batch;
- extract metadata (sparse, change 1) and write each file as today,
  collecting per-instance outcomes — one bad instance must not abort the
  batch (STOW's per-instance `succeeded`/`failed` semantics);
- perform all `insert_row`s on one pooled connection inside a single
  `BEGIN`/`COMMIT`, skipping rows whose file write failed.

File writes stay per-instance (they dominate I/O and are already
unavoidable); the win is the transaction/WAL-commit collapse and the
removal of N async↔blocking hops.

### Files changed
- `src/backend/archive.rs`, `src/archive/ingest.rs` (row insert on a
  provided connection/transaction)

### Test impact
Batch test: N instances stored, one with a missing required UID → N-1
succeed, 1 fails, all N-1 rows present. Existing single-`store` tests
unchanged.

---

## Change 6 — Smaller items

1. **Parallel reconcile indexing** — the reconcile walk is sequential; a
   small worker pool (e.g. 4 threads over `walk_dcm_files`) would cut
   initial-import wall clock. Only worth it after change 2, and only if a
   real import is still slow — measure first.
2. **`compute_patient_age` / response building** — negligible; no action.

---

## Order of implementation

1. **Change 1** (sparse read) — the big CPU win on ingest; everything else
   is independent of it except change 2.
2. **Change 2** (reconcile) — direct reuse of change 1.
3. **Change 3** (zero-copy wrap/unwrap) — small, self-contained; do the
   `part10` unification whenever plan 09 change 1 has landed.
4. **Change 4** (`list_sop_classes`) — small, closes the plan 08 follow-up.
5. **Change 5** (`store_batch`) — after plan 09 change 6 exists.
6. **Change 6** — optional, measure first.

## Verification

At connectathon scale (plan 04: ~1,500 instances, up to 10 concurrent
associations), against the archive backend:

- CPU time and wall clock for a bulk C-STORE ingest of a full CT series +
  RTSTRUCT + RTDose (expect the parse share to collapse; RTSTRUCT ingest
  must not regress — its contour sequences are the `skip()` stress case),
- startup reconcile time over a freshly-copied large archive directory
  (index rebuild), before/after change 2,
- A-ASSOCIATE-RQ of a C-MOVE out of the archive proposes exactly the stored
  SOP classes (change 4),
- byte-identical store→retrieve round trip stays green (already pinned by
  `store_tests.rs`).

## What is explicitly out of scope

- **Serving on-disk Part-10 files verbatim over WADO-RS** (skipping the
  strip-then-resynthesize round trip): saves only ~200 bytes of work per
  instance once change 3 lands, but would leak a second payload
  representation through `InstanceData` — not worth the API complexity.
- **C-FIND / QIDO SQL tuning** — the `GROUP BY` study/series queries are
  indexed and trivial at connectathon scale.
- **Cross-request resources** (connection-pool sizing, association pooling)
  — plan 04 settled the pool; revisit with profiling data only.
- **FHIR subscription paths** — unaffected by ingest/retrieve mechanics.
