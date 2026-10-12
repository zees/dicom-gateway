# Plan 36 — Rendered images: viewing pixel data in the archive browser

> *Status: written 2026-10-11, revised 2026-10-12 (rendering switchable in the web UI, Decision 10). **A1 and A2 built 2026-10-12**, uncommitted, verified live on a scratch instance with curl (see "Implementation notes"). A3 (the page) and Phase B are open. Phase B (WADO-RS `/rendered` on the DICOMweb frontend) is optional and may never be needed.*

## Motivation

The archive browser (plan 26) shows an instance as a tag dump, with pixel data summarised as a length. To check that a study arrived intact, that a transcode did not wreck the image, or that a patient correction landed on the right images, one wants to *see* the pixels.

A browser cannot show stored pixel data directly: it is 12/16-bit, signed or unsigned, rescaled, windowed, often JPEG Lossless, JPEG-LS or JPEG 2000. DICOMweb's answer is the **rendered** resource (PS3.18 §9.5 / §10.4.1.1.3): the server decodes, applies the Modality LUT and the VOI (window), and returns an 8-bit `image/jpeg` (mandatory), `image/png` or `image/gif`. Its query parameters are `window=center,width,function`, `viewport=w,h`, `quality=1..100` and `annotation`. `/thumbnail` (added 2019) is the same at a size the server picks. OHIF-style viewers do not use it (they decode `/frames` themselves), but a simple `<img>` viewer does.

The gateway has no renderer today: nothing decodes pixel data (plan 24 is unbuilt), and neither the frontend nor the browser listener has a `/rendered` route.

## What already exists

| Piece | Where | Use here |
|---|---|---|
| One frame's bytes without reading the file | `InstanceMeta::read_frames` ([part10_read.rs](../dicomweb/part10_read.rs)), plan 28 | Native frames are a slice; encapsulated frames are mapped to their fragments by the Basic or Extended Offset Table. A 2 GB multi-frame costs one frame's read |
| Every attribute up to the pixel data | `InstanceMeta::dataset` | Rows, Columns, Bits Allocated/Stored, Pixel Representation, Photometric Interpretation, Rescale, Window, Number of Frames |
| Instance lookup and blocking file work | `archive_browser::dump` | Same shape for the new handler |
| Frames from every backend | `Backend::frames` ([backend.rs](../backend.rs)) | Phase B only |
| `image` 0.25 | already compiled, via eframe | JPEG/PNG encoding; adding its `jpeg`/`png` features costs little |
| `dicom-pixeldata` 0.10 | in the registry, chosen by plan 24 (B1) | Decoding and display conversion |

`dicom-pixeldata` 0.10 provides what the rendering needs:

- `decode_pixel_data_frame(n)`: one frame, through the transfer syntax registry's codecs (`jpeg`: baseline, extended, lossless; `rle`; `openjp2`: JPEG 2000, Rust port of OpenJPEG; `charls`: JPEG-LS, C++).
- `to_dynamic_image_with_options(frame, &ConvertOptions)`, with
  - `ModalityLutOption::Default`: Rescale Slope/Intercept;
  - `VoiLutOption::Default`: the object's VOI LUT or first window, else min-max normalisation (RT Dose, objects without a window); `Custom(WindowLevel)` / `CustomWithFunction(..)` for a requested window;
  - `BitDepthOption::Force8Bit`.

## Decisions

