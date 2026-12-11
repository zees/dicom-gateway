# Plan 49 — Accept RLE Lossless on the C-STORE SCP, binary SEGs included

> *Status: written 2026-12-11; Phases 1–4 built 2026-12-11. A carve-out of
> plan 24 (transfer syntaxes and transcoding), limited to RLE Lossless: what
> the reported issue needs and nothing more. Decision 3 taken as recommended
> (RLE only). Decision 4 is moot: Phase 4 shipped with the rest, so there is
> no C-GET gap. Still to do: the check against a real SEG from the failed run
> (Phase 3 step 2) and the manual Verification steps. Decision 1 was revised:
> RLE is accepted by default, so `dm_proxy.toml` (Phase 2 step 6) needs no
> change.*
>
> *Deviations: the TUI has no SOP Classes view, so the refusal reason shows in
> the admin page only. Rendering unpacks 1-bit frames to one byte a pixel
> before handing them to dicom-pixeldata, which cannot convert 1-bit frames
> ("Frame #0 is out of range"). The transcoding size bound is process-wide,
> set at startup from `[render] max_decoded_bytes`, so the callers of
> `transcode_dataset` did not change.*

## Motivation

DICOM Browser's "trans-move" copied local files to the `DM_PROXY` instance
(archive backend, port 11116). 170 associations came back with an
A-ASSOCIATE-AC that accepted no presentation context. Each one proposed one
context: Segmentation Storage (`1.2.840.10008.5.1.4.1.1.66.4`) with RLE
Lossless (`1.2.840.10008.1.2.5`) and nothing else. The objects are BINARY
SEGs (Bits Allocated 1, one RLE segment per frame). The client then aborted
each association.

### Root cause

- The SCP accepts two transfer syntaxes, hard-coded: Explicit and Implicit VR
  LE (`dimse/scp/handler.rs:140-141`). No configuration setting reaches that list.
- Segmentation Storage is in `STORAGE_SOP_CLASSES` (`dimse/mod.rs:132`), so
  the abstract syntax passes. dicom-ul 0.10.0 then finds no proposed syntax on
  the list and answers result **4, transfer syntaxes not supported**.
- The logs don't show it. A rejected context is logged at `debug`
  (`handler.rs:364-365`), and the SOP Classes tab records only result 3
  (`handler.rs:359-363`). At `info`, all that appears is "Association
  established" followed by "Association aborted by peer".

### What already works with RLE

| Path | Today |
|---|---|
| STOW-RS into the archive | Stored as received, RLE included |
| Archive ingest | Bytes written as received, transfer syntax indexed; no pixel decoding (`archive/ingest.rs`) |
| WADO-RS | Served as stored (`image/dicom-rle` for frames) |
| C-MOVE / push / DIMSE backend sending | Proposes the stored syntax first, then Explicit and Implicit, in one context (`dimse/scu/client.rs:72`). Passes through if the destination accepts RLE; otherwise **fails**, because `transcode_dataset` refuses to decompress (`dimse/scp/pdu.rs:332-346`) |
| C-GET from the gateway | **Fails.** The SCP accepts only native syntaxes for the sub-operation contexts |
| Rendering | Uses the gateway's own decoder (`render/rle.rs`), not dicom-rs. 8/16 bit works; **1 bit fails**: `bytes_per_sample = bits_allocated / 8` is 0 (`render/mod.rs:441`), so `rle::decode` refuses the frame |

dicom-rs 0.10's RLE decoder handles only Bits Allocated 8 and 16, so plan 24
Phase B (decoding through `dicom-pixeldata`) would not cover these SEGs
either. This plan uses the gateway's own decoder everywhere instead.

### Workaround until this ships

Send the SEGs by STOW-RS to `DM_PROXY`'s DICOMweb frontend (`mode = "both"`,
port 8082). They are stored as RLE today. They can't be rendered or sent to a
native-only destination until Phase 3 lands.

## Decisions

| # | Question | Recommendation |
|---|---|---|
| 1 | Default behaviour | ~~Unchanged; opt-in per instance.~~ **Revised 2026-12-11:** every allowed compressed syntax is accepted by default (the setting defaults to the allowed list, RLE for now), so each syntax added later is on without a config change. `compressed_transfer_syntaxes = []` restores native-only negotiation. RLE is the first of several syntaxes to support; peers such as the local DICOMProxy accept many more |
| 2 | Setting name | `[frontend.scp] compressed_transfer_syntaxes`, the name plan 24 §C3 uses, so plan 24 later extends it instead of renaming it |
| 3 | **open** — Syntaxes allowed in the list | RLE Lossless only. Anything else is refused at load with a pointer to plan 24. JPEG Lossless joins once plan 24 can decode and encode it |
| 4 | **open** — C-GET regression while no encoder exists | Accept it for opt-in instances and document it (see Risks). Phase 4 removes it. The alternative, refusing the setting until Phase 4 ships, leaves `DM_PROXY` without a fix for longer |
| 5 | Shared decoder | Move `render/rle.rs` to `src/codec/rle.rs`, used by rendering and by `transcode_dataset`. It is the one place that knows RLE, 1 bit included |
| 6 | Lossy syntaxes | Out of scope; never accepted by this plan (plan 24, Decision 2) |

