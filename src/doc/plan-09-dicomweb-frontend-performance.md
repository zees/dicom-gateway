# Plan 09 — DICOMweb Frontend ↔ DIMSE Backend Performance

## Motivation

Plan 08 optimized the gateway's primary direction (DIMSE frontend → DICOMweb
backend). The opposite direction — DICOMweb HTTP frontend backed by a DIMSE
SCU (or the archive) — was deliberately left untouched and carries the exact
mirrored inefficiencies, plus one correctness hazard found while surveying:

1. **STOW-RS ingest transcodes everything** — `parse_instances`
   (src/dicomweb/server/stow/handlers.rs) fully parses each multipart part
   into an `InMemDicomObject` and unconditionally re-encodes the dataset to
   Explicit VR LE. Besides the CPU cost, this rewrites data that arrived in
   any other transfer syntax; for compressed pixel data the encapsulated →
   native rewrite is not a real transcode and can produce broken output.
2. **WADO-RS responses parse-to-rewrap** — `build_multipart_response`
   (src/dicomweb/server/wado/handlers.rs) decodes every instance
   (`read_dataset_with_ts`) just to prepend a File Meta group via
   `with_meta` + `write_all`. Plan 08's `stow.rs::part10_header` shows the
   parse-free equivalent.
3. **The DIMSE SCU retrieve collects everything** — `backend/dimse.rs`
   `retrieve` runs the whole C-GET/C-MOVE inside `spawn_blocking`,
   accumulates `Vec<CGetResult>`, and wraps it with `vec_to_receiver`.
   Time-to-first-HTTP-byte equals the full DIMSE transfer; peak RSS is the
   whole study.
4. **WADO-RS responses buffer the entire body** — `collect_retrieve` drains
   the receiver into a `Vec`, then the whole multipart body is assembled in
   one allocation before axum sends the first byte.
5. **One DIMSE association per stored instance** — `Backend::Dimse::store`
   (`do_cstore_single`) establishes, uses, and releases a fresh association
   for every instance. A 200-instance STOW-RS request pays 200 × (TCP +
   A-ASSOCIATE negotiation + release).

Changes 1–3 are shared plumbing and codec avoidance; 4–5 restore streaming;
6 fixes the association churn. The same helpers from plan 08
(`extract_transfer_uids`, `FileMetaTableBuilder` synthesis) are reused, not
duplicated.

---

## Change 1 — Shared Part-10 helpers module

### Goal
One implementation of "meta-only parse" and "Part-10 wrap without parsing",
usable from both the DICOMweb *client* (plan 08) and *server* (this plan).

### Approach
Create `src/dicomweb/part10.rs` and move into it:

- `parse_part(data: Vec<u8>) -> Result<InstanceData>` — the meta-only reader
  currently private to the WADO client (`wado.rs::parse_dicom_part`):
  optional 128-byte preamble, `DICM` magic, `FileMetaTable::from_reader`,
  dataset as a zero-copy `Bytes::slice`.
- `part10_header(instance: &InstanceData) -> Result<Vec<u8>>` — the meta
  synthesis currently private to the STOW client (`stow.rs`): preamble +
  `DICM` + `FileMetaTableBuilder` from the instance's SOP identifiers and
  transfer syntax.

Pure refactor: the WADO/STOW clients re-import from the new module; their
behaviour and tests are unchanged (tests for the moved functions move with
them).

### Files changed
- `src/dicomweb/mod.rs` — add `pub(crate) mod part10;`
- `src/dicomweb/part10.rs` — new (moved code + moved unit tests)
- `src/dicomweb/client/wado.rs`, `src/dicomweb/client/stow.rs` — call the
  shared helpers

---

## Change 2 — STOW-RS ingest: meta-only parse, forward the original transfer syntax

### Goal
Stop decoding and re-encoding every incoming instance; forward the dataset
bytes verbatim in their original transfer syntax. This is both the
performance fix and the correctness fix (no more forced rewrite to Explicit
VR LE).

### Approach
In `parse_instances` (src/dicomweb/server/stow/handlers.rs), replace the
`from_reader` + `write_dataset_with_ts(EXPLICIT_VR_LE)` round trip with:

1. `part10::parse_part` on each multipart part → `InstanceData` with the
   *file's* transfer syntax and untouched dataset bytes.
2. Study/Series UIDs for the subscription event and transfer log via
   `dimse::scp::pdu::extract_transfer_uids` (the early-terminating token
   read from plan 08 change 3) instead of the full-object lookup.

