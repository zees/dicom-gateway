# 4 — Solution Strategy

## Key Decisions

| Decision | Choice | Rationale | Details |
|---|---|---|---|
| Language | Rust | Memory safety, self-contained binaries, good async and TLS ecosystem | — |
| Backend abstraction | `BackendTrait` implemented by one `Backend` enum | Frontends are backend-agnostic; a backend is a new enum variant | [ADR-01](09_architecture_decisions.md#adr-01-backendtrait-as-the-single-abstraction-boundary) |
| Push operations | Shared `execute_push` pipeline for C-MOVE, SEND-RS and archive-browser sends | find → retrieve → deliver exists once | [ADR-06](09_architecture_decisions.md#adr-06-unified-push-pipeline-for-send-rs-and-c-move) |
| Async runtime | Tokio multi-thread | Many concurrent associations and HTTP connections | — |
| DIMSE I/O | `dicom-ul` (sync) on blocking threads | `dicom-ul` is synchronous; keep it off the async executor | [ADR-02](09_architecture_decisions.md#adr-02-dicom-ul-on-blocking-threads-not-a-native-async-dimse-library) |
| DICOMweb client | Own async `reqwest` clients (QIDO/WADO/STOW) | Streaming multipart, retries, per-phase timing; `dicom-web` crate dropped | [ADR-03](09_architecture_decisions.md#adr-03-own-async-dicomweb-clients-supersedes-the-blocking-client) |
| TLS | `rustls` everywhere, one frontend `ServerConfig` builder | No OpenSSL; identical mTLS semantics on DIMSE and HTTP | [ADR-05](09_architecture_decisions.md#adr-05-shared-tls-certificate-for-both-frontends), [ADR-07](09_architecture_decisions.md#adr-07-frontend-mtls-enforced-at-the-handshake-fail-closed) |
| Authentication | JWT access control only for the archive; transparent relay for gateway backends | The gateway must not become a second, weaker authority in front of a PACS | [ADR-08](09_architecture_decisions.md#adr-08-authenticate-for-the-archive-relay-for-gateway-backends) |
| Admission control | `PeerLimiter` (per source IP) at the frontends, `FairPool` at the backends, shedding instead of queueing | One client cannot starve the others | [ADR-12](09_architecture_decisions.md#adr-12-shed-load-at-the-edge-share-backend-pools-per-operation) |
| HTTP server | `axum` + `axum-server` (rustls) | Tokio-native, type-safe routing | — |
| Config | TOML + `serde`; `toml_edit` round-trip in a shared `config_edit` library; restart on file change | One source of truth; the admin UI form and the tray's certificate dialog save through the same code | [ADR-10](09_architecture_decisions.md#adr-10-configuration-changes-apply-by-restart) |
| Observability | `GatewayState` in-process → `Snapshot` wire type → TUI, attach, tray, admin UI | One adapter, so every view shows the same state | [ADR-09](09_architecture_decisions.md#adr-09-one-snapshot-many-views) |
| UIs | `ratatui` TUI, `egui` + `tray-icon` tray app, dependency-free HTML/JS admin UI (with the config editor) served in-process | No external services, works offline | [ADR-09](09_architecture_decisions.md#adr-09-one-snapshot-many-views) |
| Archive | SQLite index + Part-10 files per instance, reconciled at startup | Files are the truth; the index can be rebuilt | [ADR-04](09_architecture_decisions.md#adr-04-sqlite-bundled-for-the-local-archive) |

## Guiding Principles

- **Frontend/backend independence.** Any frontend works with any backend that makes sense; `BackendTrait` is the only contract between them.
- **Zero external services.** Each instance is one process with an optional SQLite archive. There are no sidecars, and no internet access is needed for any UI.
- **Stream, don't buffer.** Instances flow through bounded channels (a byte-budgeted readahead) from backend to frontend. Payloads are reference-counted `Bytes`, and bytes are forwarded verbatim unless the negotiated transfer syntax forces transcoding.
- **Pass on what the backend said.** A backend failure is surfaced with a meaningful status (502 / 503 / 504, DIMSE `0xB000` / `0xC000`) rather than being flattened, so the client can react.
- **Explicit over implicit.** TLS, mTLS, AE filtering, DELETE, the change feed and the admin UI are all opt-in. Misconfigured security fails closed, while a misconfigured UI refuses only its own listener and never takes DICOM service off the air.
- **Standards first, extensions labelled.** Anything non-standard is off by default and named as such in code, config and conformance statement.