| # | Topic | Decision |
|---|---|---|
| 1 | Where first | **The archive browser only** (Phase A), on its own listener, archive backend only. The frontend `/rendered` is Phase B |
| 2 | Shared renderer | A module `src/render/` that takes an `InstanceMeta` and a frame number and returns an encoded image. Both the browser and Phase B call it; plan 24's transcoder shares its decode limits (Decision 6) |
| 3 | Dependency | `dicom-pixeldata = { version = "0.10", default-features = false, features = ["image", "jpeg", "rle", "openjp2", "rayon"] }`: all pure Rust, so the uncompiled Windows build takes no C/C++ risk. JPEG-LS behind plan 24's opt-in `jpegls` cargo feature. Same feature set as plan 24 B1, so whichever plan lands first adds it |
| 4 | Output | `image/jpeg` by default; `image/png` when asked (`format=png` in the browser, `Accept` in Phase B). PNG is lossless and worth having for small RT/secondary-capture images and for comparing pixels |
| 5 | Decode one frame, not the instance | Build a small in-memory object from `InstanceMeta::dataset` with Number of Frames = 1 and Pixel Data = that frame's bytes (one fragment with an empty offset table when encapsulated), and decode frame 0. Never `open_file` the whole instance |
| 6 | Limits | Refuse a frame whose decoded size exceeds `max_decoded_bytes` (default 256 MiB per frame) with `413`; at most *cores* renders at once (a `Semaphore`), the rest wait; all work in `spawn_blocking` |
| 7 | Caching | No server-side cache. `Cache-Control: private, max-age=3600` and an `ETag` of SOP Instance UID + frame + parameters + file size; the browser's own cache makes paging back and forth free. Patient reconciliation (plan 32) rewrites headers, not pixels, so a stale image is still right |
| 8 | Not rendered | Presentation States, overlays (60xx), burned-in annotations, `annotation=`, ICC profiles. The viewer says so in one line |
| 9 | Plan 24 overlap | Plan 24 (transcoding) needs the same `dicom-pixeldata` dependency and the same decode-size and concurrency limits. Whichever plan is built first adds them; the other reuses them, so there is one set of codec features and one limit in the configuration |
| 10 | Switchable | **One switch** turns rendering off wherever it is served: `[render] enabled` (default `true`), a *Render images* checkbox in the web UI's General tab. It belongs to the renderer, not to a listener, so it sits beside the renderer's limit (`[render] max_decoded_bytes`, Decision 6) rather than under `[archive]`. Decoding is the most CPU- and memory-hungry request the gateway answers, so an operator may want it off on an exposed instance. Off: the browser's `/rendered` answers `404` (A2) and the frontend's rendered routes are not registered (Phase B). It applies on the restart that a configuration save triggers, like every other setting |

## Phase A — archive browser

### A1. Renderer module

`src/render/mod.rs`:

```rust
pub struct RenderRequest {
    pub frame: u32,                    // 1-based, as in DICOMweb
    pub window: Option<(f64, f64, VoiFunction)>,
    pub viewport: Option<(u32, u32)>,  // fit inside, keep aspect, never upscale
    pub format: ImageFormat,           // Jpeg { quality } | Png
}

pub struct ImageInfo {                 // for the page; serialised as JSON
    pub frames: u32,
    pub rows: u16,
    pub columns: u16,
    pub photometric: String,
    pub transfer_syntax: String,
    pub windows: Vec<(f64, f64, Option<String>)>,  // centre, width, explanation
    pub rescale: Option<(f64, f64, Option<String>)>, // slope, intercept, type (HU)
    pub renderable: Result<(), String>, // why not: no pixel data, codec missing, too big
}

pub fn info(meta: &InstanceMeta) -> ImageInfo;
pub fn render(meta: &InstanceMeta, req: &RenderRequest) -> Result<(Vec<u8>, &'static str)>;
```

`render`:

1. Reject frames out of range (`NotFound`, as `read_frames` does) and objects without Pixel Data. Float/Double Float Pixel Data is refused for now (rare outside parametric maps).
2. `read_frames(&[frame])` → the frame's bytes (concatenate its fragments for an encapsulated frame).
3. Check `rows × columns × samples × bits_allocated/8` against `max_decoded_bytes`.
4. Clone `meta.dataset`, set Number of Frames to 1, put the frame in as Pixel Data. Bulk elements are empty in `meta.dataset`: read back the ones rendering needs with `read_bulk` (VOI LUT Data, Modality LUT Data, Red/Green/Blue Palette Color LUT Data) when present.
5. `decode_pixel_data_frame(0)` → `to_dynamic_image_with_options(0, ..)` with the options above.
6. `viewport` → `DynamicImage::thumbnail` (or `resize` with `Triangle`).
7. Encode: JPEG at `quality` (default 90) from an `L8`/`Rgb8` buffer; PNG as is.

