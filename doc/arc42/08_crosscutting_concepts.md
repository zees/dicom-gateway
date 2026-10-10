# 8 — Crosscutting Concepts

## 8.1 TLS and mTLS

All network paths support TLS independently via `rustls`:

| Path | Configuration |
|---|---|
| DIMSE SCP, DICOMweb/FHIR frontend | One PEM cert + key under `[frontend]` (`tls_cert`, `tls_key`), per-listener `tls_dimse_enabled` / `tls_dicomweb_enabled`, `tls_version_mode` |
| Frontend client auth (mTLS) | Shared `tls_client_ca` plus per-listener `tls_client_auth_dimse` / `tls_client_auth_dicomweb` = `off` / `optional` / `required`. It is enforced at the handshake by one `ServerConfig` builder (`src/frontend_tls.rs`) and **fails closed**: a mode other than `off` without a CA, cert or enabled TLS is refused at startup |
| DICOMweb / DIMSE backends | Per backend: CA, SNI (`tls_server_name`), client cert/key (`src/backend/tls.rs`) |
| FHIR remote push | CA, client cert/key, OAuth |
| Admin UI | Its own `[admin] tls_cert` / `tls_key`; it never borrows the frontend certificate. Operator certificates are verified against `[admin] tls_client_ca`, never against the gateway CA (ADR-21) |
| Gateway CA | One per instance in `pki/<instance>/` (`src/pki.rs`): issues client certificates on the Clients page, can issue the frontend server certificate, signs the CRL in `[frontend] tls_crl` (ADR-21) |

The tray generates self-signed certificates for the frontend and admin listeners (`src/pki.rs`) for closed networks; it works while the instance is stopped. The admin UI's connection test fetches a backend's certificate when the handshake fails without a CA, and on the operator's say-so writes it as a trusted CA file (`src/probe/cert.rs`). See the [manual — TLS](../../doc/manual/05_tls.md).

## 8.2 Authentication and credential flow

What happens to a client credential depends on the **backend**:

| Backend | Behaviour |
|---|---|
| Local archive | **Access control.** With `[auth]`, JWTs are required on DICOMweb/FHIR (`Authorization: Bearer`) and DIMSE (PS3.7 User Identity, type 5), and missing or unknown tokens are rejected. Tokens are issued by the editors; only SHA-256 hashes are stored |
| DICOMweb / DIMSE | **Transparent relay.** The gateway validates nothing. The client's token is forwarded byte-for-byte (Bearer header / User Identity sub-item) and the backend decides. `auth_token` on the backend connection is a fallback used only when the client presented nothing |

On DIMSE, the peer's User Identity is captured during association negotiation through an access-control hook, because `dicom-ul`'s `user_variables` expose the A-ASSOCIATE-AC rather than the RQ. Everything that is cached per retrieve (the retrieve cache of the DIMSE and the binary DICOMweb backend) is keyed per token, so one caller never receives data the backend checked for another.

The admin UI has its own accounts (`[[admin.users]]`, password hashes from `dicom-gateway admin passwd`), session cookies with a TTL, and a five-failure / five-minute lockout per address. The observe endpoint relies on OS permissions only. The archive browser has no authentication (loopback-only by default, DNS-rebinding guard). See the [manual — Authentication](../../doc/manual/04_authentication.md).

## 8.3 Async / blocking boundary

```
Tokio multi-thread runtime
  ├── axum handlers (DICOMweb, FHIR, admin, archive browser)
  ├── DIMSE SCP accept loop (tokio TcpListener)
  ├── DIMSE SCP association tasks (one tokio task each)
  │     ├── block_in_place around every dicom-ul receive / send
  │     └── block_in_place around on_receive / on_stored (Rhai)
  ├── pipeline tasks: emitter (store_batch), on_settled timer
  ├── async DICOMweb clients (reqwest)
  └── spawn_blocking / block_in_place
        ├── DIMSE SCU operations (dicom-ul, sync)
        └── SQLite (rusqlite, blocking pool)
Plain std threads
  └── C-MOVE move listener (accept thread + one per sub-op association)
```

The runtime is built with `Runtime::new()`, so the blocking pool is the tokio default of 512 threads (see [§11](11_risks_and_technical_debt.md)).

## 8.4 Streaming and memory

- Retrieves return a channel of `InstanceData`. Payloads are `bytes::Bytes`, so clones are free.
- A byte budget (`backend/readahead.rs`), rather than a count of items, bounds how far receiving from the backend runs ahead of delivery. This matters for RT Doses of 100 MB and more.
- WADO-RS responses are parsed on the fly: a SIMD boundary scanner reads only the File Meta group of each part, and the dataset bytes are forwarded verbatim.
- STOW-RS is stored while it uploads (`store_stream`).
- When nothing is queued, the TCP flow control of the client or the PACS's pending C-STORE-RSP provides back-pressure.

