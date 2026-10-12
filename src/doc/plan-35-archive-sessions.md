# Plan 35 — Archive sessions: temporary, isolated archives per application

> *Status: written 2026-10-09, nothing built. Revised the same day: the session id is a UUID v4, which the client may choose; a session can be created with `PUT`, or implicitly by the first STOW-RS into it. The "Proposed" decisions are still to be confirmed.*

## Motivation

Several applications (a viewer, an AI app, a planning tool) want fast local access to a set of studies for the duration of one task, and nothing afterwards:

- an application, or an orchestrator acting for it, opens a **session**, fills it with data, works on it, and ends it;
- data stored in a session is visible **only within that session**: not to other sessions and not to the gateway's normal archive;
- the same study can be in several sessions at once, independently (one session may change it, for example a patient correction or a pipeline, without affecting another);
- when the session ends, explicitly or by timeout, **its data is removed**.

DICOM has no such concept: PS3.18 has no sessions, and DIMSE addresses only AE titles. So this is a gateway extension, like `/changes` (plan 16) and the DICOMweb DELETE.

The archive cannot do it today. `sop_instance_uid` is the primary key of `instances` ([schema.rs](../archive/schema.rs)), files are laid out as `<Study>/<Series>/<SOP>.dcm`, and every query sees the whole store, so one instance exists once, for everyone.

Normal traffic must not be affected: requests to the usual mount path and AE title run exactly as before.

## Precedents

| Product | What it does | Taken from it |
|---|---|---|
| Google Cloud Healthcare API | DICOM stores created and deleted over REST, each with its own DICOMweb path | Lifecycle over a control API; a store per session |
| Azure DICOM service, data partitions | `/partitions/{name}/studies/...`; the same UID may exist in several partitions | The session in the URL path |
| MONAI Deploy Informatics Gateway | Groups what arrives per called AE title / DICOMweb route into payloads, closes them by timeout, cleans up after the workflow | A called AE title per session; timeouts |
| Kheops | Albums exposed as a DICOMweb endpoint behind a capability link | A URL that is itself the scope |
| dcm4chee-arc | DICOMweb base path per archive AE (`/aets/{AET}/rs`); study expiration dates with a deleting scheduler | Expiry-driven deletion |

## Decisions (2026-10-09)

| Topic | Decision |
|---|---|
| Storage | **One `ArchiveStore` per session**, in `<sessions_dir>/<id>/` with its own SQLite file. No schema change; every archive feature (QIDO, WADO, `/changes`, delete, patient operations) works unchanged inside a session; deleting a session removes a directory. Duplicate copies across sessions are accepted |
| Control plane | **HTTP only**, non-standard endpoints under the DICOMweb mount: `{mount}/sessions` (`{mount}` is `[frontend.dicomweb] path`, e.g. `/dicomweb`) |
| Session id | **A UUID v4** in hyphenated form (36 characters), either case, kept in lower case. Anything else is refused with `400`: other UUID versions (v1 is time-based, the nil UUID is not random), the braced, URN and unhyphenated forms. The id never enters a dataset, so it need not be a DICOM UID; if one is ever needed, `2.25.<UUID as decimal>` (PS3.5 B.2) is lossless |
| Creation | Three ways: `POST {mount}/sessions` (the gateway picks the id), `PUT {mount}/sessions/{uuid}` (the client picks it, idempotent), and **implicitly by the first STOW-RS** to `{mount}/sessions/{uuid}/studies[/{study}]`, so a client can start a session and push a study in one request. Only STOW-RS creates; every other request to an unknown id is `404`, so a mistyped id shows on the read side |
| Data plane, DICOMweb | **Path prefix**: `{mount}/sessions/{id}/studies/...`. Every DICOMweb client takes a configurable base URL, so clients need no changes |
| Data plane, DIMSE | **Called AE title per session**, generated at creation, routed like pipelines (plan 33). C-FIND, C-GET, C-MOVE and C-STORE to that AE title act on the session's store |
| Lifetime | Ended by `DELETE`, after `idle_timeout` without a request, or at `max_age`, whichever comes first |
| Backend | **`backend.mode = "archive"` only** in this plan. Filling a session from an upstream PACS is phase 5 (see "Prefetch") |
| Normal archive | Unchanged and still the default; sessions are an add-on |

