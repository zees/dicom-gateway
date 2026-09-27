# Plan 30 — DICOMweb → DICOMweb: encoding translation

> *Status: plan written 2026-09-27, nothing built.*

## Motivation

ADR-16 refuses `frontend.mode = "dicom_web"` with `backend.mode =
"dicom_web"`. Its reason was that no protocol translation would take place, so
the combination would only be a partial reverse proxy.

Plan 28 changes this. DICOMweb now has two instance encodings:

- **binary:** `multipart/related; type="application/dicom"` (Part-10);
- **JSON:** `application/dicom+json` `/metadata`, plus bulk data and frames,
  and JSON STOW-RS.

Servers and clients do not all support both. Some viewers use only
`/metadata` + frames (OHIF). Some archives and older clients use only Part-10.
A gateway whose frontend and backend use different encodings translates
between them, which is a real protocol translation:

| Client speaks | Server speaks | Gateway does |
|---|---|---|
| binary (WADO-RS retrieve, binary STOW) | JSON only | retrieve via `/metadata` + bulk data → Part-10; binary STOW → JSON STOW |
| JSON (`/metadata`, frames, JSON STOW) | binary only | `/metadata`, bulk data and frames from a retrieved Part-10 copy; JSON STOW → Part-10 → binary STOW |

ADR-16 is superseded by a new ADR (ADR-20) that allows the mode.

## What already exists (plan 28)

- `[dicomweb] encoding = "json"`: retrieve through `/metadata` + bulk data,
  converted to Part-10 (`WadoClient::retrieve_json`), and store through JSON
  STOW-RS (`StowClient::store_instance_json`).
- `[frontend.dicomweb] encoding = both | binary | json`: what the frontend
  offers.
- The frontend converts JSON STOW to Part-10 before it calls the backend.
- `Backend::DicomWeb` implements `metadata`, `bulkdata`, `frames` and
  `relay_bulkdata` as a pass-through with `BulkDataURI` rewriting to
  `{mount}/bulkdata-relay/…` (plan 28 Phase 3). It is built and wiremock-tested
  but has never been reachable.
- The DIMSE backend's retrieve cache (`src/backend/retrieve_cache.rs`) serves
  `/metadata`, bulk data and frames from Part-10 files it retrieved.

The binary-client ↔ JSON-server direction is therefore already complete
inside the backend. The missing parts are the startup refusal, and the
JSON-client ↔ binary-server direction: pass-through `/metadata` assumes that
the backend offers it.

## Decisions

| # | Decision | Choice |
|---|---|---|
| 1 | Which combinations are allowed | **All** of `[frontend.dicomweb] encoding` × `[dicomweb] encoding`. The combinations without translation (binary/binary, json/json) are allowed too. They add no code, and they still give the gateway's auth, mTLS, service switches and observation. An `info!` at startup names the combination and whether it translates |
| 2 | `/metadata`, bulk data, frames with `[dicomweb] encoding = "json"` | Pass-through with URI rewriting, as built in plan 28 Phase 3 |
| 3 | The same with `[dicomweb] encoding = "binary"` | Served from the **retrieve cache**, filled by a binary WADO-RS retrieve. Same mechanism, limits and token fingerprint rule as the DIMSE backend (plan 28 Decisions 5 and 6) |
| 4 | Cache configuration | The four `retrieve_cache*` keys move into a shared struct that is flattened into both `[dimse_client]` and `[dicomweb]`. Key names and defaults stay the same |
| 5 | When the DICOMweb backend builds a cache | Only when the frontend is `dicom_web`, the frontend offers JSON (`encoding` ≠ `binary`), the backend is `encoding = "binary"`, and `retrieve_cache = true`. Otherwise no cache and no cache directory |
| 6 | Authentication | Unchanged from the other proxy backends: the frontend does not enforce auth (`with_enforce_auth(false)`). It relays the client's bearer token, or the injected backend token (plan 17), to the backend |
| 7 | Loop guard | `validate` refuses a `[dicomweb] base_url` that points at this gateway's own DICOMweb listener (same host, loopback or a local address, same port, and a path under the mount), or that starts with `[frontend.dicomweb] public_url` |
| 8 | `mode = "both"` and `[fhir]` | Unchanged: they still require the archive |
| 9 | Transfer syntax | No transcoding. A Part-10 file built from JSON uses the syntax its bulk parts imply. Frames are delivered as stored. Plan 24 covers transcoding |