Errors name the transfer syntax and the codec's message (`cannot decode JPEG-LS Lossless (1.2.840.10008.1.2.4.80): the gateway is built without JPEG-LS`).

### A2. Browser routes

In [archive_browser/mod.rs](../archive_browser/mod.rs), beside `/api/instances/{sop}/dump`, in a new `archive_browser/image.rs`:

| Route | Answer |
|---|---|
| `GET /api/instances/{sop}/image` | `ImageInfo` as JSON; `404` when the instance is gone |
| `GET /api/instances/{sop}/rendered?frame=&window=c,w[,fn]&viewport=w,h&quality=&format=jpeg\|png` | The image; `400` on bad parameters, `404` frame/instance missing, `413` too big, `415` codec missing, `503` archive not open |

The parameter syntax is PS3.18's, so Phase B parses with the same function. Both go through the browser's loopback/Host guard like every other route, and are not recorded in the Performance tab (plan 26 rule).

**Switch (Decision 10).** `Config` gets a `render: RenderConfig` section with `enabled: bool` (`#[serde(default = "default_true")]`, so existing configurations keep rendering) and `max_decoded_bytes`. `enabled` is mirrored in `config_edit::draft::ConfigDraft` and round-tripped by the TOML writer; the section is left out of the file while it holds only defaults. In [admin/form.rs](../admin/form.rs) the General section gets:

```rust
boolean("render.enabled", "Render images", d.render.enabled,
    "decode pixel data to JPEG/PNG for viewing (archive browser, WADO-RS /rendered); off saves CPU and memory"),
```

plus the matching line in `apply`. `max_decoded_bytes` stays file-only. The browser's state carries the flag. When it is off:

- `/rendered` answers `404` with the text `image rendering is switched off ([render] enabled)`;
- `/image` still answers, with `renderable` set to that same error, so the page (A3) can show why there is no image instead of a broken one;
- the startup log names it, as `log_disabled_services` does for the service switches.

### A3. Page — deferred

How images are viewed in the browser (dialog, frames, windowing, thumbnails) is discussed once A1 and A2 work. Until then the endpoints are checked by opening their URLs directly, e.g. `http://127.0.0.1:<port>/api/instances/<sop>/rendered?window=40,400`.

### A tests

Unit tests in `render`, with objects built by the existing test helpers in `part10_read` (`image`, `native_pixels`, `encapsulated`, `write_file`):

- 16-bit signed native CT with rescale −1024 and window 40/400: pixel −1024 HU → 0, 40 HU → 128 ± 1, 240 HU → 255;
- MONOCHROME1 is inverted; no window → normalised; window override beats the stored one;
- 8-bit RGB and YBR_FULL_422 → RGB;
- JPEG baseline frame (encode one with `image`, wrap as fragments) decodes and matches within JPEG tolerance;
- multi-frame native and encapsulated: frame 3 of 5 is frame 3, by a distinct value per frame; frame 6 → `NotFound`;
- RLE and JPEG 2000 from a sample file if one is small enough to commit, otherwise `#[ignore]` with a path from an env var;
- an over-limit frame → `413` without allocating it (`max_decoded_bytes` set low in the test);
- no Pixel Data (an RT Structure Set) → `renderable` is an error, `render` → `NotFound`;
- route tests against a temporary archive: content type, `ETag`/`304`, `400` for `window=abc`;
- with `[render] enabled = false`: `/rendered` → `404` with the explanation, `/image` → `renderable` names the switch;
- form round-trip: the checkbox parses into the draft, saves as `[render] enabled = false`, and a configuration without the section loads as `true`.