`StowInstance` collapses into `InstanceData` + the two UIDs; consider
`(InstanceData, study_uid, series_uid)` tuples or a thin wrapper.

Downstream compatibility: `Backend::Dimse::store` already proposes the
instance's actual transfer syntax for the association, the archive persists
TS-faithfully, and the DICOMweb backend now (plan 08) forwards verbatim —
all three handle non-EVRLE input correctly.

### Files changed
- `src/dicomweb/server/stow/handlers.rs`

### Test impact
Existing STOW server tests keep passing. Add: an Implicit-VR (or other
non-EVRLE) Part-10 part must reach `backend.store` with its original
transfer syntax and byte-identical dataset (regression guard for the forced
EVRLE rewrite).

---

## Change 3 — WADO-RS response: Part-10 wrap without parsing

### Goal
Zero full-dataset codec passes when serving WADO-RS.

### Approach
In `build_multipart_response` (src/dicomweb/server/wado/handlers.rs), replace
the `read_dataset_with_ts` → `with_meta` → `write_all` chain per instance
with `part10::part10_header(&instance)` + the dataset `Bytes` appended
verbatim. The per-part `Content-Length` stays exact:
`header.len() + instance.bytes.len()`.

Same tradeoff as plan 08 change 1, now on the serving side: the gateway no
longer validates the dataset by parsing it. Acceptable for a gateway; the
consumer validates.

### Files changed
- `src/dicomweb/server/wado/handlers.rs`

### Test impact
`dicomweb::server::tests::wado_retrieve_*` keep passing (they parse the
response). Add an assertion that the part's dataset bytes are byte-identical
to `InstanceData.bytes` and the meta TS matches `transfer_syntax`.

---

## Change 4 — Stream the DIMSE SCU retrieve

### Goal
`Backend::Dimse::retrieve` emits each instance as its C-STORE sub-operation
arrives, instead of after the whole C-GET/C-MOVE completes. Mirrors plan 08
change 2.

### Approach
- `src/dimse/scu/cget.rs` / `cmove.rs`: refactor the accumulation loop into a
  visitor variant, e.g.
  `execute_cget_with(assoc, pc_id, msg_id, identifier, on_instance: &mut dyn FnMut(CGetResult) -> bool)`
  (return `false` to abort early when the consumer is gone). Keep
  `execute_cget/execute_cmove -> Vec<CGetResult>` as thin wrappers so
  existing callers and tests stay unchanged.
- `src/backend/dimse.rs::retrieve`: create `mpsc::channel(4)`; the
  `spawn_blocking` task drives the visitor and forwards each result with
  `tx.blocking_send(Ok(r.into()))`, returning the receiver immediately. The
  semaphore permit moves into the task (it already does) so the connection
  cap covers the whole streaming transfer.

### Backpressure
`blocking_send` on the bounded channel pauses the SCU thread — and with it
the C-STORE-RSP acknowledgements — when the HTTP consumer falls behind, so
DIMSE flow control throttles naturally.

### Files changed
- `src/dimse/scu/cget.rs`, `src/dimse/scu/cmove.rs`, `src/backend/dimse.rs`

### Test impact
Existing SCU tests (`cget_receives_cstore_sub_operations` etc.) keep passing
via the wrappers. Add a backend-level test using the gated-feeder pattern
from `push.rs::tests`: the test SCP releases the second sub-op only after
the first instance was received from the channel.

---

## Change 5 — Stream the WADO-RS HTTP response body

### Goal
Time-to-first-byte for a WADO-RS retrieve ≈ one instance transfer; response
memory = O(channel depth), not O(study). Depends on changes 3 and 4.

### Approach
Replace `collect_retrieve` + `Vec` body with a streamed body:

1. **Peek** the first item from the receiver (`rx.recv().await`) before
   committing a status code — `None` → `204 No Content`, first `Err` → error
   response. This mirrors the peek-before-connect pattern in
   `push_dimse_streaming`.
2. Build the response with `axum::body::Body::from_stream` over an
   `async_stream`/unfold of the receiver: each `InstanceData` maps to three
   `Bytes` chunks (part header + Part-10 header as one chunk, dataset
   `Bytes` zero-copy, CRLF), closed by the final `--boundary--` chunk.
3. `record_wado_outgoing` moves into the stream, per instance.

Mid-stream errors can no longer change the status code (headers are sent);
log and terminate the body early — the truncated multipart (missing closing
delimiter) is detectable by the client. Document this in the handler.