## Phase 1 — allow the mode

1. `src/config.rs` `validate`, `FrontendMode::DicomWeb` arm: require
   `[dicomweb]` when `backend.mode = "dicom_web"`, and `[dimse_client]` only for
   `backend.mode = "dimse"`. The error message "requires a [dimse_client]
   section" currently fires for a DICOMweb backend. Add the loop guard
   (Decision 7).
2. `src/main.rs`: factor the `BackendMode::DicomWeb` arm of
   `build_scp_backend` into `build_dicomweb_backend(config, instance_dir,
   with_cache: bool)`. Use it in both the SCP path and the DICOMweb frontend
   path, replacing the `"not supported with the DICOMWeb HTTP frontend"`
   error.
3. Log the combination at startup (Decision 1): for example `Frontend encoding
   both, backend encoding json: binary clients are translated`.
4. `/capabilities` and OPTIONS: advertise `/metadata`, bulk data and frames
   only when the backend can serve them. With `encoding = "json"` they are
   always available. With `encoding = "binary"` they need the cache (Phase 2).
   Otherwise the routes answer 501 as they do for a DIMSE backend without a
   cache, with a message that names `[dicomweb] retrieve_cache`.
5. `with_disabled_services` / `dicomweb_allows`: both switch sets apply. A
   service is available when neither the frontend nor the backend disables
   it. Check that the existing layering already gives this, and add a test.

**Tests:**

- Config: `dicom_web` + `dicom_web` validates with `[dicomweb]` and without
  `[dimse_client]`. The loop guard refuses self-pointing URLs and accepts
  another port on the same host.
- Handler tests with a wiremock backend:
  - binary WADO-RS retrieve through a JSON backend (`/metadata` + bulk data
    requested at the backend, and Part-10 multipart returned to the client);
  - binary STOW through a JSON backend (JSON STOW at the backend);
  - JSON STOW through a binary backend (binary STOW at the backend);
  - QIDO passes through unchanged, including `includefield`, and so do the
    token and the injected token.

## Phase 2 — JSON clients in front of a binary-only server

1. Move `retrieve_cache`, `retrieve_cache_max_bytes`,
   `retrieve_cache_idle_secs` and `retrieve_cache_max_age_secs` into
   `RetrieveCacheConfig`, flattened (`#[serde(flatten)]`) into
   `DimseClientConfig` and `DicomWebConfig`. `CacheLimits::of` takes the
   shared struct. Existing configs parse unchanged.
2. `Backend::DicomWeb` gets `cache: Option<Arc<RetrieveCache>>`, built under
   Decision 5 in `{instance_dir}/retrieve-cache/`. The directory is wiped at
   startup and shutdown, as for DIMSE.
3. `Backend::metadata` / `bulkdata` / `frames`, `DicomWeb` arm:
   - `encoding = "json"` → pass-through (unchanged);
   - `encoding = "binary"` with a cache → the same calls as the `Dimse` arm
     (`cache.metadata(…, retrieve)`, `cache.instance(…, retrieve)`), where
     `retrieve` is the DICOMweb backend's own `retrieve`. The parallel
     instance-level GETs above `parallel_retrieve_threshold` apply;
   - `encoding = "binary"` without a cache → `ServiceDisabled` (501).
   Factor the shared cache calls out of the `Dimse` arm instead of copying
   them.
4. Frames from a binary backend: the WADO-RS frames resource is a separate
   PS3.18 resource, and some binary-only servers offer it. For the first
   version, frames come from the cache only. A backend that offers frames
   natively saves a full-instance retrieve per frame request only when
   `/metadata` was not asked first, and viewers always ask `/metadata`
   first. Revisit if measurements show otherwise.
5. `RetrieveOptions::from_cache`: WADO-RS instance retrieve of a complete
   cached scope is served from the cache, as for DIMSE.
6. Performance tab: cache hits, misses and size, already shown for DIMSE,
   appear for the DICOMweb backend too. The DTO is keyed by backend, not by
   `dimse_client`.
