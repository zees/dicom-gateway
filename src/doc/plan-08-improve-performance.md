# Plan 08 — DIMSE ↔ DICOMweb Translation Performance

## Motivation

The gateway's main purpose is translating between a DIMSE frontend and a
DICOMweb backend. The architecture is already right — the WADO-RS client is a
streaming incremental multipart parser, transcoding is deferred to the DIMSE
send site, and the C-GET handler consumes a channel — but several places
quietly undo that design:

1. **Full-study buffering** — `backend/dicomweb.rs::retrieve()` drains the
   streaming WADO channel into a `Vec` before returning. Time-to-first-C-STORE
   equals the full study download; peak RSS is the whole study.
2. **Redundant codec passes** — each retrieved instance is fully parsed
   (`parse_dicom_part`), fully re-encoded (`encode_instance`), then fully
   parsed *again* (`extract_transfer_uids`) even when no transcoding is
   needed. Up to 3 parses + 2 encodes per instance where 0 are required.
3. **Quadratic multipart scanning** — on `Incomplete`, the parser rescans the
   entire buffered body with a naive byte search on every HTTP chunk. For a
   100 MB part in 16–64 KB chunks this is O(n²) and can dominate CPU.
4. **Redundant copies on C-STORE ingest** — instance bytes are copied twice
   between PDU assembly and the STOW-RS POST, and the whole instance is
   buffered before the upload starts.
5. **C-MOVE drains everything** — `execute_push` collects all instances in
   memory before opening the destination association, only to learn the
   SOP-class list for negotiation.

The changes below are ordered by expected impact. Changes 1–3 transform the
retrieve path (C-GET/C-MOVE); changes 4–5 the store path; change 6 C-MOVE;
change 7 collects small HTTP-level wins.

---

## Change 1 — Raw dataset passthrough: parse only the File Meta group

### Goal
Zero full-dataset parse/encode passes for the common case where the WADO-RS
transfer syntax matches the negotiated DIMSE one (transcode-on-mismatch
already exists at the send site, `do_cstore_subop_raw`).

### Approach
`parse_dicom_part` (src/dicomweb/client/wado.rs) currently parses the whole
Part-10 file into `InMemDicomObject`; `encode_instance`
(src/backend/dicomweb.rs) re-serializes it. Everything needed for forwarding
— SOP Class UID, SOP Instance UID, transfer syntax — lives in the File Meta
group; the bytes after it *are* the dataset in exactly that transfer syntax.

Replace both with a meta-only read:

