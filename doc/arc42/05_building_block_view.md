# 5 — Building Block View

## Level 0 — Deliverables

The crate builds a library (`src/lib.rs`) and two binaries:

| Binary | Source | Role |
|---|---|---|
| `dicom-gateway` | `src/main.rs` | The gateway itself. Subcommands: `run` (interactive with TUI), `service` (install / start / stop / … a per-config OS service), `attach` (TUI or `--json` against a running instance), `admin passwd` (hash an admin UI password), `pipeline-test` (run a pipeline's script over files offline), plus the Windows SCM entry points |
| `dicom-gateway-tray` | `src/bin/service_gui/` | Tray application. It discovers every `.toml` in a deployment folder, shows per-instance state via the observe endpoint, checks for port clashes, and starts, stops, installs or elevates by shelling out to `dicom-gateway service …`. **Edit** opens a config in the desktop's text editor; **Certificate** writes self-signed pairs for the frontend or admin listener (`src/pki.rs`) and saves the paths through `config_edit`; **New instance…** (`wizard.rs`) collects a role, a name and ports, checks them through `config_edit::new_instance`, writes the file, installs it and opens its web UI |

The tray links the library (`config`, `config_edit`, `snapshot`, `observe_client`, `service_ctl`, `pki`), not the service internals.

## Level 1 — The gateway process

```mermaid
graph TD
    subgraph dicom-gateway process
        subgraph Frontends
            FE_D[DIMSE SCP<br/>src/dimse/scp]
            FE_W[DICOMweb HTTP<br/>src/dicomweb/server]
            FE_F[FHIR R4<br/>src/fhir]
        end
        LIM[Admission control<br/>src/limits.rs]
        AUTH[Auth<br/>src/auth.rs, dimse/auth.rs]
        PUSH[Push pipeline<br/>src/push.rs]
        PIPE[Scripted pipelines<br/>src/pipeline]
        TRAIT[[BackendTrait / Backend<br/>src/backend.rs]]
        subgraph Backends
            BE_DW[DICOMweb backend<br/>backend/dicomweb.rs + dicomweb/client]
            BE_DM[DIMSE backend<br/>backend/dimse.rs + dimse/scu]
            BE_AR[Archive backend<br/>backend/archive.rs + src/archive]
        end
        FPUSH[FHIR remote push<br/>fhir/backend_push.rs]
        STATE[GatewayState<br/>src/tui/state.rs]
        PERF[PerfRecorder<br/>src/perf.rs]
        subgraph Observation
            TUI[TUI<br/>src/tui]
            OBS[Observe endpoint<br/>src/observe]
            ADM[Admin UI<br/>src/admin]
        end
        ABR[Archive browser<br/>src/archive_browser]
        CFG[Config + watcher<br/>config.rs, main.rs]
        LOGF[Log files + rotation<br/>log_file.rs]
    end

    FE_D & FE_W --> LIM
    FE_D & FE_W & FE_F --> AUTH
    FE_D & FE_W --> TRAIT
    FE_D -->|C-MOVE| PUSH
    FE_D -->|C-STORE hooks| PIPE
    PIPE -->|store_batch| TRAIT
    FE_W -->|SEND-RS| PUSH
    ABR -->|send| PUSH
    ABR -->|QIDO subset| BE_AR
    FE_F --> BE_AR
    PUSH --> TRAIT
    TRAIT --> BE_DW & BE_DM & BE_AR
    BE_AR -->|SubscriptionEvent| FE_F & FPUSH
    FE_D & FE_W & TRAIT --> STATE
    STATE --- PERF
    STATE --> TUI & OBS & ADM
    CFG --> FE_D & FE_W & FE_F & TRAIT & ADM
```

| Block | Responsibility |
|---|---|
| **DIMSE SCP** | Accepts associations, negotiates presentation contexts (including private and, optionally, unknown SOP classes), authenticates (mTLS, User Identity JWT), dispatches C-ECHO / C-FIND / C-GET / C-MOVE / C-STORE to the backend, and transcodes on the way out when the requester accepted a different transfer syntax |
| **DICOMweb HTTP** | axum router: QIDO-RS, WADO-RS (instances, `/metadata`, bulk data, frames; binary and/or DICOM JSON per `[frontend.dicomweb] encoding`), STOW-RS (multipart and JSON), SEND-RS, `/capabilities`, `/health`, CORS, and the archive-only non-standard DELETE and `/changes` |
| **FHIR R4** | `metadata`, Patient and ImagingStudy read/search, Subscription CRUD (rest-hook) over the archive; mounted on the DICOMweb listener; archive backend only |
| **Admission control** | `PeerLimiter` caps concurrent associations / requests per source IP; `FairPool` shares backend connection pools between operations; excess load is shed with A-ASSOCIATE-RJ or `503 Retry-After` |
| **Auth** | JWT validation against `[auth]` for the archive (hash, and signature and expiry for tokens that carry `exp`); identity binding of calling AE title and client-certificate CN to the token's subject; capture and relay of client tokens (Bearer, PS3.7 User Identity) for gateway backends; `auth_token` fallback |
| **Push pipeline** | find → retrieve → deliver (STOW-RS or C-STORE) for C-MOVE, SEND-RS and archive-browser sends, with progress counters |
| **Scripted pipelines** | Rhai scripts chosen by called AE title; hooks around each C-STORE on the SCP, which may change the instance or emit new ones that are stored through the same backend (ADR-23) |
| **BackendTrait / Backend** | The single contract to the backends (see Level 2) |
| **DICOMweb backend** | Async QIDO/WADO/STOW clients, streaming multipart parser, parallel instance-level WADO above a threshold, retry on 503/429, per-phase timing; binary or JSON encoding; `/metadata` pass-through (JSON) or retrieve cache (binary behind a JSON frontend) |
| **DIMSE backend** | Outbound associations on blocking threads; C-FIND, C-GET (parallel across associations) or C-MOVE with a shared move listener, C-STORE; capped presentation-context builder, learned SOP classes, retrieve cache for `/metadata` |
| **Archive backend** | SQLite index + Part-10 files; C-FIND/QIDO matching (any attribute at IMAGE level, read from the files), streaming retrieve, ingest, delete, change log, FHIR subscriptions, startup reconcile |
| **FHIR remote push** | Upserts Patient / ImagingStudy on a remote FHIR server after each archive store (`[fhir] mode = "remote"`), optionally with OAuth |
| **GatewayState** | In-process state: SCP associations (open and recently closed), HTTP request log, activity counters, log ring, transfer rings, perf recorder, SOP-class counters, learned classes, subscription broadcast |
| **TUI / Observe / Admin UI** | Three views of the same state (see Level 2) |
| **Archive browser** | Separate loopback listener: QIDO search page over the archive, DICOM dump, send to a typed C-STORE / STOW-RS target, optional delete |
| **Config + watcher** | Load and validate `config.toml`; poll its mtime every 2 s and restart the process on change |

## Level 2 — Key abstractions and modules

### BackendTrait

All frontends reach the backends only through this trait (`src/backend.rs`). Every data operation takes the client's token, so that the relay and the access-control decisions can be made in the backend.

| Method | Description |
|---|---|
| `echo()` | Liveness check (C-ECHO, `/health` → `HEAD /`, `SELECT 1`) |
| `find(query, token)` | Query at patient / study / series / instance level → `Vec<InMemDicomObject>` |
| `retrieve(id, token, options)` | Returns an `mpsc::Receiver<Result<InstanceData>>`: instances stream as they arrive. `options` tells the DIMSE backend which SOP classes / transfer syntaxes the requester can take |
| `store(instance, token)` | Persist one instance |
| `store_batch(instances, token)` | Store several over one association (DIMSE) or sequentially |
| `store_stream(rx, outcomes, token)` | Store while the upload is still arriving (STOW-RS overlap) |
| `list_sop_classes(id, token)` | Cheap SOP-class inventory of a scope, for presentation-context negotiation; `None` if there is no cheap answer |
| `delete(id, token)` | Non-standard delete; `None` = unsupported (only the archive implements it) |

`Backend` is an enum (`DicomWeb`, `Dimse`, `LocalArchive`, and `Test` under `cfg(test)`) whose arms forward to `src/backend/{dicomweb,dimse,archive}.rs`. `InstanceData` carries the payload as reference-counted `Bytes` plus SOP class/instance UID and transfer syntax. A byte-budgeted readahead (`backend/readahead.rs`) bounds how far a retrieve runs ahead of delivery.

### Push pipeline (`src/push.rs`, `src/push/dimse.rs`)

`execute_push(backend, scopes, level, delivery, token, meter, on_progress)` drives one `retrieve` per scope and forwards every instance to a `PushDelivery` target. Both targets stream:

| Delivery | Strategy |
|---|---|
| `StowRs` | Each instance is POSTed as soon as it arrives from the retrieve channel |
| `DimseCStore` | SOP classes for negotiation come from `list_sop_classes` (falling back to the standard storage list). The association opens only once the first instance arrives, so an empty retrieve opens nothing, and up to `associations` parallel C-STORE associations open while instances queue up (`[frontend.scp] cmove_associations`) |

`push/dimse.rs` holds the C-STORE side: the instance stream, the pool of associations and the exchange.

Callers apply their own terminal-status rules: SEND-RS treats an empty retrieve as a failure, while C-MOVE treats it as a success (PS3.4 C.4-2).

### DIMSE SCP (`src/dimse/scp/`)

| Module | Role |
|---|---|
| `run.rs` | Tokio `TcpListener`; per-peer slot claimed before the A-ASSOCIATE-RQ is read; refusals are recorded; `TCP_NODELAY`; at a stop, waits for open associations and pipeline work (`src/shutdown.rs` orders the rest, ADR-29) |
| `handler.rs` | Accepts a connection: access control, TLS identity, negotiation, refusals at the limit |
| `association.rs` | Runs the established association in a tokio task, each synchronous `dicom-ul` call wrapped in `block_in_place`: caller list, receive loop, refusal of services not offered, idle timeout; slot released before A-RELEASE-RP. `AssocContext` is what the services share |
| `pdu.rs` | P-DATA assembly, transcoding to the accepted transfer syntax |
| `cfind.rs`, `cget.rs`, `cmove.rs`, `cstore.rs`, `echo.rs` | One file per DIMSE service; C-MOVE resolves the destination (`[[move_destinations]]` or `RET<port>`) and calls `execute_push` |
| `mapping.rs` | Identifier ↔ `FindQuery` mapping |

`run.rs` builds the `PipelineRegistry` at startup and `association.rs` looks up the pipeline for each association's called AE title (see below).

### Scripted pipelines (`src/pipeline/`)

A pipeline is a hook beside the backend, not a backend arm (ADR-23). Associations to any other AE title never see one.

| Module | Role |
|---|---|
| `mod.rs` | `PipelineRegistry` (pipelines by called AE title, compiled at SCP start), `Pipeline` (calls the hooks), the emitter, `ClosedGuard`, and the offline runner behind `pipeline-test`. `check_all` and `inspect` let the config editor compile scripts and check parameters before a save |
| `script.rs` | The Rhai engine with its limits, the `ctx` object the hooks receive, and `Shared`: the state one pipeline keeps between hook calls (per-association lists, `collect` buckets, `mark` sets). Helpers `derived_uid`, `load`, `now_date` / `now_time`, `log_info` / `log_warn` |
| `dataset.rs` | `Dataset`, the DICOM dataset as scripts see it: decoded only when the script looks past the SOP Class / Instance UID, copy-on-write, re-encoded only when changed |
| `params.rs` | The parameters a script declares in `fn parameters()` (string, int, float, bool, file, list, map): checked against `[frontend.scp.pipelines.params]` with defaults filled in, and rendered as form fields in the config editor |

| Hook | Called | May |
|---|---|---|
| `on_receive(ctx, ds)` | Before the C-STORE reaches the backend, inline | Return a changed dataset (same SOP Class / Instance UID); an error fails the C-STORE. No `emit` |
| `on_stored(ctx, ds)` | After a successful C-STORE-RSP is sent | `emit` new instances, `assoc_push`, `collect`, `mark` |
| `on_association_closed(ctx)` | When the association ends (released or aborted), via `ClosedGuard` | `emit`, read `assoc_items` |
| `on_settled(ctx, key, items)` | From a pipeline task, once a `collect` key has been quiet for its period | `emit` |

Emitted datasets are encoded and queued per pipeline, within a 64 MiB budget (`ReadAheadBudget::reserve`): when it is full, the emitting hook waits. One task stores each batch with `store_batch`, using the token of the association that triggered it (none for `on_settled`). They appear in the transfer list as `<AE> (generated)` and raise subscription events like any other new instance.

### DIMSE SCU (`src/dimse/scu/`)

| Module | Role |
|---|---|
| `client.rs` | Association establishment with TLS, User Identity relay, retry on association rejection at the PACS limit |
| `contexts.rs` | Storage presentation contexts, capped at 128 by construction |
| `cfind.rs`, `cget.rs`, `cmove.rs`, `cstore.rs`, `echo.rs` | Outbound DIMSE services; C-GET recovers instances whose SOP class was not proposed |
| `move_listener.rs` | The one C-STORE listener for C-MOVE sub-operations, routed by Move Originator Message ID; fully synchronous |
| `encode.rs` | Dataset encoding for outbound messages |

Supporting modules in `src/backend/` are `learned.rs` (per-PACS learned SOP classes, persisted in `learned-sop-classes.json`) and `retrieve_cache.rs` (short-lived Part-10 cache of retrieves for WADO-RS `/metadata` → bulk data / frames, keyed per token). The cache serves the DIMSE backend and a DICOMweb backend with `encoding = "binary"` behind a frontend that offers JSON (plan 30); both configure it with the same `retrieve_cache*` keys.

### DICOMweb server (`src/dicomweb/server/`)

`qido/`, `wado/` (incl. `bulk.rs`), `stow/`, `send/` (SEND-RS transaction map, background execution, polling), `delete/`, `changes/`, `http/` (health, capabilities, OPTIONS), `auth.rs`, `perf.rs` (per-request timing) and `request_log.rs` (the HTTP requests view with Accept / Content-Type negotiation). `AppState` (`src/app_state.rs`) is the axum state shared by all handlers. Shared DICOMweb code (`src/dicomweb/`) covers media-type negotiation (`media.rs`), DICOM JSON (`json.rs`) and Part-10 read/write.

### Local archive (`src/archive/`)

| Module | Role |
|---|---|
| `schema.rs`, `rows.rs` | SQLite schema, created and extended non-destructively at startup |
| `pool.rs` | Blocking connection pool; WAL mode, concurrent readers, writers serialise in SQLite |
| `ingest.rs`, `part10.rs` | Store: write Part-10 file, then index row |
| `cfind.rs`, `response.rs`, `metadata.rs` | Query matching, response datasets, WADO metadata |
| `extended.rs` | IMAGE-level keys without a column: read from the files on demand, cached per instance and tag in `instance_attrs`, matched in Rust; refuses what a level cannot answer (plan 37, ADR-24) |
| `retrieve.rs` | Resolves a scope to stored rows (file path + transfer syntax) that are streamed back from disk |
| `delete.rs` | Non-standard delete (`[archive] allow_delete`) |
| `modify.rs` | Rewrites top-level attributes of a stored file in place: a byte splice that keeps every other element and the pixel data verbatim, and records the previous values in the Original Attributes Sequence |
| `patients.rs` | Patient listing, and correct / merge / move / undo over `modify.rs`, with the `patient_ops` journal (`[archive] allow_patient_edit`) |
| `changes.rs` | Monotonic `changes` table behind `/changes` (retention via `changes_retain`) |
| `subscriptions.rs` | Persistent FHIR subscriptions |
| `reconcile.rs` | Two-way sync of index and files at startup, in the background |

File layout is `{dir}/{study_uid}/{series_uid}/{sop_uid}.dcm`. The files are the source of truth; the index can be rebuilt from them.

### Observation

```mermaid
graph LR
    GS[GatewayState] --> W[tui::wire<br/>single adapter] --> SN[Snapshot<br/>src/snapshot.rs]
    GS --> TUI[in-process TUI<br/>run]
    SN --> OBS[observe socket] --> ATT[attach TUI / --json]
    OBS --> TRAY[tray app counters]
    SN --> ADM[admin UI<br/>SSE ~1 s + /api/snapshot]
```

- **Observe endpoint** (`src/observe/`, client in `src/observe_client/`): unix socket or named pipe, restricted to the owning user (optionally a group), read-only unless `[observe] allow_control`.
- **Admin UI** (`src/admin/`): in-process axum listener with static assets in `admin/assets/`. Tabs are Overview, Transfers, Associations (DIMSE + HTTP requests), Performance, SOP Classes, Log, TLS and Subscriptions. It also offers a config editor (`config_routes.rs`, `config_page.rs`, `form.rs`) with one card per pipeline whose parameter fields come from the script's `parameters()`, connection tests (`src/probe/`, with trust-on-first-use of a backend CA after a failed handshake), a file browser limited to known directories, and session login with lockout (`auth.rs`, `passwd.rs`).
- **PerfRecorder** (`src/perf.rs`, `src/perf/`): an `OpMeter` follows each request from first byte in to last byte out (receive / backend wait / deliver phases, script time for pipeline hooks, backend request rows, outbound associations) and feeds recent records and per-kind aggregates to the Performance tab.

### Configuration (`src/config.rs`, `src/config/`, `src/config_edit/`)

`Config` is the typed model, with one file per section in `src/config/`, and `validate` refuses impossible combinations at startup (see [§3](03_context_and_scope.md#supported-frontend--backend-combinations)). `config_edit` holds everything an editor needs on *unparsed* text (drafts, normalisation, warnings, `toml_edit` round-trip), shared by the admin UI form and the tray's certificate dialog so they save the same way. `config_edit::new_instance` is the tray's New-instance dialog without the dialog: proposals, checks against the other configurations in the folder (through `config::claimed_listeners`, the same list `validate` checks within one file) and the creation of a new file. `config_edit::onboard` is the Clients page's transaction: it changes a draft and returns the client bundle and the PKI files to write, without HTTP, so it is tested on its own. `src/pki.rs` is the gateway CA (issuing, CSR signing, CRL, PKCS#12).

### Service control (`src/service_ctl/`, `src/service.rs`)

`service_ctl` installs one OS service per config file, running *in place* (`ExecStart` points at the binary and `.toml` where they sit, so `logs/` and the archive stay beside the config). It has `unix.rs` (systemd) and `windows.rs` (SCM) implementations. `service.rs` is the Windows SCM runtime entry point.