## Phase B — WADO-RS `/rendered` and `/thumbnail` on the frontend (optional)

Only if outside clients (a simple web viewer, a reporting tool) should get rendered images from the gateway.

- Routes: `…/instances/{sop}/rendered`, `…/instances/{sop}/frames/{n}/rendered`, `…/instances/{sop}/thumbnail`, `…/frames/{n}/thumbnail`. Study and series level `/rendered` (multipart of every instance) are not offered: `404` with an explanation.
- Registered with `add_route` only when WADO-RS is enabled and `[render] enabled` is on (Decision 10); otherwise they answer like any other switched-off service. Classified by the perf middleware as WADO-RS; JWT scope as for frames.
- `Accept`: `image/jpeg` (default), `image/png`; `406` otherwise. `image/gif` and video types are not produced.
- Backend dispatch, a new `Backend::rendered`:
  - archive: `instance_meta` + `render` (Phase A code);
  - DICOMweb backend with `encoding = "json"`: relayed to the backend's `/rendered`, like `frames` (plan 28); if the backend answers `404`, `405`, `406` or `501` (no rendered resource), fall back to fetching its `/frames` and `/metadata` and rendering locally. The fallback is remembered per backend for the process lifetime, so a backend without `/rendered` is not asked again on every image;
  - DICOMweb binary and DIMSE backends: the retrieve cache (`cached_instance`), then `render`.
- Capabilities document lists the rendered resources.
- Tests: the archive path through the router; the relay against wiremock; DIMSE via the retrieve-cache test backend; `[render] enabled = false` → the routes are switched off while `/frames` still works; WADO-RS disabled → `/rendered` is off too.

## Phases

| Step | Content | Size |
|---|---|---|
| A1 | `render` module, dependency, limits, unit tests | ~400 lines + tests |
| A2 | Browser routes `/image`, `/rendered`; `[render] enabled` switch and its web UI checkbox | ~200 lines |
| A3 | Viewing in the page | deferred, to be discussed |
| B | Frontend routes, `Backend::rendered`, relay, capabilities | ~400 lines + tests |

A1 and A2 are one change; A3 follows after discussion; B is separate.

## Verification

- `cargo test`; `cargo clippy`.
- Live, on a scratch instance with the archive browser enabled: store a CT (native), an MR (JPEG Lossless), a CR/DX (MONOCHROME1), an ultrasound cine (multi-frame JPEG baseline, YBR), an RT Dose, an RT Structure Set; open each `/rendered` URL in a browser (no automated browser tests).
- Compare a few renders with DCMTK `dcm2img +Ww 40 400` (or `dcmj2pnm`) at the same window: visually identical; for PNG of native data, identical within ±1.
- Switch: untick *Render images* in the web UI's General tab, save; after the restart `/rendered` answers `404` with the explanation and `/image` says why. Tick it again and the image is back. (Phase B: the frontend's `/rendered` follows the same checkbox.) On Windows the save does not yet restart the service (plan 27), so restart it by hand there.
- Timing: render of a 512×512 CT slice, a 3000×3000 JPEG 2000, and frame 500 of a large multi-frame, logged at `debug`; the last must not read the whole file.

## Risks

- **`dicom-pixeldata` conversion gaps.** Palette Color, YBR_PARTIAL, signed data with a VOI LUT, unusual Bits Stored are where decoders differ. The tests above cover the common ones; others fail with a message rather than a wrong image where possible.
- **Bulk attributes stripped from `meta.dataset`.** If a LUT that the conversion needs is missed in A1 step 4, the result is silently wrong windowing, not an error. Test a VOI LUT Sequence object explicitly.
- **Memory.** A JPEG 2000 whole-slide or tomosynthesis frame decodes to hundreds of MB; Decision 6 bounds it, but the limit has to be checked before decoding, from Rows/Columns, not after.
- **Windows.** Pure-Rust codecs only, but the build is still uncompiled there; `rayon` inside `spawn_blocking` under the render semaphore must not oversubscribe the cores (set the semaphore to `cores / 2` if renders contend).