1. Skip the 128-byte preamble + `DICM` magic (validate the magic; parts
   without a preamble should be rejected as today's parse failure is).
2. `FileMetaTable::from_reader` on a `Cursor` over the part — after it
   returns, the cursor position marks the start of the dataset.
3. Slice the remaining bytes as the dataset, verbatim.

`WadoInstance` then becomes `{ sop_class_uid, sop_instance_uid,
transfer_syntax_uid, dataset_bytes }` — field-for-field identical to
`backend::InstanceData`. Emit `InstanceData` directly from the WADO client
and delete `WadoInstance` and `encode_instance` entirely.

### Files changed
- `src/dicomweb/client/wado.rs` — `parse_dicom_part` → meta-only read
  returning `InstanceData`; channel type becomes
  `mpsc::Receiver<Result<InstanceData>>`; drop the `WadoInstance` type.
- `src/backend/dicomweb.rs` — delete `encode_instance`; `retrieve` forwards
  the client's items unchanged (see Change 2).

### Test impact
- `encode_instance_keeps_implicit_vr_for_oversized_ds_element`
  (src/backend/dicomweb.rs) becomes obsolete: raw passthrough trivially
  preserves the original transfer syntax. Replace with a test asserting the
  dataset bytes are forwarded byte-identical and the meta TS is reported.
- wado.rs tests keep working; add one asserting that
  `dataset_bytes` excludes preamble/meta and starts at the first dataset
  element.

---

## Change 2 — Stream `retrieve()` end-to-end

### Goal
Time-to-first-sub-op = one instance download, not the whole study; peak RSS
= O(channel depth × instance), not O(study). The C-GET handler
(src/dimse/scp/cget.rs) already consumes a receiver — only the backend
defeats it.

### Approach
**Serial path** (src/backend/dicomweb.rs `retrieve`): delete the
`while let Some(item) = rx.recv().await { results.push(...) }` drain +
`vec_to_receiver` re-wrap. After Change 1 the WADO client's channel already
carries `InstanceData`, so the serial path simply returns that receiver.
(Per-item error logging moves to the consumer or a thin forwarding task.)

**Parallel path** (`retrieve_series_parallel`): replace the `join_all`
barrier + `Vec` with a bounded `mpsc::channel` (capacity =
`max_parallel_connections` or 4):
- spawn one supervisor task; it spawns per-instance tasks as today (semaphore
  bound preserved), each task sends its `Ok`/logged-`Err` result into `tx` as
  soon as its download completes;
- return `rx` immediately. Ordering is irrelevant for C-GET sub-ops.

Keep `vec_to_receiver` for the backends that genuinely pre-collect (DIMSE
SCU, tests).

### Backpressure
The bounded channel throttles the HTTP downloads to the DIMSE send rate —
same principle as the archive streaming in plan 04.

### Files changed
- `src/backend/dicomweb.rs` — both paths of `retrieve`,
  `retrieve_series_parallel` signature (returns receiver, no longer
  `Result<Vec<_>>`).

### Test impact
`backend_tests.rs` retrieve tests should still pass (receiver contract
unchanged). Add a wiremock test with a delayed multi-part response asserting
the first instance is received before the response body completes.

---

## Change 3 — Eliminate the redundant full parse for transfer-log UIDs

### Goal
Stop paying a full dataset parse (pixel data included) per instance just to
extract StudyInstanceUID / SeriesInstanceUID for the TUI transfer log.

### Approach
`extract_transfer_uids` (src/dimse/scp/pdu.rs) calls `decode_dataset` on the
complete instance. Replace with an early-terminating read: iterate
`dicom_parser::dataset::read::DataSetReader` tokens and stop as soon as both
UIDs are seen or the current tag exceeds `(0020,000E)` — standard datasets
are tag-ordered, so this terminates long before `(7FE0,0010)` PixelData.
Keep the "empty strings on failure" contract.

Two call sites:
- `src/dimse/scp/cget.rs:94` — per sub-op, on the hot path. With the
  early-stop read this becomes microseconds.
- `src/dimse/scp/handler.rs:316` (C-STORE) — currently runs synchronously on
  the association loop, delaying the next `receive_message`. Move the
  extraction *inside* the already-spawned recording task. This needs the
  task to own the bytes — free once `InstanceData.bytes` is `Bytes`
  (Change 4); until then pass the early-stop read result computed from a
  cheap prefix, or accept the (now tiny) inline cost.

### Files changed
- `src/dimse/scp/pdu.rs` — rewrite `extract_transfer_uids`.
- `src/dimse/scp/handler.rs` — move the call into the spawned task.

### Test impact
Add unit tests: UIDs found before PixelData in a synthetic dataset with a
large trailing element; malformed dataset still yields empty strings.

---

## Change 4 — C-STORE → STOW: zero-copy bytes, Part-10 wrapping, multipart

### Goal
Remove both full-instance copies on the ingest path and fix STOW-RS
compliance while touching the same code.

### Approach
**Zero-copy:** switch `InstanceData.bytes` from `Vec<u8>` to `bytes::Bytes`.
- `receive_message` already assembles an owned `Vec<u8>`; `Bytes::from(vec)`
  is free.
- `handle_cstore` (src/dimse/scp/cstore.rs:32) drops its `data_bytes.to_vec()`.
- `StowClient::store_instance` takes `Bytes`; `reqwest` accepts `Bytes`
  bodies zero-copy — drops the second `to_vec()` (src/dicomweb/client/stow.rs:65).
- Bonus on the retrieve side: `send_data_chunked` can use `Bytes::slice`
  per PDV chunk instead of `data[offset..end].to_vec()` — note dicom-ul's
  `PDataValue.data` is `Vec<u8>`, so the final copy into the PDV remains
  unless dicom-ul changes; still one copy saved per chunk today.

**Compliance (interop, near-free once bytes are cheap):** `store_instance`
currently POSTs bare dataset bytes as single-part `application/dicom`.
PS3.18 requires `multipart/related`, and `application/dicom` parts are
Part-10 files. Build the File Meta group with `FileMetaTableBuilder` (SOP
class/instance from the C-STORE command, TS from the presentation context),
then compose the body as a short chunk sequence:
`[multipart prologue][preamble+DICM+meta][dataset Bytes][epilogue]` via
`Body::wrap_stream` over a small iterator of `Bytes` — no dataset copy.

**Optional, phase 2 — streaming upload:** start the POST when the first data
PDV arrives and feed PDVs through `Body::wrap_stream`, overlapping HTTP
upload with DIMSE receive (memory drops to chunk-size; latency approaches
max(receive, upload) instead of their sum). Requires `receive_message` to
yield C-STORE dataset chunks incrementally — a larger restructuring; do only
if Changes 1–4 leave store throughput unsatisfactory.

Out of scope here: "optimistic ack" (RSP before durable store). It changes
failure semantics and must be an explicit config option if ever wanted.

### Files changed
- `src/backend.rs` — `InstanceData.bytes: Bytes` (+ `bytes` crate dep if not
  already transitive); archive/dimse backend arms wrap their `Vec`s.
- `src/dimse/scp/cstore.rs`, `src/dimse/scp/handler.rs` — ownership
  handoff instead of copy.
- `src/dicomweb/client/stow.rs` — `Bytes` body, multipart + Part-10 wrapping.
- `src/dimse/scp/pdu.rs`, `src/dimse/scp/cget.rs` — `Bytes` through
  `do_cstore_subop_raw` / `send_data_chunked`.

### Test impact
stow.rs wiremock tests must be updated to match `multipart/related` with a
Part-10 payload (assert `DICM` magic at offset 128 inside the part). Verify
against the real backend that multipart STOW is accepted **before** merging —
if the deployed backend only accepts single-part, gate the wrapping behind a
config flag defaulting to compliant behaviour.

---

## Change 5 — Linear-time multipart parsing

### Goal
O(n) parsing of WADO-RS multipart bodies regardless of part size and HTTP
chunk size.

### Approach
`IncrementalMultipartParser` (src/dicomweb/client/wado.rs):
- Add a `scanned_until: usize` cursor. When a boundary search returns
  `Incomplete`, record how far the buffer was scanned; the next attempt
  starts at `scanned_until.saturating_sub(delim.len() - 1)` (overlap covers
  boundaries split across chunks) instead of from the part start. Reset the
  cursor on `drain`.
- Replace `find_bytes` (naive `windows().position()`) with
  `memchr::memmem::Finder`, built once per boundary in `new()`.
  Add `memchr` as a direct dependency (it is almost certainly already in the
  tree transitively).

### Files changed
- `src/dicomweb/client/wado.rs`, `Cargo.toml`.

### Test impact
Existing streaming tests cover correctness; add one feeding a multi-MB part
in 1 KB chunks (guards the cursor logic, and would time out pre-fix if sized
generously). Boundary-split-across-chunks already has coverage via the
`keep = delim.len()-1` path — extend it to the step-5 (body) search.

---

## Change 6 — C-MOVE: negotiate SOP classes without draining the study

### Goal
C-MOVE overlaps backend download with destination C-STOREs and holds O(one
instance) in memory, like C-GET after Change 2.

### Approach
`execute_push` (src/push.rs) drains all retrieves first because association
negotiation needs the SOP-class list. Get that list cheaply instead:

1. QIDO instance-level query scoped to the identifier with
   `includefield=00080016` — one small JSON request. The parallel-retrieve
   path already issues this exact query; share the result (see below).
2. Fallback when the backend can't answer (or for the DIMSE/archive
   backends): propose the full `STORAGE_SOP_CLASSES` list, as the SCP side
   already does for inbound associations.