Proposed, to be confirmed:

| Topic | Proposal |
|---|---|
| Implicit creation | Off by default (`implicit_create`). Allowed only with `[auth]`: the client chooses the id, so the gateway cannot rely on it being secret, and the owner check protects the session instead. With auth off, only `POST` creates sessions, and its random id is the capability, as in Kheops |
| Sessions per client | `max_sessions_per_client`, so one client cannot occupy all slots with random UUIDs |
| Session AE title | Assigned by the gateway, never by the client: `S` + the first 10 hex digits of the id, after an optional prefix; checked against the SCP's own AE title and the pipeline AE titles; at most 16 characters. Implicit creation over DIMSE is not offered: an unknown called AE title opening a session would let a misconfigured sender fill sessions silently |
| Access with auth on | The client that created the session (the `sub` of its token, i.e. its AE title) and admins. Further clients by `shared_with` at creation. A token for the session itself (`sid` claim) is deferred |
| FHIR | Not served within sessions |
| Pipelines | Not run on session AE titles in this plan |

## Configuration

```toml
[archive.sessions]
enabled        = true
dir            = "/var/lib/dicom-gateway/sessions"   # default: <archive.dir>/../sessions
ae_prefix      = ""          # optional, shortens the random part of the AE title
max_sessions   = 50
max_sessions_per_client = 10
implicit_create = false      # the first STOW-RS to an unknown session id creates it
default_idle   = "30m"
default_max_age = "8h"
max_max_age    = "24h"       # a request may not ask for more
max_bytes      = "20GiB"     # per session; a request may ask for less
total_bytes    = "200GiB"    # all sessions together
```

`validate` refuses: sessions without the archive backend; `implicit_create` without `[auth]`; `dir` equal to or inside `archive.dir`; `default_max_age` > `max_max_age`; a size or duration that does not parse; an `ae_prefix` longer than 4 characters or with characters not allowed in an AE title.

## Wire contract

All under `{mount}/sessions`, with the same TLS, auth, CORS and request log as the DICOMweb routes.

```
POST   {mount}/sessions
       {"label": "...", "idle_timeout": "30m", "max_age": "4h", "max_bytes": "5GiB",
        "shared_with": ["VIEWER1"]}                         all optional
  201  {"id", "label", "owner", "ae_title", "dicomweb_url", "created_at",
        "expires_at", "idle_timeout", "max_bytes"}
  400  out of range;  503  max_sessions or total_bytes reached

PUT    {mount}/sessions/{uuid}             same body as POST
  201  created, as for POST
  200  the caller's session already exists: returned unchanged (the body is not applied)
  400  not a UUID v4;  404  the session belongs to another client;  503  as for POST

POST   {mount}/sessions/{uuid}/studies[/{study}]    STOW-RS
       an unknown {uuid} is created with the defaults first (implicit_create only),
       then the instances are stored; the response is the normal STOW-RS response
       with the header  Location: {mount}/sessions/{uuid}  when the session was created

GET    {mount}/sessions                    the caller's sessions (all of them for admins)
GET    {mount}/sessions/{id}               the fields above + "bytes", "instances", "last_access", "state"
POST   {mount}/sessions/{id}/touch         counts as an access; 204
DELETE {mount}/sessions/{id}               204; the data is removed (see Deletion)

*      {mount}/sessions/{id}/studies/...   the DICOMweb routes, on the session's store
GET    {mount}/sessions/{id}/changes       when [archive] changes is on
```

A malformed id gives **400** on every route, before any lookup. An unknown, ended or foreign session gives **404**, never 403, so a session's existence is not revealed; the one exception is STOW-RS to an unknown id with `implicit_create` on. An id that was used before and has ended can be used again: a new, empty session. A STOW-RS past `max_bytes` fails the instances that do not fit (`409`, failure reason `A700` in the response), and a C-STORE answers `A700` (Out of Resources).

`dicomweb_url` is built from `public_url` when set, otherwise from the request, as `BulkDataURI`s are.

## Architecture

### Session registry

`src/session/` (new):

