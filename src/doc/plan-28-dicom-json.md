# Plan 28 — DICOM JSON: WADO-RS metadata, bulk data, frames and JSON STOW-RS

> *Status: Phases 1–6 built 2026-09-26 on branch `dicom-json`, uncommitted;
> Phase 7 measured on Linux only. See [Implementation notes](#implementation-notes).*

## Motivation

The DICOMweb frontend exchanges instance data only as binary
(`multipart/related; type="application/dicom"`). JSON appears only in QIDO-RS
results and the SEND-RS status. PS3.18 also defines:

- **WADO-RS Metadata** — `…/metadata` at study, series and instance level:
  the datasets as `application/dicom+json`, with bulk data (pixel data, large
  binary values) replaced by `BulkDataURI` links;
- **WADO-RS Bulkdata** — the resources those links point to;
- **WADO-RS Frames** — `…/instances/{sop}/frames/{list}`: individual frames of
  the pixel data;
- **STOW-RS with JSON** — `multipart/related; type="application/dicom+json"`:
  a JSON array of datasets followed by the bulk data parts they reference.

Browser viewers depend on the first three. OHIF, the reference example, loads
a series as *first `/metadata`, then frames/bulk data per instance*. Today no
such viewer works against the gateway. JSON STOW-RS is rarely sent, but it is
part of the standard and is added so that DICOMweb is supported in both
directions.

## Decisions

| # | Decision | Choice |
|---|---|---|
| 1 | Internal representation | **Binary Part-10 only.** JSON is produced and consumed only at the DICOMweb frontend, never stored and never passed to a backend |
| 2 | JSON received by STOW-RS | Converted to Part-10 at the frontend, then stored through the existing binary path, for every backend |
| 3 | `/metadata` from the archive | Built on the fly from the Part-10 file; no cache until measured (Phase 7) |
| 4 | `/metadata` via a DICOMweb backend | Passed through; `BulkDataURI`s rewritten to point at the gateway, which relays them |
| 5 | `/metadata` via a DIMSE backend | Full C-GET of the scope into a **short-lived retrieve cache**; later bulkdata/frames requests are served from it (option B) |
| 6 | Cache access | An entry is served only to requests with the same token as the one that filled it |
| 7 | Frames | As stored: native frames as `application/octet-stream`, compressed frames in their compressed media type. Transcoding stays with plan 24 |
| 8 | STOW-RS response | Becomes the PS3.18 `application/dicom+json` response (Referenced / Failed SOP Sequence) |
| 9 | `application/dicom+xml` | Not supported: 406 for Accept, 415 for STOW Content-Type |

### Why binary only (Decision 1)

- JSON cannot represent a stored instance completely: it has no transfer
  syntax and no File Meta, and compressed pixel data exists only as separate
  bulk parts. `dicom-json` 0.10 drops encapsulated pixel data while
  serializing.
- Everything that reads the archive expects Part-10: C-GET/C-MOVE, WADO-RS,
  the archive browser (dump, send), reconcile, and the sparse index read. A
  second format would give each of them a second branch, and DIMSE retrieval
  of JSON-stored data would convert on every read.
- An instance is stored once and read many times, so converting at ingest is
  cheapest.
- Part-10 files can be opened by any DICOM tool.

**Accepted limitation:** binary → JSON → binary is not byte-identical. DS and
IS become JSON numbers, so `"1.50"` comes back as `1.5` (RT ContourData is all
DS). This affects only the JSON view; the stored original is never touched.

## Building blocks

### B1. `src/dicomweb/json.rs` — dataset ↔ DICOM JSON

**Serialize** `to_json(obj, bulk: &BulkUris) -> serde_json::Value`, an own
recursive walk that delegates primitive values to `dicom-json`
(`DicomJson<&InMemElement>`):

- **Bulk elements** become `{"vr": …, "BulkDataURI": …}`. These are
  PixelData `(7FE0,0010)`, FloatPixelData `(7FE0,0008)`,
  DoubleFloatPixelData `(7FE0,0009)`, and every OB/OD/OF/OL/OV/OW/UN value
  longer than `BULK_THRESHOLD` (1 KiB), at any depth. Smaller binary values
  are sent as `InlineBinary`.
- The walk also handles encapsulated pixel data, which `dicom-json` skips.
- `BulkUris` builds the URI for an instance and a **tag path**:
  `{base}/studies/{st}/series/{se}/instances/{sop}/bulkdata/{path}`. The path
  is `7FE00010` at top level and `00540016/0/00181072` inside sequence items
  (tag / item index / tag).

**Deserialize** `from_json(value, resolve: impl FnMut(&str) -> Option<BulkPart>)`:

- A pre-pass over the JSON removes every element carrying `BulkDataURI` and
  records `(tag path, VR, URI)`. The `dicom-json` deserializer accepts
  `BulkDataURI` but leaves the value empty.
- `dicom_json::from_value` builds the rest.
- The recorded elements are inserted with the resolved bytes.

The result is an `InMemDicomObject` plus the transfer syntax the bulk parts
imply (B3).

Unit tests: round trips of CT, RT Struct, RT Plan and RT Dose; nested bulk
data; values at and above the threshold; encapsulated pixel data turning into
a `BulkDataURI`; DS normalization documented by a test.

### B2. Base URL for `BulkDataURI`

`BulkDataURI` values are absolute. The base is:

- `[frontend.dicomweb] public_url` when set. This is new, optional, and
  needed behind a reverse proxy.
- Otherwise the scheme of the listener (TLS or not) + the `Host` header +
  the mount path.

A `Host` that does not parse as host[:port] gives 400. The value is never
reflected unchecked.

### B3. Part-10 file access — `src/dicomweb/part10_read.rs`

Shared by the archive and the DIMSE retrieve cache, since both hold Part-10
files:

- `read_metadata(path) -> (InMemDicomObject, Vec<BulkLocation>)`: a
  token-level read. Values of bulk elements are skipped, keeping their file
  offset and length. The read stops after the PixelData header: its VR,
  whether it is encapsulated, and the fragment offsets are recorded, but the
  value is not read.
- `read_bulk(path, tag_path) -> BulkValue`: seeks to a recorded element. A
  native value comes back as a file slice (`Payload::File`); encapsulated
  pixel data comes back as fragments.
- `read_frames(path, &[u32]) -> Vec<Frame>`:
  - **Native:** frame size = Rows × Columns × SamplesPerPixel ×
    BitsAllocated / 8, sliced from the pixel data.
  - **Encapsulated**, tried in this order:
    - Extended Offset Table.
    - Basic Offset Table.
    - One fragment per frame.
    - A single frame made of all fragments.
    - Anything else is an error (500, logged with the SOP UID).
- Media type by transfer syntax, per PS3.18 table 8.7.3-5:
  - JPEG Baseline/Extended/Lossless → `image/jpeg`
  - JPEG-LS → `image/jls`
  - JPEG 2000 → `image/jp2`
  - HTJ2K → `image/jphc`
  - RLE → `image/dicom-rle`
  - Native → `application/octet-stream`

  Each part's `Content-Type` carries `transfer-syntax=<uid>`.

### B4. Accept negotiation

- `/metadata`: `application/dicom+json` (and `application/json`, `*/*`,
  absent). Anything else → 406.
- Bulkdata and frames: `multipart/related; type="application/octet-stream"`
  (the default) or a compressed media type, with `transfer-syntax=*` or the
  stored UID.
- Compressed data without a matching Accept → 406 until plan 24 Phase B can
  decode. The response body names the stored syntax.
- Uses the Accept parser the admin request view already has
  (`admin/http_request_routes.rs`); it moves to a shared place.

### B5. Backend trait additions

```rust
/// One instance's DICOM JSON, BulkDataURIs already pointing at the gateway.
async fn metadata(&self, id: &InstanceId, token: Option<&str>, uris: &BulkUris)
    -> Result<mpsc::Receiver<Result<serde_json::Value>>>;
async fn bulkdata(&self, id: &InstanceUid, path: &TagPath, token: Option<&str>)
    -> Result<BulkResponse>;
async fn frames(&self, id: &InstanceUid, frames: &[u32], accept: &FrameAccept, token: Option<&str>)
    -> Result<BulkResponse>;
```

`BulkResponse` is either parts read from a Part-10 file (archive, DIMSE cache)
or a relayed HTTP body with its `Content-Type` (DICOMweb backend).

## Phase 1 — archive: metadata, bulkdata, frames

1. Routes, all under the WADO service switch (`disabled_services`) and the
   same auth layer:
   - `GET /studies/{st}/metadata`, `…/series/{se}/metadata`,
     `…/instances/{sop}/metadata`;
   - `GET …/instances/{sop}/bulkdata/{*path}`;
   - `GET …/instances/{sop}/frames/{list}` (comma-separated, 1-based;
     400 on 0, 404 beyond NumberOfFrames).
2. `/metadata` streams a JSON array: `[` after the first instance is ready,
   one element per instance, `]` at the end. The status is committed after
   the first instance, as `retrieve_response` does today. A mid-stream error
   truncates the body without `]`, so the client sees invalid JSON rather
   than a silently short array. Files are read in parallel with the
   concurrency of the parallel archive reads.
3. The archive backend implements B5 over B3.
4. Capabilities document and OPTIONS answers list the new resources.
5. Performance: the op meter records `metadata`, `bulkdata` and `frames` as
   WADO operations with bytes and instance counts. The request log labels the
   routes.

**Tests:** handler tests for each route with native and encapsulated
fixtures; 204 for an empty scope; 404 for an unknown instance or tag path;
406 negotiation; truncation on a mid-stream read error.

## Phase 2 — CORS for browser viewers

A viewer served from another origin (OHIF on its own port) needs CORS.

- New `[frontend.dicomweb] cors_allowed_origins = []`. Empty (the default)
  means no CORS headers at all.
- Only listed origins are echoed; there is no wildcard.
- Preflight is answered for the DICOMweb routes with `Authorization`,
  `Accept` and `Content-Type` allowed.
- Consistent with plan 18: the internet-facing router stays closed unless
  configured.

Editable in the web and desktop config editors next to `public_url`.

## Phase 3 — DICOMweb backend: pass-through

1. `WadoClient::metadata(id)` fetches the backend's `…/metadata` JSON.
2. Every `BulkDataURI` that starts with the backend's `base_url` is rewritten
   to `{own base}/bulkdata-relay/{rest}`, where `rest` is the remainder after
   `base_url`. URIs on any other origin (some cloud archives put bulk data on
   a storage host) are left untouched and logged once per backend.
3. `GET {mount}/bulkdata-relay/{*rest}` fetches `base_url + rest` with the
   request's token and streams the response through with its `Content-Type`.
   `rest` containing `..` or `//` segments → 400. The host is fixed by
   configuration, so this is no open proxy (see the SEND-RS SSRF note).
4. Frames: `…/frames/{list}` is relayed to the backend's frames resource with
   the client's `Accept`.
5. Our own bulkdata route (`…/bulkdata/{path}`) is relayed the same way. It
   is reached only by URIs the backend itself expressed in our scheme.

**Tests:** wiremock backend: rewriting, relay with token, non-origin URIs
untouched, `..` rejected.

## Phase 4 — DIMSE backend: retrieve cache

### Why

A DIMSE PACS has no headers-only retrieve. `/metadata` needs a full C-GET,
and the viewer then asks for the pixel data of every instance. Without a cache
that is a second full C-GET of the same data.

### Cache — `src/backend/retrieve_cache.rs`

- **Where:** `{instance_dir}/retrieve-cache/`, Part-10 files written as the
  archive writes them (header + dataset bytes verbatim). The directory is
  wiped at startup and at shutdown, and created with mode 0700 on Unix.
- **Index (in memory):**
  - per SOP Instance UID: file, size, study/series UID, transfer syntax, the
    `BulkLocation`s from B3, token fingerprint, last access;
  - per completed scope (study or series + fingerprint): the SOP UIDs and when
    the retrieve finished.
- **Token fingerprint:** SHA-256 of the bearer token, or empty without auth.
  A lookup matches only the same fingerprint (Decision 6).
  - Why: with the DIMSE JWT relay, the PACS enforces access per token. A cache
    shared across tokens would hand data to a caller the PACS never checked.
  - Cost: after a token refresh the cache misses and the data is retrieved
    again.
- **Limits** (new keys under `[dimse_client]`):
  - `retrieve_cache = true`;
  - `retrieve_cache_max_bytes` (default 4 GiB): least recently used entries
    are evicted when a new one would exceed it;
  - `retrieve_cache_idle_secs` (default 600): expiry after the last access;
  - `retrieve_cache_max_age_secs` (default 3600): absolute expiry, bounding
    how stale the data can be relative to the PACS.
  - A sweep runs every 30 s.
- **Files in use:** a reader holds an `Arc` guard. Eviction removes the index
  entry at once and deletes the file when the last guard drops. Windows cannot
  delete an open file.
- **Single flight:** a miss for an instance or scope already being retrieved
  waits for that retrieve instead of starting another C-GET. Viewers fire many
  frame requests in parallel.

### Use

- `metadata(scope)`:
  - **Complete-scope hit:** JSON from the cached files.
  - **Otherwise:** the existing retrieve (parallel C-GET, plan 25). Each
    arriving instance is written to the cache, its JSON is sent to the
    response as soon as it is written, and the scope is marked complete at the
    end. A failed retrieve leaves the instances already cached but does not
    mark the scope complete.
- `bulkdata` / `frames`: served from the cached file via B3. On a miss, an
  instance-level C-GET fills the cache first.
- WADO-RS instance retrieve of a complete cached scope is served from the
  cache too. C-GET/C-MOVE through the DIMSE frontend do not use it.
- Performance tab: cache hits and misses per op, and the current cache size
  in the status summary.

**Tests:**
- Test backend counting retrieves: `/metadata` then 50 frame requests → one
  retrieve.
- Different token → second retrieve.
- Idle and max-age expiry.
- LRU eviction at the byte cap.
- Eviction while a reader holds the file.
- Single flight with concurrent misses.
- Startup wipes leftover files.

## Phase 5 — JSON STOW-RS

1. `store_instances` branches on the `type` parameter of `Content-Type`:
   - `application/dicom`: as today;
   - `application/dicom+json`: new;
   - anything else: 415.
2. The first part is the JSON array (possibly several JSON parts; each is
   one array). The following parts are bulk data identified by
   `Content-Location`, matched to `BulkDataURI` values (absolute or relative
   to the request URL).
3. An instance is assembled as soon as all of its URIs are resolved and is
   pushed into the existing `store_stream` channel. Unresolved parts are held
   against the `ReadAheadBudget`.
4. Conversion (B1 `from_json`):
   - native bulk data → Explicit VR Little Endian;
   - a compressed bulk part → its transfer syntax (from `transfer-syntax=` on
     the part, else from the media type), encapsulated with an empty Basic
     Offset Table, one fragment per frame;
   - Specific Character Set is set to `ISO_IR 192`, since all strings are
     now UTF-8;
   - File Meta is generated as for DIMSE-received data.
5. An instance missing its SOP Class or SOP Instance UID, with an unresolved
   URI, or whose bulk data does not match (e.g. native length ≠ Rows ×
   Columns × …) fails on its own with a reason in the response (Phase 6). The
   other instances are still stored.
6. **Check against PS3.18 §10.5 during implementation:** how multi-frame
   compressed pixel data is split into parts (one part per frame vs. one
   multipart). Until clarified, only what the standard spells out is
   accepted; the rest fails per instance with a clear reason.

**Tests:** native CT, compressed (JPEG-LS single frame), RT Struct without
bulk data, UTF-8 names, a missing bulk part, mixed success. Stored files are
checked with `dcmdump` in verification.

## Phase 6 — conformant STOW-RS response

Today the response is `{"succeeded": [...], "failed": [...]}` in plain JSON.
Neither the gateway nor dicom-browser reads it.

It becomes `application/dicom+json` per PS3.18 §10.5.3:

- (0008,1190) Retrieve URL;
- (0008,1199) Referenced SOP Sequence with Class, Instance and Retrieve URL;
- (0008,1198) Failed SOP Sequence with (0008,1197) Failure Reason:
  - `0xC000` for unparseable data;
  - `0x0110` for a backend failure;
  - `0xA700` when the backend reports out of resources.

The status codes stay: 200 all stored, 202 partly, 409 none. Applies to
binary and JSON STOW alike.

## Phase 7 — archive metadata cache: measure, then decide

Not built up front (Decision 3). After Phase 1, measure study-level
`/metadata` on a large CT study (≥ 500 instances) and an RT study, on Linux
and on the Windows test machine, where per-file open cost dominates
(readbench).

Build a derived cache only if study-level `/metadata` takes over ~2 s. The
cache would be compressed JSON per instance in a SQLite column, written at
ingest, removed with the row, and rebuilt by reconcile; it is never a second
source of truth.

## Verification

On a scratch instance, not the live `~/app/DICOMGateway` ones:

1. **Archive + OHIF** (container, `cors_allowed_origins` set to its origin):
   open a CT series, an RT Dose and an RT Struct. With the OHIF RT plugin,
   contours are shown.
2. `curl` `/metadata`, bulkdata and frames: check the JSON against `dcm2json`
   output of the same file (DS formatting aside), and frame bytes against
   `dcmdump +W`-extracted pixel data.
3. **DIMSE backend** (dcmtk `dcmqrscp` or Orthanc over DIMSE) + OHIF: the
   series loads, and the Performance tab shows one C-GET per series, then
   only cache hits. Repeat with a second token → second C-GET.
4. **DICOMweb backend** (Orthanc with the DICOMweb plugin) + OHIF: loads
   through the gateway, and no request goes directly from the browser to
   Orthanc.
5. **JSON STOW-RS** of native, compressed and RT data, then retrieve as
   binary and `dcmdump`: character set, transfer syntax and pixel data
   correct. The response parses as DICOM JSON.
6. **Cache limits:** a small `retrieve_cache_max_bytes` gives eviction and
   re-retrieve. After a restart the cache directory is empty.

## Out of scope

- `application/dicom+xml`.
- Rendered and thumbnail resources.
- Transcoding frames to syntaxes other than the stored one (plan 24
  Phase B/D).
- `POST /studies/{study}` (STOW-RS to a given study).
- Caching for C-GET/C-MOVE through the DIMSE frontend.
- A persistent (restart-surviving) retrieve cache.

## Implementation notes

Built 2026-09-26. Where the code differs from the plan above, or found
something the plan did not know:

- **B5** is inherent methods on `Backend` (`metadata`, `bulkdata`, `frames`,
  `relay_bulkdata`), not `BackendTrait` methods: `Backend` is the trait's only
  implementation.
- **B3** does not stop at the pixel data for nested values: `dicom-parser`'s
  `skip` reads through a value rather than seeking, so a large binary value
  *before* the pixel data is still read once. The top-level pixel data is
  never read; its fragments are located with direct item-header reads.
  Deflated and big-endian files are decoded whole instead.
- **B1:** Specific Character Set is sent as `ISO_IR 192` (as `dcm2json`
  does), since JSON strings are UTF-8. An empty sequence is written as
  `{"vr":"SQ"}` (as dcmtk does) and read back as zero items; `dicom-json`
  alone would drop it. `serde_json` needs `float_roundtrip`, or FD values
  come back one ULP off.
- **B4:** `*/*` receives compressed frames as stored; so does
  octet-stream with `transfer-syntax=*` (what OHIF sends), labelled
  octet-stream.
- **Phase 3 is reachable since plan 30** (2026-09-27): a DICOMweb frontend
  may relay to a DICOMweb backend, and with `[dicomweb] encoding = "json"`
  `/metadata` passes through as built here. Verification step 4 can now be
  run; it has not been yet. (Before plan 30 the gateway refused the mode and
  the pass-through was tested with a wiremock backend only.)
- **Phase 4:** the "serve a complete cached scope" shortcut is opt-in via
  `RetrieveOptions::from_cache`, set only by WADO-RS, so C-GET/C-MOVE through
  the DIMSE frontend never use the cache. An empty retrieve is not cached as a
  complete scope. Without `retrieve_cache`, the three resources answer 501.
- **Phase 5:** bulk parts waiting for their dataset are *not* held against
  the `ReadAheadBudget` — they are freed only when their instance is complete,
  so waiting on the budget could never end. They have their own 1 GiB cap per
  request. Compressed multi-frame pixel data is accepted as one part per frame
  sharing a `Content-Location`, in frame order.
- **Phase 7 (Linux, debug build):** study-level `/metadata` of a 160-instance
  CT study takes 0.52 s, first byte after 4 ms. No metadata cache needed
  there; the Windows test machine is unmeasured.

Verification on a scratch instance (2026-09-26): steps 2, 3, 5 and 6 pass —
`/metadata` of 298 instances matches `dcm2json` apart from `dcm2json`'s
6-digit float printing, 334 bulk values byte-identical, compressed frames
equal to the stored fragments; through the DIMSE backend one C-GET per
series, then 944 frame requests as cache hits, a second token a second
C-GET, a small cap evicting and re-retrieving; JSON STOW of CT, SEG, RT Dose,
RT Struct, RT Plan, Parametric Map, Raw Data and Key Object Selection stores datasets identical to the
originals up to DS formatting. Step 1 (OHIF) not run; step 4 impossible (see
above).

Found on the way and fixed (2026-09-26, same branch): the gateway's own C-GET
SCP read an IMAGE-level SOP Instance UID *list* (`a\b\c`, which plan 25's
split retrieve sends) as one UID, found nothing, and answered success with
zero instances; C-MOVE the same. Both now retrieve one scope per UID
(`split_uid_list` in `src/dimse/scp/mapping.rs`). Also a split retrieve with
`max_connections = 1` failed after `acquire_timeout_secs`: every split worker
asked for a permit beside the operation's own. The first worker now runs on
the operation's permit, and extra ones start only with a permit free at once.

**Encoding switches (added 2026-09-26, at Christof's request).**
`[frontend.dicomweb] encoding = "both" | "binary" | "json"` limits what the
frontend serves and accepts. `[dicomweb] encoding = "binary" | "json"` lets a
DICOMweb backend retrieve through `/metadata` + bulk data and store through
JSON STOW-RS. This relaxes Decision 1 for that backend only: storage stays
Part-10, but instances cross that one link as JSON and are converted on the
way (not byte-identical). Both are in the web config editor; the desktop
editor does not show them yet.