## Implementation notes (A1 + A2, 2026-10-12)

- **Files.** `src/render/` (`mod.rs` renderer, `convert.rs` samples → 8-bit image, `params.rs` PS3.18 parameters, `rle.rs`, `tests.rs`), `src/archive_browser/image.rs` (routes + route tests), `[render]` in `config.rs`, `RenderEdit` in `config_edit/draft.rs`, the checkbox in `admin/form.rs`, the startup warning in `main.rs`. Cargo: `dicom-pixeldata` (Decision 3's features), `image` with `jpeg`/`png`, and an opt-in `jpegls` feature (`dicom-pixeldata/charls`).
- **RLE decoded by the gateway.** `dicom-transfer-syntax-registry` 0.10's RLE decoder writes 8-bit single-sample frames one pixel to the right (first pixel 0, last lost) and labels YBR_FULL frames RGB without converting them. `render/rle.rs` decodes RLE to native data instead; the `rle` feature stays so the registry still reports RLE as decodable.
- **Done beside `dicom-pixeldata`.** Palette Color (it would show grey indices; segmented palettes are refused), 32-bit monochrome (RT Dose; it refuses Bits Allocated 32), native YBR_FULL_422 (expanded to YBR_FULL; single-frame only, since `read_frames` sizes a native 422 frame as 3 bytes a pixel). A frame with no window that is constant is shown black (white for MONOCHROME1) — the library's normalisation showed it white.
- **Per-frame functional groups** are cut to the rendered frame's item, so rescale and window are that frame's. LUT Data (VOI/Modality LUT items, palette data) read as bulk is put back before decoding.
- **`ImageInfo` JSON**: windows and rescale are objects (`{center, width, explanation}`, `{slope, intercept, kind}`), and `renderable` is a boolean with the reason beside it in `reason`.
- **Errors**: 400 bad parameter, 404 instance/frame/pixel data missing or switched off, 413 over `max_decoded_bytes`, 415 no decoder or image kind not rendered (float pixel data, YBR_PARTIAL native, 1-bit multi-frame…), 500 decode failure, 503 archive not open. `/image` errors are JSON `{error}`, like the dump.
- **Caching**: `ETag` = SHA-256 of SOP + file size + all parameters; `If-None-Match` answers 304 without rendering. The browser's `no-store` middleware now only fills in `Cache-Control` when the handler set none.
- **Renderer ownership**: the browser listener owns the `Renderer` (switch, limit, semaphore of *cores* permits). Phase B should move it into `GatewayState` so both listeners share one semaphore.
- **Verified**: unit tests as listed under "A tests" (JPEG 2000 only through the `#[ignore]` sample test: `RENDER_SAMPLES=a.dcm:b.dcm [RENDER_OUT=dir] [RENDER_MIDDLE=1] cargo test -- --ignored samples`). Sample run over one file per SOP class in the local archives (all native): CT, MR, RT Image, RT Dose (32-bit, 291 frames), PET, Segmentation (fractional, 33 frames, 1482×1475) render correctly; objects without pixel data and a float Parametric Map are refused with their reason. 512×512 CT slice ≈ 6–10 ms, the 2.2 MP segmentation frame ≈ 70 ms (release build). Live on a scratch instance: 200/304/400/421, and `[render] enabled = false` → `/rendered` 404 with the explanation, `/image` gives the reason, startup log warns. Not yet tried: JPEG Lossless / JPEG 2000 / JPEG-LS files, DCMTK comparison, the web UI checkbox in a browser, Windows.

## Resolved (2026-10-11)

- Phase B fallback: yes, render locally when a JSON-encoding DICOMweb backend has no `/rendered` (see Phase B).
- Viewing in the page, thumbnails included: discussed after A1 and A2 are built (A3).