## Phase 1 — make rejected contexts visible (no behaviour change)

Ships first and on its own; it would have made this issue obvious from the log.

1. In the loop at `handler.rs:344-367`:
   - log each rejected context at `info`, with peer, calling AE, context id,
     abstract syntax and reason (`abstract_syntax_not_supported` /
     `transfer_syntaxes_not_supported`);
   - when **no** context was accepted, log one `warn` line for the
     association: calling AE, number of contexts proposed, and for result 4 the
     syntaxes the SCP accepts ("accepts Explicit VR LE, Implicit VR LE[, …]").
2. dicom-ul's `NegotiatedOptions` doesn't keep the syntaxes the peer proposed
   (a rejected context carries the placeholder `1.2.840.10008.1.2`), so the
   log can't name them. Note this in the code comment; adding it needs a
   dicom-ul change, which is out of scope here.
3. SOP Classes tab: `SopClassState::record_refused` (`tui/sop_classes.rs:56`)
   gains a reason, and result 4 is recorded too. The tab, the admin page
   (`admin/assets/index.html`) and the TUI show the reason per row. For result
   4 the hint says "transfer syntax not accepted; see
   `compressed_transfer_syntaxes`", not "copy into `extra_sop_classes`".

### Phase 1 tests

- Extend the existing negotiation tests in `handler.rs` (`config_accepting`):
  a context proposing only RLE for a listed class is rejected with result 4
  and recorded with that reason; a context for an unlisted class still records
  result 3.

## Phase 2 — opt-in RLE acceptance on the SCP (fixes the reported issue)

1. **Config** (`config.rs`, `ScpConfig`): `compressed_transfer_syntaxes:
   Vec<String>`, default empty. Validation next to the `extra_sop_classes`
   check (`config.rs:2335`): a valid UID, and in the allowed set of Decision 3;
   otherwise the config is rejected with the offending UID.
2. **Negotiation** (`handler.rs:136-142`): after Explicit and Implicit, add one
   `.with_transfer_syntax(uid)` per entry. dicom-ul picks the first proposed
   syntax in the **requestor's** order that is on the list, so an SCU that
   proposes `[RLE, Explicit]` in one context gets RLE.
3. **Receive path**: no change expected. C-STORE stores bytes with the
   negotiated syntax. Check that nothing between `cstore.rs` and the archive
   decodes the dataset in a way that trips over encapsulated pixel data:
   `instance_ids` / `audit_ids` read the header only; Rhai pipelines decode the
   whole dataset and must re-encode RLE fragments unchanged.
4. **Editors**: `config_edit/draft.rs` (`ScpEdit`, `set_uid_list`) and the
   admin form (`admin/form.rs`, next to `scp.extra_sop_classes`).
