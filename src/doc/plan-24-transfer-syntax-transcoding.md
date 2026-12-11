# Plan 24 — Transfer syntaxes and pixel-data transcoding

> *Status: proposed 2026-09-18 on `improve-gateway-performance`, nothing
> implemented. The decisions in the table below are recommendations and still
> need Christof's go-ahead; the ones marked **open** need an answer before
> their phase starts.*

## Motivation

The gateway has no pixel-data codec. `transcode_dataset`
(`dimse/scp/pdu.rs`) re-encodes a dataset between Explicit and Implicit VR LE
and passes compressed pixel data through **only** when the stored and the
negotiated syntax are the same. Every other case with pixel data fails its
sub-operation. What that means today:

| Stored / delivered as | Client wants | C-GET (gateway = SCP) | C-MOVE (gateway sends) |
|---|---|---|---|
| Explicit VR LE | JPEG Lossless only | fails — context refused | fails — context refused, supplementary association too |
| Explicit VR LE | JPEG Lossless, then Explicit | uncompressed | uncompressed |
| JPEG Lossless | JPEG Lossless | **fails** — the SCP never accepts a compressed syntax | passes through |
| JPEG Lossless | Explicit / Implicit only | fails — would need decoding | fails — would need decoding |
| mixed syntaxes in one study | anything | per instance, as above | instances whose syntax differs from the **first** instance's may fail (§A2) |

Where the behaviour comes from:

- **Frontend SCP** accepts only Explicit and Implicit VR LE, for every context
  (`dimse/scp/handler.rs`, `with_transfer_syntax(EXPLICIT_VR_LE)` /
  `(IMPLICIT_VR_LE)`). dicom-ul takes the first syntax of the requestor's list
  that is in that set.
- **C-GET sub-ops** use the first accepted context for the class, whatever its
  syntax (`find_presentation_context`).
- **C-MOVE / SEND-RS** propose every class with the *first* instance's syntax
  plus Explicit and Implicit VR LE in one context (`push::negotiate_sop_pairs`,
  `dimse::scu::client::cstore_contexts`), and look the context up by class
  only (`push_dimse_one`, `store_and_release`). The DIMSE backend's C-STORE
  path (`backend/dimse.rs`) already prefers a context whose syntax matches.
- **DICOMweb backend** sends `Accept: multipart/related; type="application/dicom"`
  without a `transfer-syntax` parameter (`dicomweb/client/wado.rs`). PS3.18
  makes Explicit VR LE the default then, so a conforming server decompresses;
  a server that returns the stored syntax instead makes compressed instances
  fail on C-GET.
- **Archive** stores and returns every instance in the syntax it arrived in.
  Compressed data reaches it through STOW-RS (the C-STORE SCP only accepts
  native syntaxes), and **C-GET can then never deliver it**.
- **DIMSE backend** C-GET proposes only native syntaxes (the PACS
  decompresses); its C-MOVE receiver accepts whatever the PACS offers first
  (`dimse/scu/cmove.rs`, no syntax list), so compressed data can arrive there
  too and hits the same C-GET limit.

## Constraints

### dicom-rs 0.10 codecs

From `dicom-transfer-syntax-registry` 0.10 (`entries.rs`):

| Syntax | Decode | Encode | Feature / dependency |
|---|---|---|---|
| JPEG Baseline `.4.50` (lossy) | yes | yes (8 bit) | `jpeg` — pure Rust |
| JPEG Extended `.4.51` (lossy) | yes | no | `jpeg` |
| JPEG Lossless `.4.57`, SV1 `.4.70` | yes | **no** | `jpeg` |
| RLE Lossless `.5` | yes | **no** | `rle` — pure Rust |
| JPEG-LS lossless `.4.80` / near-lossless `.4.81` | yes | yes | `charls` — C++ (CMake) |
| JPEG 2000 (+ HTJ2K) | yes | **no** | `openjp2` (Rust port) or `openjpeg-sys` (C) |
| JPEG XL `.4.110`–`.4.112` | yes | yes (lossless, lossy) | `jpegxl` — pure Rust |
| Encapsulated Uncompressed `.1.98`, Deflated Image Frame | yes | yes | built in / `deflate` |

`dicom-pixeldata` 0.10 provides `Transcode::transcode(&ts)` on a
`FileDicomObject`; it decodes to native pixels when needed and then encodes
with the target's writer.

**The example that started this — a client asking for JPEG Lossless — needs an
encoder dicom-rs does not have.**

### dicom-ul acceptance