## 8.5 Transfer syntaxes and encodings

- Bytes are forwarded in their original transfer syntax where possible. Transcoding happens only at the send site when the peer accepted a different syntax (C-STORE sub-operations, C-STORE deliveries). `dicom-rs` limits what can be encoded: there is no JPEG Lossless encoder (plan 24).
- DICOMweb frontend `encoding` = `both` / `binary` / `json` selects which of Part-10, DICOM JSON metadata, bulk data and frames are offered. The DICOMweb backend `encoding` selects whether instances are retrieved and stored as Part-10 or as JSON with bulk data. `serde_json` runs with `float_roundtrip` so that FD/FL values survive JSON.
- DICOMweb → DICOMweb (plan 30) combines the two:

  | Frontend offers | Backend `encoding` | Binary retrieve / STOW | `/metadata`, bulk data, frames / JSON STOW |
  |---|---|---|---|
  | binary | `json` | from `/metadata` + bulk data / sent as JSON STOW | not offered |
  | binary | `binary` | passed on | not offered |
  | json | `binary` | not offered | from the retrieve cache / sent as Part-10 |
  | json | `json` | not offered | passed on, `BulkDataURI`s rewritten to `/bulkdata-relay` |
  | both | either | as the rows above | as the rows above |

  Without a retrieve cache, a binary backend answers `/metadata`, bulk data and frames with 501.
- Content negotiation (Accept / Content-Type) is recorded per HTTP request and shown in the admin UI.

## 8.6 Presentation contexts and SOP classes