| Module | Role |
|---|---|
| `mod.rs` | `SessionRegistry`: `HashMap<Uuid, Arc<Session>>` + AE title index; create, `get_or_create` (for `PUT` and implicit STOW-RS), get (checks access, updates `last_access`), end; the sweeper task |
| `store.rs` | `sessions.db` in `dir`: one row per session (id, ae_title, owner, shared_with, label, created_at, last_access, idle_secs, expires_at, max_bytes, state) |
| `routes.rs` | The control endpoints and the data-plane dispatcher |

`Session` holds the `Arc<ArchiveStore>`, a `Backend::LocalArchive` around it, the DICOMweb `Router` built for it (below), a byte counter (`AtomicU64`, set from `sizes` at open, increased on ingest, decreased on delete), and `last_access` (`AtomicU64`, written to `sessions.db` by the sweeper, not on every request).

The registry is part of `GatewayState`, so the DICOMweb server and the DIMSE SCP share it.

`get_or_create` must be atomic: two STOW-RS requests to the same new id can arrive together. Under the map lock, an id that is absent gets a `Creating` placeholder (a shared future); the store is opened outside the lock, and every concurrent request awaits the same placeholder, so exactly one store is opened. A failed open removes the placeholder and fails all waiting requests.

The dispatcher parses `{uuid}` with `Uuid::try_parse` after checking the hyphenated length and `get_version() == Some(Version::Random)`, and uses the lower-case form as the map key and directory name.

### DICOMweb routing

The DICOMweb handlers read `state.backend` (29 places). Rather than change them, each session gets **its own router**:

1. Split `build_router` ([server/mod.rs](../dicomweb/server/mod.rs)) so the DICOMweb routes (without `/health`, FHIR, the limits and request-log layers) can be built from an `AppState` alone.
2. At session open, clone the `AppState` with `backend` = the session's backend, `allow_delete` and `changes_enabled` from `[archive]`, `fhir_dicomweb_endpoint = None`, and `public_url` (if set) + `/sessions/{id}`. Build its routes with `MountPath` = mount + `/sessions/{id}`, so `BulkDataURI`s and the capabilities document point into the session.
3. In the main router, `{mount}/sessions/{id}/{*rest}` goes to a dispatcher: check the id, look up the session (access check, `touch`) — or, for `POST` to `studies` or `studies/{study}` with `implicit_create` on, `get_or_create` it — then rewrite the URI to `/{rest}` and `oneshot` the session's router.

The concurrency limits and the request log stay on the outer router, so they cover sessions too and the TUI shows session traffic with its full path.

### DIMSE routing

The SCP already accepts any called AE title. In `run_association`, next to `pipelines.for_called_aet`, `sessions.for_called_aet` returns the session; the association then runs with its `backend` in place of the gateway's. Access: with auth on, the token's AE title must be the owner or in `shared_with`; with `accept_any_aet = false`, the calling AE must also be an allowed caller. An association to an ended session is rejected (called AE not recognised).

C-MOVE destinations come from the gateway's configuration, as before.

### Deletion

Ending a session (any of the three ways):

1. state → `ending` in `sessions.db`; removed from the registry, so new requests and associations get 404 / rejected;
2. in-flight requests hold an `Arc<Session>`; when the last one is dropped, `Session::drop` closes the store's connection pool and then deletes the directory (`spawn_blocking`);
3. row deleted from `sessions.db`.

The pool must be closed before deleting, and no file may still be open: on Windows an open SQLite, WAL or `.dcm` handle makes the deletion fail. A failed deletion is logged and retried by the sweeper; the row stays `ending` until it succeeds.

### Startup and the sweeper

At startup: open `sessions.db`; every row `ending`, or past `expires_at`, or without its directory, is cleaned up; every directory without a row is deleted; the rest are opened (`ArchiveStore::open` includes the reconcile) and registered.

The sweeper runs every 30 s, like the retrieve cache: ends sessions past `expires_at` or idle beyond `idle_timeout`, writes `last_access`, and retries failed deletions.

### Admin UI and TUI

A Sessions page in the browser admin UI (list, size, expiry, End), and a session count + bytes in the TUI status line.

## Prefetch (phase 5)

The value of "fast local access" comes when a session is filled from a slower PACS: `POST {mount}/sessions` with `"prefetch": {"studies": [...]}`, and the gateway retrieves those studies from an upstream into the session in the background, with progress in `GET {mount}/sessions/{id}`.