`ServerAssociationOptions` has one transfer-syntax list per association. For
each proposed context, dicom-ul accepts the first syntax *in the requestor's
order* that is in that list. There is no per-context hook (`Negotiation` only
covers roles and extended negotiation). DCMTK `getscu +xs` proposes one
context per class, `[JPEG Lossless SV1, Explicit LE, Explicit BE, Implicit LE]`,
so adding a compressed syntax to the gateway's list makes that client get the
compressed context, even for instances stored uncompressed.

### The rule this plan follows

> **The SCP accepts a syntax only if the gateway can deliver *every* instance
> it holds in that syntax.**

Native syntaxes qualify once decoding exists (Phase B). A compressed syntax
qualifies only when the gateway can also *encode* it (Phase C). Rejected
alternative: accepting compressed syntaxes for pass-through only. It fixes
compressed-stored instances but makes `getscu +xs` fail on every uncompressed
instance, a regression from today.

## Decisions

| # | Question | Recommendation |
|---|---|---|
| 1 | Phase order | A (context selection, no codecs) → B (decoding) → C (encoding) → D (DICOMweb frontend). Each phase ships on its own |
| 2 | Lossy compression | Never introduced by the gateway. Lossy syntaxes are never accepted or proposed unless the instance is already stored in exactly that syntax (pass-through) |
| 3 | Codec dependencies | `dicom-pixeldata` with `jpeg`, `rle` and `openjp2`, all pure Rust. CharLS (JPEG-LS) behind an opt-in cargo feature `jpegls`, because the Windows build is uncompiled and a C++/CMake dependency is a risk there |
| 4 | **open** — JPEG Lossless encoder | Write our own SV1 encoder (§C1, a few hundred lines, testable against `jpeg-decoder` and DCMTK). Without it, "client asks for JPEG Lossless" stays unanswered |
| 5 | **open** — compressed syntaxes accepted by the SCP | Opt-in list in `[frontend.scp]`, empty by default (today's behaviour). Enable per deployment after interop tests; reconsider the default later |
| 6 | **open** — DICOMweb backend `Accept` | New option `[backend.dicomweb] retrieve_transfer_syntax`, unset = today's request. Recommend `"*"` (as stored) where the server supports it, once Phase B is in |
| 7 | Decode limits | Refuse to decode an instance whose native pixel data would exceed `max_decoded_bytes` (default 1 GiB). Cap concurrent decodes/encodes at the number of cores |

## Phase A — choose contexts by syntax (no codecs)

### A1. One context selection helper

`dimse::pick_context(contexts, sop_class, stored_ts) -> Option<(id, ts)>`,
over accepted contexts of that class:

1. a context whose syntax **is** `stored_ts` — pass-through;
2. a native context (Explicit / Implicit VR LE) — re-encode, and with Phase B
   decode first. RT classes keep preferring Implicit VR LE (DVH Data, see
   `find_presentation_context`);
3. any other accepted context — only usable once Phase C can encode it;
4. none.

`transcode_dataset` stays the single place that decides whether a pair is
possible. The helper replaces `find_presentation_context` (C-GET SCP),
the lookup in `push_dimse_one` and `store_and_release`, and the one in
`backend/dimse.rs`.

### A2. C-MOVE / SEND-RS proposal per (class, syntax)

- `ScopeInventory` gains `transfer_syntaxes: Vec<(String, String)>` —
  distinct (SOP class, syntax) pairs. The archive fills it from its index
  (`store.list_sop_classes` groups by `transfer_syntax` too). Backends that
  cannot list syntaxes leave it empty.
- Per class the proposal carries **separate** contexts: one `[ts]` per
  distinct stored syntax, then one native `[Explicit LE, Implicit LE]`
  (`[Implicit LE, Explicit LE]` for RT classes). A destination can then accept
  both the compressed and the native context, and each instance picks its own
  via A1. `StorageContexts::add_distinct` already supports this.
- Order under the 128-context cap: the first instance's class first (as
  today), then class by class. Classes that don't fit fall back to the
  supplementary association (plan 21).
- Backends without a syntax listing: first instance's syntax as a `[ts]`
  context, plus the native context per class.

### A3. Supplementary association when the context is unusable

Today a supplementary association is opened only when the class has **no**
accepted context. It is also opened when A1 finds contexts but
`transcode_dataset` refuses all of them. It proposes `[stored_ts]` and the
native context for that one class. It stays open for the rest of the move,
keyed by (class, syntax), so a study of 500 such instances does not open 500
associations. It is released when the move ends.

### A4. DICOMweb backend `Accept`

`DicomWebConfig.retrieve_transfer_syntax: Option<String>`:

- unset — `multipart/related; type="application/dicom"` (today);
- `"*"` — `…; transfer-syntax=*`, instances as stored;
- a UID — `…; transfer-syntax=<uid>`.