- An A-ASSOCIATE-RQ carries at most 128 presentation contexts. `dimse/scu/contexts.rs` builds every outbound proposal under this cap by construction, and logs the classes it left out.
- **SCP side:** built-in storage classes plus `[frontend.scp] extra_sop_classes`. With `accept_unknown_sop_classes`, unknown and private classes are also accepted. Refused classes are counted.
- **SCU side:** a C-GET proposes either what the requester proposed or the base list (built-in + `extra_sop_classes` + learned). Failed sub-operations for classes that were not proposed trigger a recovery and a new *learned* class (see [§6.4](06_runtime_view.md#dimse-backend-c-get-sop-class-recovery)).
- All of this is visible in the admin UI's SOP Classes tab.

## 8.7 Concurrency limits and fairness

| Layer | Mechanism | Keys |
|---|---|---|
| DIMSE frontend | Global + per-IP association caps, idle timeout | `max_associations`, `max_associations_per_peer`, `idle_timeout_secs` |
| DICOMweb frontend | Global + per-IP request caps; excess → `503 Retry-After` | `max_concurrent_requests`, `max_concurrent_requests_per_client` |
| DICOMweb backend | `FairPool` shared per operation, bounded wait | `max_parallel_connections`, `parallel_retrieve_threshold`, `acquire_timeout_secs` |
| DIMSE backend | Parallel C-GET associations above a threshold; retry on association rejection at the PACS limit | `parallel_retrieve_threshold`, `retrieve_associations` |
| C-MOVE / SEND-RS delivery | Up to N parallel C-STORE associations | `cmove_associations` |

`PeerLimiter` bounds how many operations one client runs. `FairPool` bounds each operation's share of the backend. Together they bound one client's share of the backend.

## 8.8 Service switches

`disabled_services` on every DIMSE and DICOMweb frontend and backend turns individual services off (for example, no C-MOVE on the SCP, or no STOW on the backend). An unknown name or a combination that leaves nothing enabled is refused at parse time. A retrieve method that needs a disabled service is also refused. The switches can be set from the per-interface tabs of the admin config editor.

## 8.9 Logging, observability and performance

- The `tracing` crate is used throughout. Output goes to stdout / journal, or to rotated files (`[log] file`, `max_file_size`, `retain_days`, `max_files`). Rotation happens per start and per size. Pruning is by age first, then count, and never touches the current file.
- `GatewayState` holds the last 1000 log lines, the 200 most recent incoming and outgoing transfers, open and recently closed SCP associations, the HTTP request log, counters, performance records and SOP-class counters.
- One adapter (`tui::wire`) turns the state into a `Snapshot`. The TUI, `attach`, the tray and the admin UI all read that same shape (see [ADR-09](09_architecture_decisions.md#adr-09-one-snapshot-many-views)).
- **Performance:** each operation carries an `OpMeter` with receive / backend-wait / deliver phases (plus script time for pipelines), backend request rows (connect, TLS, TTFB, transfer) and outbound association timings. `[performance] exclude` omits noisy kinds (default: `changes`). Archive-browser traffic is deliberately not recorded. See the [manual — Performance tab](../../doc/manual/07_performance_tab.md).
- `TCP_NODELAY` is set on DIMSE, DICOMweb and archive-browser sockets. Without it, Nagle's algorithm and delayed ACKs cost about 40 ms per response.
- No patient-identifying values are logged: only DICOM tags, UIDs, AE titles and counts.

## 8.10 Error handling

- Backend errors propagate as `anyhow::Error` with typed causes, and are mapped at the frontend:

| Cause | DICOMweb | DIMSE |
|---|---|---|
| Backend failed or was unreachable | 502 | `0xC000` |
| Backend busy (pool, association limit, shedding) | 503 + `Retry-After: 1` | `0xC000` |
| No answer in time | 504 | `0xC000` |
| Local archive failed | 500 | `0xC000` |
| Some sub-operations failed | response ends without closing boundary | `0xB000` with failed count |

- A failed sub-operation in C-GET / STOW-RS / SEND-RS is reported per instance, and partial success is supported.
- Association errors close the connection with A-ABORT. C-CANCEL does not interrupt an operation in progress (see [§11](11_risks_and_technical_debt.md)). Unimplemented DIMSE-N commands are answered with A-ABORT rather than silence.

## 8.11 Configuration

- One TOML file per instance, strongly typed via `serde` and validated as a whole before anything starts.
- A problem in the admin section refuses only the admin listener, so a typo in UI settings never takes DICOM service off the air.
- The file is watched, and a change restarts the process (see [ADR-10](09_architecture_decisions.md#adr-10-configuration-changes-apply-by-restart)).
- The admin UI form and the tray's certificate dialog save through the shared `config_edit` library and a `toml_edit` round-trip, so comments, key order and foreign tables survive a save.
- `[admin]` and `[observe]` cannot be edited from the browser.
- Before a save, the admin UI also compiles every pipeline script the draft names (`pipeline::check_all`), so a script that would stop the SCP is refused in the editor. Parameter problems are shown on the pipeline's card but do not block the save: the gateway starts anyway, so a mistake can still be fixed from the browser.

See the [configuration reference](../../doc/manual/03_configuration_reference.md).

## 8.12 Non-standard extensions

- DELETE (`[archive] allow_delete`) and the `/changes` feed (`[archive] changes`) are opt-in and archive-only. They are named *non-standard* in code, configuration and the [conformance statement](../../doc/dcs/02_toc.md).
- A gateway that does not serve one of them answers 404.

## 8.13 Scripted pipelines

Pipelines run site-written Rhai scripts inside the gateway process (ADR-23). The script is trusted configuration, like `config.toml`, but the engine is still closed down so that a mistake cannot reach beyond the pipeline:

| Concern | Mechanism (`src/pipeline/script.rs`) |
|---|---|
| Reaching outside the script | No module resolver (`import` fails), `eval` disabled; no file, network or process access is registered |
| Reading files | Only `load(name)`, only below the pipeline's `files` folder; absolute paths and `..` are refused |
| Runaway scripts | 50 million operations per hook call, call depth 64, expression depth 128, strings ≤ 16 MiB, arrays ≤ 1 M items, maps ≤ 100 k entries |
| Unbounded state | At most 10 000 `collect` keys (the oldest settles early beyond that) and 100 000 values per `mark` set (the oldest is forgotten); quiet periods and mark lifetimes ≤ 24 h; emitted instances queue within 64 MiB per pipeline, beyond which the emitting hook waits |
| Changing what the sender sent | `on_receive` may not change the SOP Class or Instance UID and cannot `emit`; new instances come only from the later hooks |
| Repeatable output | `derived_uid([...])` gives `2.25.<SHA-256 prefix>` UIDs, so a re-sent trigger regenerates the same instances rather than duplicates |

- **State** (`assoc_push` lists, `collect` buckets, `mark` sets) is per pipeline and in memory only. Per-association lists are dropped when the association ends.
- **Parameters** come from `[frontend.scp.pipelines.params]`. When a script declares `fn parameters()`, the values are checked and defaults filled in (`params.rs`), and the config editor renders matching fields; otherwise the table is passed through as is. A problem logs a warning and the pipeline starts anyway.
- **Logging**: `print`, `log_info` and `log_warn` go to the gateway log tagged with the pipeline's AE title. The rule of §8.9 applies to scripts too: what a script logs is up to its author.
- **Credentials**: emitted instances are stored with the token of the association that triggered them; `on_settled` runs after the association is gone and stores with no client token (a relay backend falls back to its `auth_token`). Startup warns when a pipeline has `on_settled` and a relay backend has no `auth_token`.
- **Cost**: `on_receive` and `on_stored` are timed per C-STORE as the *script* phase of the `OpMeter`, shown in the Performance tab.