### Files changed
- `src/dicomweb/server/wado/handlers.rs` (all three handlers share one
  streaming helper)
- possibly `Cargo.toml` (`async-stream`, or hand-rolled
  `futures_util::stream::unfold`)

### Test impact
Existing server tests parse complete responses — unchanged. Add a
streaming test with the gated test backend (change 4's): first multipart
part must be readable from the HTTP response before the backend stream ends.

---

## Change 6 — STOW-RS to DIMSE: one association per request

### Goal
An N-instance STOW-RS request costs one DIMSE association, not N.

### Approach
Add a batch store to the backend trait:

```rust
/// Store several instances as one logical operation. Returns one outcome
/// per instance, in order. Default semantics = sequential `store` calls;
/// backends override where batching is cheaper.
async fn store_batch(&self, instances: &[InstanceData], token: Option<&str>)
    -> Vec<anyhow::Result<()>>;
```

- `Backend::Dimse`: one `spawn_blocking` — establish a single association
  proposing the deduplicated `(sop_class, transfer_syntax)` pairs of the
  batch (they are all known upfront: the request body is parsed before
  storing), deliver all instances with incrementing message IDs, release.
  Per-instance C-STORE-RSP statuses map to the per-instance outcomes.
- `Backend::DicomWeb`: phase 1 — loop over `store_instance` (the shared
  reqwest pool from plan 08 change 7 already reuses the connection).
  Phase 2 (optional) — one multipart POST carrying all parts, which STOW-RS
  supports natively; needs `StowClient` to accept a slice and per-instance
  outcomes from the response (single status code otherwise).
- `Backend::LocalArchive` / `Test`: sequential loop.

`store_instances` (STOW handler) switches to `store_batch`; the JSON
`succeeded`/`failed` response semantics are preserved by the per-instance
outcomes.

### Files changed
- `src/backend.rs` (trait + arms), `src/backend/dimse.rs`,
  `src/dicomweb/server/stow/handlers.rs`, optionally
  `src/dicomweb/client/stow.rs`

### Test impact
STOW server tests keep passing. Add a test with a counting destination SCP
(reuse the `push.rs::tests::start_cstore_dest` pattern) asserting one
association carried all instances.

---

## Change 7 — Smaller items

1. **Streaming multipart ingest** — `store_instances` buffers the whole
   request body (`body: Bytes`) before parsing. `multer` accepts a stream;
   feed it `axum::body::Body::into_data_stream()` so parts are parsed and
   (with change 6, batched per-association after a first-part peek, or
   delivered per-part) stored with bounded memory. Only worth doing after
   change 6 settles the batching shape.
2. **QIDO / C-FIND association reuse** — each QIDO query opens a fresh
   C-FIND association. Acceptable (one per HTTP query, small payloads);
   revisit only if profiling shows it matters.

---

## Order of implementation

1. **Change 1** (shared part10 module) — pure refactor, unblocks 2 and 3.
2. **Change 2** (STOW ingest passthrough) — biggest correctness + CPU win,
   small surface.
3. **Change 3** (WADO response wrap without parse) — small, independent.
4. **Change 4** (stream the SCU retrieve) — enables 5.
5. **Change 5** (stream the HTTP response) — largest latency/memory win.
6. **Change 6** (batch store) — trait change, do once the ingest shape from
   change 2 is settled.
7. **Change 7** — follow-ups, optional.

Each change lands as its own commit with the full suite green.

## Verification

Against a real DIMSE peer (or the archive backend) with a large CT series:

- time-to-first-byte of a series-level WADO-RS GET (expect ≈ one instance),
- wall-clock and gateway peak RSS for the full retrieve,
- association count on the peer for an N-instance STOW-RS POST (expect 1),
- byte-identical round trip: STOW an Implicit-VR instance through the
  gateway to the archive and retrieve it back unchanged (pins the
  transcode-removal of change 2).

## What is explicitly out of scope

- Cross-request DIMSE association pooling (keep-alive between HTTP
  requests) — lifecycle/timeout complexity, revisit with profiling data.
- Transcoding policy (e.g. honouring WADO-RS `Accept` transfer-syntax
  parameters) — the gateway forwards the stored syntax verbatim.
- The archive's `list_sop_classes` metadata query (noted in plan 08
  follow-ups; independent of this plan).
- SEND-RS / FHIR paths beyond what the trait signature change requires.