5. **Docs**: commented entry in `config.toml`; `doc/manual/03_configuration_reference.md`;
   DCS `07_network_communication.md` (SCP context table: "plus the configured
   compressed syntaxes") and `05_2_dimse_services.md` §5.2.5.1.1.
6. **Deployment**: set `compressed_transfer_syntaxes = ["1.2.840.10008.1.2.5"]`
   in `dm_proxy.toml`.

### Phase 2 tests

- SCP with RLE configured: a C-STORE association proposing `[RLE]` for SEG is
  accepted with RLE; the stored file's meta and index carry `1.2.840.10008.1.2.5`;
  a C-STORE of a hand-built RLE dataset round-trips byte for byte through
  WADO-RS.
- With the setting empty, the same proposal is still rejected with result 4
  (regression guard for Decision 1).
- Config validation refuses a JPEG UID, a lossy UID and a malformed UID.
- A pipeline AE passes an RLE instance through unchanged.

## Phase 3 — one RLE decoder, 1 bit included, used for transcoding

1. **Move** `render/rle.rs` to `src/codec/rle.rs`; `render` imports it.
2. **1-bit frames.** For Bits Allocated 1 the frame has one segment, and its
   decoded length is `ceil(rows × columns / 8)` bytes, bit-packed in native
   order (first pixel in the least significant bit). `decode` takes the
   geometry and handles 1 bit as one byte plane of that length, instead of
   `bits_allocated / 8` bytes per sample. **Verify** the segment layout and
   padding against PS3.5 §8.2.2 and Annex G with one of the real SEGs from the
   failed run before writing the code. The file stays local, named by SOP
   Instance UID only, never checked in.
3. **Rendering**: `render/mod.rs:439-444` passes Bits Allocated through to the
   decoder. The native path already accepts 1 bit (`check`, `mod.rs:377`) and
   computes the expected frame size with `div_ceil(8)` (`mod.rs:520`).
4. **`transcode_dataset`** (`pdu.rs:332`): when `from` is RLE, `to` is native
   and Pixel Data is present, decode instead of refusing:
   - frames come one fragment each (PS3.5 A.4.2); decode each with
     `codec::rle`;
   - **multi-frame 1 bit:** native pixel data packs frames back to back with no
     padding between them (PS3.5 §8.1.1), so a frame boundary can fall inside a
     byte. Concatenate at the bit level, not the byte level. Getting this wrong
     shifts every frame after the first when `rows × columns` is not a multiple
     of 8;
   - pad the result to an even length; Pixel Data VR is OB for Bits Allocated
     ≤ 8, OW above;
   - for 3 samples the decoder outputs Planar Configuration 0; set it;
   - Photometric Interpretation stays as stored; Lossy Image Compression is
     not touched (RLE is lossless);
   - refuse above `max_decoded_bytes`, as rendering does, so a crafted header
     can't allocate without bound.
   Every other compressed pair stays refused, as today.
5. Callers don't change: C-GET (`cget.rs:343`), push (`push.rs:843, 973`) and
   the DIMSE backend (`backend/dimse.rs:633, 1694`) already call
   `transcode_dataset` and fail only the sub-operation on error.

### What Phase 3 fixes

RLE instances in the archive, 1-bit SEGs included, render; C-MOVE
destinations that accept only native syntaxes receive them; C-GET clients get
them in Explicit or Implicit VR LE.

### Phase 3 tests

Fixtures built in the test, as the existing ones are:

- 1-bit single frame, `rows × columns` a multiple of 8 and not (e.g. 5 × 3),
  decoded bit-exact against the native packing.
- 1-bit multi-frame with a non-byte-aligned frame size: transcoded to Explicit,
  each frame read back bit-exact (guards the bit-level concatenation).
- 8-bit and 16-bit mono, 8-bit RGB: transcoded output equals the native
  original (keeps the existing `render/rle.rs` tests passing after the move).
- Render of a 1-bit RLE SEG frame produces an image instead of "bad RLE frame".
- `push` test destination accepting only Implicit receives an RLE-stored SEG
  (extend `an_implicit_only_destination_gets_the_instance_transcoded`).

## Phase 4 — RLE encoder (closes the C-GET gap; optional)

Needed only to keep plan 24's rule, "the SCP accepts a syntax only if it can
deliver every stored instance in it". Until then an opt-in instance has this
gap: a C-GET client that proposes `[RLE, Explicit]` in one context gets RLE,
and every instance stored native then fails its sub-operation.

1. `codec::rle::encode`: PackBits per byte plane (PS3.5 Annex G), 1/8/16 bit,
   1 or 3 samples, one fragment per frame, Basic Offset Table filled. For
   1 bit, split the native bit stream into per-frame byte-aligned planes, the
   reverse of Phase 3.
2. `transcode_dataset`: native → RLE uses it.
3. Optional C-GET refinement: `find_presentation_context` (`cget.rs:294`) is
   replaced by plan 24's `pick_context` only if plan 24 Phase A lands first.
   Otherwise leave it.

### Phase 4 tests

- Round trip native → RLE → native, bit-exact, for each geometry of Phase 3.
- Interop: `dcmdrle` decodes the output identically (manual, see Verification).
- C-GET with `[RLE, Explicit]` against an Explicit-stored CT succeeds.

## Risks

- **The SCU's order decides what is stored.** With RLE configured, a modality
  that proposes RLE first sends compressed data where today it sends native.
  That is harmless for storage. Without Phase 3 it breaks native-only
  destinations; without Phase 4 it breaks C-GET clients that prefer RLE.
  Mitigation: opt-in, documented, Phase 3 before wider use.
- **1-bit layout.** Getting the RLE segment layout or the multi-frame bit
  packing wrong corrupts segmentations silently, and a wrong mask is a
  clinical risk in RT. The bit-exact tests and the check against a real SEG in
  Phase 3 are not optional.
- **Memory.** Decoding holds a whole instance in memory; large multi-frame
  SEGs are bounded by `max_decoded_bytes`.
- **Plan 24 overlap.** Plan 24 Phase B must use `codec::rle` for RLE instead of
  dicom-pixeldata's decoder; amend plan 24 §B2 when this plan is accepted.

## Verification

On a scratch instance, not the live ones under `C:\tools\DICOMGateway`:

1. With `compressed_transfer_syntaxes` empty: DICOM Browser trans-move of the
   SEG series → result 4, now visible in the log (Phase 1) and in the SOP
   Classes tab.
2. With RLE configured: the same trans-move → all associations accepted, every
   SEG stored, `dcmdump` of the stored files shows RLE.
3. Archive browser and WADO-RS rendered: SEG frames render (Phase 3); compare
   with DICOM Browser's own display.
4. C-MOVE to `storescp` accepting native only → every SEG arrives; `dcmdump`
   and a pixel checksum of `dcmdrle` output match the gateway's.
5. `getscu` (native) → SEGs arrive uncompressed. `getscu` proposing RLE first
   → RLE pass-through; with Phase 4, native-stored instances arrive RLE-encoded.

## Out of scope

- Other compressed syntaxes (JPEG, JPEG-LS, JPEG 2000): plan 24.
- Logging the syntaxes a peer proposed (needs dicom-ul to keep them).
- WADO-RS `transfer-syntax` negotiation (plan 24 Phase D).