7. Web config editor (`src/config_edit/draft.rs`, `src/admin/form.rs`): the
   four cache fields under the DICOMweb backend section. Show them only when
   the backend encoding is `binary`.

**Tests:** the plan 28 Phase 4 cache tests, run against a test DICOMweb
backend that counts retrieves:

- `/metadata` then 50 frame requests → one retrieve;
- a second token → a second retrieve;
- `encoding = "json"` never touches the cache;
- no cache → 501 with the message.

## Phase 3 — documentation

- `architecture/arc42/09_architecture_decisions.md`: ADR-16 status becomes
  "Superseded by ADR-20". Add **ADR-20: DICOMweb → DICOMweb for encoding
  translation**, with context (plan 28 encodings), decision (Decisions 1, 3, 7
  above) and consequences:
  - plan 28 Phase 3 becomes reachable;
  - the retrieve cache now serves two backends;
  - a same-encoding configuration is a plain proxy, allowed on purpose.
- `03_context_and_scope.md`: the combination table gets ✓ for DICOMweb HTTP ×
  DICOMweb, and the paragraph below it is rewritten.
- `05_building_block_view.md` and `08_crosscutting_concepts.md`: the retrieve
  cache is shared, and the encoding matrix is explained.
- `doc/manual/02_concepts.md` and `03_configuration_reference.md`: the new
  combination; `[dicomweb] retrieve_cache*`; an example config for each
  translation direction.
- `doc/dcs/05_1_service_mapping.md` / `05_3_dicomweb_services.md`: the
  DICOMweb → DICOMweb mapping per service and encoding.
- `doc/stride`: a new data flow. `/bulkdata-relay` is internet-facing
  wherever the frontend is. Its host is fixed by `base_url` (no SSRF), but
  every request is authorised only by the backend. The retrieve cache holds
  PHI on disk for the DICOMweb backend as well.
- `src/doc/plan-28-dicom-json.md` implementation notes: Phase 3 is reachable
  and verification step 4 can be run.

## Verification

On scratch instances, not the live `~/app/DICOMGateway` ones. A second
gateway instance with an archive is the backend server. Its
`[frontend.dicomweb] encoding` simulates a single-encoding server.

1. **Binary client → JSON-only server.** Server gateway: archive,
   `encoding = "json"`. Relay gateway: `dicom_web` → `dicom_web`, backend
   `encoding = "json"`, frontend `encoding = "binary"`.
   - Binary STOW a CT, an RT Struct and a JPEG-LS study through the relay.
   - Retrieve them binary through the relay and compare them with `dcmdump`
     against the originals (DS formatting aside).
   - The server's HTTP requests view shows only JSON requests.
2. **JSON client → binary-only server.** Server gateway: archive,
   `encoding = "binary"`. Relay gateway: backend `encoding = "binary"`,
   frontend `encoding = "json"`.
   - `/metadata` of a series matches `dcm2json` of the originals.
   - Frames equal the stored fragments.
   - The Performance tab shows one retrieve per series, then cache hits.
   - JSON STOW through the relay arrives at the server as Part-10.
3. **OHIF** against the relay in setup 2 (CORS on the relay only): CT and RT
   load, and no browser request reaches the server directly.
4. **Plan 28 step 4:** Orthanc with the DICOMweb plugin behind a relay with
   backend `encoding = "json"`. `/metadata` passes through, and the
   `BulkDataURI`s point at `/bulkdata-relay` on the relay.
5. **Loop guard:** a relay whose `base_url` is its own listener refuses to
   start with a clear message.
6. **Auth:** a server with `[auth]` and a JWT. The relay relays the token,
   and a wrong token gives the server's 401/403 at the client.

## Out of scope

- Transcoding (plan 24).
- XML (`application/dicom+xml`).
- Rewriting QIDO `RetrieveURL` / `RetrieveURI` attributes in QIDO results to
  point at the gateway. Check in verification whether any client follows
  them. If one does, plan it separately.
- `mode = "both"` with a non-archive backend.
- SEND-RS to a DICOMweb backend through this mode. It uses the existing push
  pipeline and is not changed.