The WADO client already takes each part's syntax from its File Meta
(`dicomweb/part10.rs`), so nothing downstream changes. A 406 is reported as
the backend error it is, with the configured value in the message.

### A tests

- `pick_context`: exact match wins; native fallback; RT prefers Implicit;
  compressed-only context with native data → `None` before Phase C.
- `negotiate_sop_pairs` with a mixed inventory proposes `[JPEG-LL]` and native
  contexts for the same class; `push` test destination accepting both
  delivers a mixed study without a failure (extend
  `an_implicit_only_destination_gets_the_instance_transcoded`).
- A3: destination accepting only `[JPEG-LL]` for CT on the first association;
  a later Explicit instance goes over one supplementary association, reused
  by the next one.
- Archive `list_sop_classes` returns syntax pairs.

## Phase B — decoding (compressed → native)

### B1. Dependency

```toml
dicom-pixeldata = { version = "0.10", default-features = false, features = ["jpeg", "rle", "openjp2", "rayon"] }
```

`jpegls = ["dicom-pixeldata/charls"]` as an opt-in gateway feature. Check
build time and binary size added by `openjp2`, and that the Windows target
still builds (`build_all.sh`).

### B2. `transcode_dataset`

*Amended by plan 49:* RLE Lossless is already decoded and encoded in
`transcode_dataset` by the gateway's own `codec::rle` (1-bit frames
included, which dicom-pixeldata 0.10 does not handle). Keep that branch; the
steps below apply to every other compressed syntax.

The refusal branch in `transcode_dataset` becomes:

- `from` encapsulated, `to` native, pixel data present → decode. The dataset
  is wrapped as a `FileDicomObject` (meta built from `from` and the SOP
  class / instance UIDs), `Transcode::transcode(to)` runs, and the inner
  dataset is encoded with `encode_dataset` as today (keeps the VR=UN
  promotion for oversized Explicit VR values).
- Check what `dicom-pixeldata` does with Photometric Interpretation
  (`YBR_FULL_422` from JPEG Baseline → `RGB`), Planar Configuration and
  Lossy Image Compression (0028,2110), which must stay `01` after
  decoding a lossy source. Fix up anything it leaves inconsistent.
- Before decoding: compute the native size from Rows × Columns × Number of
  Frames × Samples per Pixel × Bits Allocated / 8 and refuse above
  `max_decoded_bytes` (Decision 7).