That needs an upstream backend next to the archive, which the configuration does not allow today (`backend.mode` is one or the other). Proposal: `[archive.sessions.upstream]` holding a `dicomweb` or `dimse_client` section, built as a second `Backend` and used only for prefetch. Whether this should instead come from making the archive a layer in front of any backend is an open point.

## Phases

1. Config and validation; `SessionRegistry`, `sessions.db`, create / get / list / end; deletion; startup cleanup; sweeper. Unit tests.
2. DICOMweb: split `build_router`, the per-session router, the dispatcher, the control endpoints, `max_bytes` on STOW-RS.
3. DIMSE: routing by called AE title, access check, `max_bytes` on C-STORE.
4. Admin UI Sessions page, TUI counters. Docs: manual chapter *Sessions*, use case (temporary cache for an application), configuration reference, DCS (non-standard endpoints), ADR-24, STRIDE entries, OpenAPI.
5. Prefetch from an upstream.

## Verification

1. A session's data is visible only within it: an instance stored in session A is not found by QIDO / C-FIND in session B or in the normal archive, and vice versa (DICOMweb and DIMSE tests).
2. The same SOP Instance UID stored in two sessions and in the normal archive; a patient correction in one leaves the others unchanged.
3. `BulkDataURI`s and `dicomweb_url` of a session point into the session, with and without `public_url`.
4. `DELETE` while a WADO-RS retrieve is streaming: the retrieve completes, the directory is gone afterwards; new requests get 404. Run on Windows too.
5. Idle and maximum-age expiry with short durations; `touch` extends idleness but not the maximum age.
6. Restart with live, expired and `ending` sessions and an orphaned directory: only the live ones are back.
7. With auth: another client gets 404 for a session it does not own, also over DIMSE; a client in `shared_with` gets access.
8. `max_bytes`, `max_sessions`, `max_sessions_per_client` and `total_bytes` are enforced.
9. Ids: a v4 UUID in upper case reaches the same session as in lower case; a v1 UUID, the nil UUID, a braced or unhyphenated UUID and a DICOM UID give 400 on every route.
10. Implicit creation: a STOW-RS to an unknown UUID creates the session and stores the study in one request, with `Location`; QIDO / WADO to an unknown UUID give 404 and create nothing; with `implicit_create` off the STOW-RS gives 404; two concurrent STOW-RS to the same new UUID open one store and both succeed; a STOW-RS to another client's session gives 404.
11. `PUT` twice with the same UUID: 201, then 200 with the session unchanged.
12. Normal mount path and AE title unaffected (the existing test suite).

## Risks

| Risk | Mitigation |
|---|---|
| Data of an ended session left on disk (open handles, a crash mid-deletion) | `ending` state retried by the sweeper; startup cleanup; Windows test (verification 4) |
| Disk fills with many large sessions | `max_bytes`, `total_bytes`, `max_sessions`; 503 on create |
| Many open stores (SQLite pools, change-recorder tasks) | `max_sessions`; a small pool per session store |
| A session id leaks through logs or Referer | Ids in the request log are the only place; with auth on, the id alone is not enough |
| A client chooses a weak or shared id (a fixed UUID in its configuration, the same UUID on every run) | Implicit creation and `PUT` only with auth, so the owner check protects the session, not the id; documented that a UUID should be generated per session |
| A mistyped id in a STOW-RS creates a session nobody reads | Reads of an unknown id give 404, so the mistake shows; the orphan ends at its idle timeout; `max_sessions_per_client` |
| Called AE title collides with a pipeline or the SCP's own | Checked at creation; regenerated |

## Open points

- **Sessions in gateway mode:** the archive as an intermediate layer in front of a DICOMweb or DIMSE backend, with sessions as its cache, instead of the separate upstream in phase 5.
- **Read-through:** a miss inside a session is fetched from upstream and kept in the session.
- **Committing results:** an end that first forwards what the application stored (results, KOS, RTSTRUCT) to the normal archive or upstream: "commit, then end".
- **Session tokens:** a JWT with a `sid` claim, issued at creation, so an orchestrator can hand an application access to exactly one session.
- **Crypto-shredding:** a key per session that encrypts its files, forgotten at the end, so removal does not depend on deleting files.
- **Pipelines on sessions:** running a pipeline script on what is stored into a session.
- **Deduplication** across sessions (shared files, copy on write), if duplicate copies turn out to cost too much.
