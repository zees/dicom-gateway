# 5 — Building Block View

## Level 1 — Top-level decomposition

```mermaid
graph TD
    subgraph dicom-broker binary
        FE_D[DIMSE SCP frontend]
        FE_W[DICOMWeb HTTP frontend]
        TRAIT[[BackendTrait]]
        BE_DW[DicomWeb backend]
        BE_DM[DIMSE SCU backend]
        BE_AR[LocalArchive backend]
        STATE[BrokerState]
        TUI[Terminal UI]
        CFG[Config loader]
    end

    FE_D & FE_W --> TRAIT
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

SEND-RS delivery (`execute_send`) is intentionally outside `BackendTrait` — it composes `find` + `retrieve` with outbound STOW delivery, which is transport logic that does not belong in the backend abstraction. The explicit find → per-instance retrieve loop is required because SEND-RS must report per-instance progress counters (completed/failed/remaining) back to polling clients; this cannot be done transparently if the find step is hidden inside `retrieve`.

### DIMSE SCP frontend (`src/scp/`)

Accepts TCP connections, negotiates DICOM associations, dispatches C-FIND / C-GET / C-MOVE / C-STORE / C-ECHO to backend. Optional DICOM-TLS via `tokio-rustls`. AE title and IP filtering for the archive backend.

### DICOMWeb HTTP frontend (`src/dicomweb_server/`)

`axum` router exposing QIDO-RS, WADO-RS, STOW-RS, SEND-RS, and a `/health` endpoint. Optional HTTPS. Translates HTTP requests to `BackendTrait` calls and formats responses as `multipart/related` or `application/dicom+json`.

SEND-RS (Supplement 248) is handled by the `send` sub-module: POST registers a send transaction (stored in `AppState::send_requests`) and spawns a background `tokio` task that runs `execute_send()` — a find → retrieve → STOW-to-destination pipeline. GET polls the in-memory transaction map and returns the current `SendResult` (pending 202 or terminal 200/410). The `execute_send` function operates on the concrete `Backend` type directly (not through dyn) to avoid async-trait dyn-compatibility restrictions.

### DicomWeb backend (`src/backend/dicomweb/`)

QIDO-RS queries via `reqwest`. WADO-RS streaming via channel. STOW-RS multipart POST. All over HTTPS with optional mTLS.

### DIMSE SCU backend (`src/backend/dimse/`)

Outbound DICOM associations using `dicom-ul` inside `spawn_blocking`. C-FIND, C-GET (or C-MOVE), C-STORE. Connection pool via `Semaphore`. Optional DICOM-TLS.

### LocalArchive backend (`src/archive/`)

`ArchiveStore`: SQLite (`rusqlite` bundled) for metadata, flat files for pixel data. File layout: `{dir}/{study_uid}/{series_uid}/{sop_uid}.dcm`.

### BrokerState (`src/state.rs`)

Shared `Arc<BrokerState>` holds: active SCP associations, activity counters, a 1000-entry log ring buffer, and 200-entry incoming/outgoing transfer queues. Polled by the TUI every 2 s.