- Errors name both syntaxes and the codec's message, e.g. `cannot decode
  1.2.840.10008.1.2.4.90: …`, and fail only that sub-op.

### B3. Where it runs and what it costs

- Every caller already runs `transcode_dataset` off the async runtime
  (C-GET sub-ops inside `block_in_place`, C-MOVE senders on worker threads),
  so no call site moves. A semaphore in `limits.rs` caps concurrent codec
  runs (Decision 7).
- A decoded instance is held whole in memory; file-backed payloads
  (`Payload::File`) are read into memory only when decoding is needed.
- Performance tab: the operation record gains `transcoded` (count) and
  `transcode` (time). The time already falls outside receive / backend /
  delivery (`perf.rs`, "decoding, transcoding"); this names it.

### What Phase B fixes

Compressed instances in the archive, in a DICOMweb backend that returns them
as stored, or pulled in by the DIMSE backend's C-MOVE become retrievable over
C-GET, uncompressed. C-MOVE destinations that accept only native syntaxes get
them too. The SCP's accepted syntaxes don't change.

### B tests

Fixtures are built in the test, as the existing tests do, not checked in:

- JPEG Baseline: encoded with the `jpeg` writer from a synthetic 8-bit frame;
  decode → Explicit, compare pixels within JPEG tolerance, check
  Photometric Interpretation.
- RLE: a hand-built RLE fragment (PS3.5 Annex G is simple enough to write in
  the test); decode must be bit-exact.
- JPEG Lossless SV1: one small encoded frame as a byte constant in the test
  (made once with `dcmcjpeg`, generator command in a comment); bit-exact.
- `max_decoded_bytes` refusal; a dataset without pixel data is unchanged.

## Phase C — encoding what clients ask for (native → compressed)

### C1. JPEG Lossless SV1 encoder (Decision 4)

`src/codec/jpeg_lossless.rs`, used when the target is `.4.70` (and `.4.57`,
by writing selection value 1):

- ITU T.81 process 14, predictor 1, point transform 0; per frame one
  JPEG stream (SOI, SOF3, DHT, SOS, entropy data, EOI).
- Precision 2–16 bits, 1 component; 3 components (RGB, planar or
  interleaved input) interleaved in one scan.
- Huffman table optimised per frame (two passes: count difference categories,
  build the table per T.81 Annex K.2).
- Output: one fragment per frame, Basic Offset Table filled.
- Tests: round trip through `jpeg-decoder` (via `dicom-pixeldata`), bit-exact
  for 8, 12 and 16 bit, signed and unsigned, 1 and 3 components, multi-frame.
  Interop: `dcmdjpeg` decodes the output identically (manual check, see
  Verification).

RLE Lossless (PS3.5 Annex G: byte planes, PackBits) is the same kind of work
and smaller; add it only if a client needs it.

### C2. Producible syntaxes

`dimse::producible_syntaxes()` lists what the gateway can encode from any
decodable input: JPEG Lossless `.4.57` / `.4.70` (C1), JPEG-LS lossless
`.4.80` (with `jpegls`), JPEG XL lossless `.4.110`, RLE `.5` (if written).
No lossy syntax (Decision 2).

### C3. SCP accepted syntaxes (Decision 5)

`ScpConfig.compressed_transfer_syntaxes: Vec<String>`, default empty.
Validated at load: every entry must be in `producible_syntaxes()`, otherwise
the config is rejected with the offending UID. The SCP's list becomes
Explicit, Implicit, then these. Because the list is per association (see
Constraints), it also applies to incoming C-STORE: a modality that prefers
JPEG Lossless will then send compressed data, stored and relayed as received;
Phase B decodes it for any destination that needs native.

C-FIND / C-GET / C-MOVE / Verification contexts are proposed by clients with
native syntaxes in practice; an identifier encoded under a compressed syntax
is still Explicit VR LE, which `decode_dataset` reads.

### C4. C-MOVE destinations

`MoveDestinationConfig.compressed_transfer_syntaxes: Vec<String>`, same
validation. For such a destination the proposal (A2) adds one `[ts]` context
per configured syntax and class. With A1, an instance stored in that syntax
passes through, a native one uses the native context, and only when the
destination refuses native is it encoded.

### C tests

- SCP with `compressed_transfer_syntaxes = [".4.70"]`: a C-GET association
  proposing `[.4.70, Explicit]` gets `.4.70`; an Explicit-stored CT is
  encoded, a `.4.70`-stored CT passes through byte for byte.
- Config validation refuses a lossy or unproducible syntax.

## Phase D — DICOMweb frontend (follow-up)

WADO-RS ignores the `transfer-syntax` parameter today and always returns the
stored syntax; its parts carry no `transfer-syntax` in `Content-Type`.
With B and C in place:

- parse `transfer-syntax` from `Accept` (`*`, a UID, absent = Explicit VR LE
  per PS3.18);
- transcode with `transcode_dataset`; 406 when the requested syntax is not
  producible;
- add `transfer-syntax=<uid>` to each part's `Content-Type`.

Changing the absent-parameter default from "as stored" to Explicit VR LE
affects existing clients such as DICOM Browser and the gateway-to-gateway
relay. **Decide separately**; the relay would set `transfer-syntax=*` (A4).

## Verification

With DCMTK on a scratch instance (not the live `~/app/DICOMGateway` ones):

1. Test data: `dcmcjpeg +e1` (JPEG Lossless SV1), `dcmcjpeg +eb`
   (Baseline), `dcmcrle` (RLE) on a CT and an RT Dose series; STOW-RS the
   compressed and the original files into the archive backend.
2. C-GET, archive backend:
   - `getscu` (native) — every instance arrives; check the syntax with
     `dcmdump`.
   - `getscu +xs` — Phase A/B: native; Phase C with `.4.70` enabled: JPEG
     Lossless, pass-through and encoded; compare with `dcmdjpeg` + `dcmdump`
     pixel checksums.
3. C-MOVE to `storescp` accepting native only, then accepting JPEG Lossless
   only, with a mixed study — no failed sub-ops (A2 / A3 / B / C4).
4. DICOMweb backend against the real backends with
   `retrieve_transfer_syntax` unset and `"*"`: compare what arrives and the
   bytes transferred.
5. Performance tab shows `transcoded` / `transcode` time.

## Out of scope

- Lossy compression of lossless data, and any lossy-to-lossy recompression.
- Video syntaxes (MPEG-2/4, HEVC): pass-through when both sides agree (A1),
  never transcoded.
- DIMSE backend C-GET proposing compressed contexts to fetch as stored (it
  proposes native, so the PACS decompresses). Worth doing after B for
  bandwidth; not needed for correctness.
- JPEG 2000 encoding (no encoder in dicom-rs 0.10).