Then restructure the DIMSE C-STORE delivery to consume the retrieve
receiver directly: establish the association, `while let Some(instance) =
rx.recv().await` → send sub-op → update counters/C-MOVE pending RSPs.
SEND-RS shares `execute_push`; keep its counting semantics intact (empty
retrieve = Failure for SEND-RS, Success for C-MOVE — already handled by the
callers).

While here: the parallel-retrieve QIDO pre-fetch (src/backend/dicomweb.rs)
is a wasted round trip when the count is below threshold. Extract a helper
that returns the instance list (UIDs + SOP classes) so C-MOVE negotiation
and parallel retrieve reuse one query.

### Files changed
- `src/push.rs` — delete `drain_retrieves`; delivery consumes the receiver.
- `src/backend/dicomweb.rs` — shared QIDO instance-list helper.
- `src/backend.rs` — possibly a `list_instances` capability on the trait
  (returning `None`/error for backends without a cheap listing).

### Test impact
handler.rs C-MOVE integration tests (`cmove_handler_*`) must keep passing
unchanged — they pin the status-code rules. Add a test asserting the
destination receives the first instance before the backend stream ends
(test backend gains a "slow stream" mode).

---

## Change 7 — Small HTTP wins

Independent one-liners to few-liners; batch into one PR.

