# 5 — Building Block View

## Level 1 — Top-level decomposition

```mermaid
graph TD
    subgraph dicom-gateway binary
        FE_D[DIMSE SCP frontend]
        FE_W[DICOMWeb HTTP frontend]
        PUSH[Push pipeline]
        TRAIT[[BackendTrait]]
        BE_DW[DicomWeb backend]
        BE_DM[DIMSE SCU backend]
        BE_AR[LocalArchive backend]
        STATE[GatewayState]
        TUI[Terminal UI]
        CFG[Config loader]
    end

    FE_D & FE_W --> PUSH
    FE_D & FE_W --> TRAIT
    PUSH --> TRAIT
    TRAIT --> BE_DW & BE_DM & BE_AR
    FE_D & FE_W --> STATE
    STATE --> TUI
    CFG --> FE_D & FE_W & BE_DW & BE_DM & BE_AR
```

## Level 2 — Key modules

### BackendTrait

The central abstraction. All frontends call only these four operations:

| Method | Description |
|---|---|
| `echo()` | Liveness check |
| `find(FindQuery)` | Query at study / series / instance level |
| `retrieve(InstanceId)` | Fetch one or more instances |
| `store(InstanceData)` | Persist one instance |

SEND-RS and C-MOVE delivery are both handled by the shared `execute_push` pipeline (`src/push.rs`) — intentionally outside `BackendTrait`. The pipeline composes `find` + `retrieve` with outbound delivery (STOW-RS or C-STORE), which is transport logic that does not belong in the backend abstraction. The explicit find → per-instance retrieve loop is required because SEND-RS must report per-instance progress counters (completed/failed/remaining) back to polling clients; this cannot be done transparently if the find step is hidden inside `retrieve`.

### DIMSE SCP frontend (`src/scp/`)

Accepts TCP connections, negotiates DICOM associations, dispatches C-FIND / C-GET / C-MOVE / C-STORE / C-ECHO to backend. C-MOVE delegates to `execute_push` (`src/push.rs`) with a `PushDelivery::DimseCStore` target — the C-MOVE identifier dataset acts as a synthetic single-element scope that the pipeline resolves through `backend.retrieve()`. Optional DICOM-TLS via `tokio-rustls`. AE title and IP filtering for the archive backend.

### DICOMWeb HTTP frontend (`src/dicomweb_server/`)

`axum` router exposing QIDO-RS, WADO-RS, STOW-RS, SEND-RS, and a `/health` endpoint. Optional HTTPS. Translates HTTP requests to `BackendTrait` calls and formats responses as `multipart/related` or `application/dicom+json`.

SEND-RS (Supplement 248) is handled by the `send` sub-module: POST registers a send transaction (stored in `AppState::send_requests`) and spawns a background `tokio` task that runs `execute_send()` — a thin wrapper that calls `backend.find()` then delegates to the shared `execute_push` pipeline. GET polls the in-memory transaction map and returns the current `SendResult` (pending 202 or terminal 200/410). `execute_send` operates on the concrete `Backend` type directly (not through dyn) to avoid async-trait dyn-compatibility restrictions.

### Push pipeline (`src/push.rs`)

Shared find → retrieve → deliver pipeline used by both SEND-RS and C-MOVE. `execute_push` accepts a slice of DICOM scope objects (study / series / instance datasets), a `PushDelivery` target, and a progress callback.

| Delivery target | Strategy |
|---|---|
| `PushDelivery::StowRs` | Streaming: each retrieved instance is forwarded immediately via STOW-RS as it arrives from the retrieve channel |
| `PushDelivery::DimseCStore` | Drain-first: all instances are collected before opening the outbound C-STORE association, so the exact SOP-class list is known for presentation-context negotiation; no connection is opened if the retrieve returns nothing |

### DicomWeb backend (`src/backend/dicomweb/`)

QIDO-RS queries via `reqwest`. WADO-RS streaming via channel. STOW-RS multipart POST. All over HTTPS with optional mTLS.

### DIMSE SCU backend (`src/backend/dimse/`)

Outbound DICOM associations using `dicom-ul` inside `spawn_blocking`. C-FIND, C-GET (or C-MOVE), C-STORE. Connection pool via `Semaphore`. Optional DICOM-TLS.

### LocalArchive backend (`src/archive/`)

`ArchiveStore`: SQLite (`rusqlite` bundled) for metadata, flat files for pixel data. File layout: `{dir}/{study_uid}/{series_uid}/{sop_uid}.dcm`.

### GatewayState (`src/state.rs`)

Shared `Arc<GatewayState>` holds: active SCP associations, activity counters, a 1000-entry log ring buffer, and 200-entry incoming/outgoing transfer queues. Polled by the TUI every 2 s.
