# 8 — Crosscutting Concepts

## TLS

All four network paths (DIMSE inbound, DICOMWeb inbound, DICOMWeb outbound, DIMSE outbound) support TLS independently via `rustls`. A single PEM certificate + key enables TLS on both frontends simultaneously; a shared `frontend.tls_client_ca` with per-listener `tls_client_auth_*` modes (`off`/`optional`/`required`) adds inbound client-certificate authentication (mTLS), enforced at the handshake by a shared `ServerConfig` builder (`src/frontend_tls.rs`). Each backend has its own TLS knobs (SNI, CA, mTLS). See [../configuration.md — TLS reference](../configuration.md#tls-reference).

## Async / Blocking boundary

The gateway runs on a Tokio multi-thread runtime. DIMSE I/O (`dicom-ul`) and SQLite (`rusqlite`) are synchronous and are isolated behind `spawn_blocking` or `block_in_place`. Axum handlers and backend dispatch are fully async.

```
Async executor (Tokio)
  ├── axum HTTP handlers
  ├── DIMSE SCP outer loop
  └── BackendTrait dispatch
        └── spawn_blocking / block_in_place
              ├── DIMSE SCU ops (dicom-ul)
              └── SQLite queries (rusqlite)
```

## Logging and Observability

- `tracing` crate for structured logging throughout.
- Log level and optional file output configured via `[log]` in `config.toml`.
- `GatewayState` captures the last 1000 log lines and last 200 incoming/outgoing transfers in memory ring buffers, polled by the TUI every 2 s.
- No patient-identifying values are logged; only DICOM tags, UIDs, and counts.

## Error Handling

- All backend errors propagate via `anyhow::Error` and are mapped to DICOM status codes at the frontend.
- A failed sub-operation in C-GET or STOW-RS is reported per-instance; partial success is supported.
- Association errors close the connection cleanly with A-ABORT.

## Configuration

Single TOML file, loaded once at startup. All config is strongly typed via `serde`. Unknown keys produce a warning but do not prevent startup. See [../configuration.md](../configuration.md).

## Security

- TLS is opt-in per interface; plain connections are allowed by default for backward compatibility.
- AE title / IP allowlisting available for the archive backend.
- Optional JWT Bearer token authentication (`[auth]` config section) enforced on both frontends. Validated tokens are forwarded to the backend transparently (Bearer header for DICOMWeb, PS3.7 User Identity sub-item for DIMSE). Only SHA-256 hashes of tokens are stored; plaintext tokens are never persisted.
- `RET<port>` auto-routing never uses TLS; the destination is always the IP of the calling AE, so data cannot be redirected to an arbitrary third party.