1. **Shared `reqwest::Client`** — QIDO/WADO/STOW each build their own client
   (three separate connection pools; no TCP/TLS reuse between the QIDO
   pre-fetch and the WADO GETs that follow it). Build one client per
   `DicomWebConfig` at `Backend` construction and pass it to all three.
   Also lets HTTP/2 multiplex the parallel instance GETs on one connection.
2. **gzip for QIDO** — enable reqwest's `gzip` feature; JSON worklist
   responses compress well.
3. **`includefield` mapping** — `cfind_to_qido_params`
   (src/dimse/scp/mapping.rs) drops requested-but-empty attributes. Map them
   to `includefield=` query parameters so the SCU gets the attributes it
   asked for in one round trip (interop as much as performance).

---

## Order of implementation

1. **Change 1** (meta-only parse) — removes the most CPU and simplifies the
   types; makes Change 2's serial path a deletion.
2. **Change 2** (stream retrieve) — biggest latency/memory win; trivial
   after 1.
3. **Change 5** (multipart parser) — self-contained, hot-path CPU.
4. **Change 3** (transfer-log UIDs) — small, depends on nothing.
5. **Change 4** (Bytes + STOW wrapping) — touches the shared `InstanceData`
   type, so do it as one focused pass across backends.
6. **Change 6** (C-MOVE streaming) — largest surface (push.rs is shared with
   SEND-RS), benefits from everything above being settled.
7. **Change 7** (HTTP wins) — anytime; independent.

Each change should land as its own commit/PR with the full test suite green.

## Verification

After changes 1–3, benchmark against a real DICOMweb backend with a large CT
series (≥500 instances) and one RT Dose (≥50 MB):

- time-to-first C-STORE sub-op for a series-level C-GET (expect: ≈ one
  instance download instead of full series),
- wall-clock for the full C-GET,
- gateway peak RSS during the transfer,
- CPU time (expect the multipart + codec share to collapse).

After change 4, same for a bulk C-STORE push into the gateway.

## What is explicitly out of scope

- **Optimistic C-STORE ack / store-and-forward queueing** — changes failure
  semantics; separate design discussion if ever needed.
- **Transcoding avoidance via WADO-RS `Accept` transfer-syntax negotiation**
  (asking the server for the TS the DIMSE peer negotiated) — attractive but
  depends on server capabilities; revisit after the passthrough path exists.
- **Streaming/paging QIDO JSON** — C-FIND result sets are small relative to
  instance payloads.
- **dicom-ul API changes** (e.g. `Bytes`-based `PDataValue`) — upstream work.
- The archive and DIMSE-SCU backends beyond what the `InstanceData` /
  receiver signature changes require.
