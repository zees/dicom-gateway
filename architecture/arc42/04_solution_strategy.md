# 4 — Solution Strategy

## Key Decisions

| Decision | Choice | Rationale |
|---|---|---|
| Language | Rust | Memory safety, single binary, good async and TLS ecosystem |
| Backend abstraction | `BackendTrait` + `Backend` enum | Frontend code is backend-agnostic; adding a backend requires only a new enum variant |
| Async runtime | Tokio multi-thread | Handles many concurrent DICOM associations and HTTP connections efficiently |
| DIMSE I/O | `dicom-ul` (synchronous) inside `spawn_blocking` | `dicom-ul` is synchronous; isolating it avoids blocking the async executor |
| TLS | `rustls` (via `tokio-rustls` and `reqwest`) | No OpenSSL; works on all target platforms without dynamic linking |
| HTTP server | `axum` | Ergonomic, Tokio-native, type-safe routing |
| Config | TOML + `serde` | Human-editable, well-typed, single file |
| Observability | Shared `GatewayState` (`Arc<Mutex<…>>`) + `tracing` subscriber | TUI and logs both read from the same in-process ring buffers |
| TUI | `ratatui` | Terminal UI without external process; live view of associations and transfers |

## Guiding Principles

- **Frontend/backend independence** — any frontend works with any backend; the `BackendTrait` is the only contract between them.
- **Zero external services** — the gateway is a single binary with an optional SQLite archive; no sidecar processes required.
- **Explicit over implicit** — TLS is opt-in per interface; AE filtering is opt-in; all defaults are safe but permissive.
