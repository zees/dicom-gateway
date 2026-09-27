# 3 — Context and Scope

## Business Context

```mermaid
graph LR
    subgraph Clients
        C1["DICOM client<br/>(modality / PACS / TPS / AE)"]
        C2["DICOMweb client<br/>(viewer / AI app / browser)"]
        C3["FHIR client<br/>(EMR / workflow engine)"]
    end

    GW["dicom-gateway"]

    subgraph Backends["Backends (exactly one per instance)"]
        E1["DICOMweb server<br/>(VNA / cloud PACS)"]
        E2["Legacy PACS<br/>(DIMSE only)"]
        E3["Local archive<br/>(SQLite + filesystem)"]
    end

    subgraph Outbound targets
        MV["C-MOVE destination AE"]
        SND["SEND-RS / archive-browser<br/>send target"]
        FS["Remote FHIR server"]
        HOOK["FHIR subscriber<br/>(rest-hook URL)"]
    end

    OP["Operator"]

    C1 <-->|"query / retrieve / store"| GW
    C2 <-->|"query / retrieve / store / send"| GW
    C3 <-->|"search Patient, ImagingStudy;<br/>subscribe"| GW
    GW <--> E1 & E2 & E3
    GW -->|"C-STORE"| MV
    GW -->|"STOW-RS / C-STORE"| SND
    GW -->|"Patient / ImagingStudy upsert"| FS
    GW -->|"notification"| HOOK
    OP -->|"config, service control,<br/>observation"| GW
```

| Partner | Exchanges |
|---|---|
| DICOM client | Queries (C-FIND), retrieves (C-GET, C-MOVE), stores (C-STORE), verification (C-ECHO) |
| DICOMweb client | QIDO-RS, WADO-RS (instances, metadata, bulk data, frames), STOW-RS, SEND-RS; with the archive also DELETE and `/changes` |
| FHIR client | Patient / ImagingStudy read and search, Subscription CRUD (archive only) |
| DICOMweb server / PACS | The same operations, translated into the backend's protocol |
| Local archive | Everything is served locally; there is no upstream |
| C-MOVE destination | Receives C-STORE sub-operations. It is looked up in `[[move_destinations]]` or auto-routed with `RET<port>`. |
| SEND-RS / browser send target | Receives STOW-RS or C-STORE pushes; for SEND-RS the requester supplies the URL |
| Remote FHIR server | Receives Patient / ImagingStudy create/update after each archive store (`[fhir] mode = "remote"`), optionally with OAuth client credentials |
| FHIR subscriber | Receives rest-hook POSTs; the requester supplies the URL |
| Operator | Edits the config (admin UI, or the file via the tray's Edit; certificates via the tray), controls the service (tray, `dicom-gateway service`), watches it (TUI, `attach`, admin UI) |

## Technical Context

```mermaid
graph LR
    subgraph Network
        C1["DIMSE SCU"]
        C2["HTTP client"]
        BR["Browser"]
    end

    subgraph gateway["dicom-gateway process"]
        SCP["DIMSE SCP<br/>:11112 / :2762"]
        HTTP["DICOMweb + FHIR<br/>HTTP(S) :8080"]
        ADM["Admin UI<br/>127.0.0.1:8443"]
        ABR["Archive browser<br/>127.0.0.1:8090"]
        OBS["Observe socket<br/>(unix socket / named pipe)"]
        MVL["C-MOVE listener<br/>(dimse_client move_port)"]
    end

    subgraph Host
        CFG["config.toml"]
        ARC[("archive dir<br/>+ SQLite")]
        LOG["logs/"]
        TRAY["dicom-gateway-tray"]
        ATT["dicom-gateway attach"]
    end

    C1 -->|"TCP, DICOM-TLS opt., mTLS opt."| SCP
    C2 -->|"HTTP/HTTPS, mTLS opt., Bearer JWT"| HTTP
    BR -->|"HTTP/HTTPS + session login"| ADM
    BR -->|"HTTP, loopback, no login"| ABR
    TRAY & ATT -->|"owner-only local IPC"| OBS
    TRAY -->|"certificates, open in editor"| CFG
    ADM -->|"read / write"| CFG
    gateway -->|"watches mtime"| CFG
    gateway --> ARC & LOG
```

| Interface | Direction | Protocol / format | Standard / reference |
|---|---|---|---|
| DIMSE SCP | Inbound | TCP, DICOM-TLS optional, client-cert auth optional, User Identity (JWT, type 5) optional | PS3.7, PS3.8, PS3.15 |
| DICOMweb HTTP(S) | Inbound | HTTP/1.1, HTTPS optional, mTLS optional, Bearer JWT | PS3.18; OpenAPI in `doc/openapi.yaml` |
| DICOMweb non-standard | Inbound | `DELETE {mount}/studies/…`, `GET {mount}/changes` | Documented in `doc/dcs/` |
| FHIR R4 | Inbound | Mounted on the DICOMweb listener under `[fhir] path` (`/fhir`) | FHIR R4 |
| Admin UI | Inbound | HTTP(S) + server-sent events, session cookie, JSON API (`/api/snapshot`, config) | — |
| Archive browser | Inbound | HTTP, QIDO-RS subset + send endpoints | — |
| Observe endpoint | Local | Unix domain socket / Windows named pipe, JSON snapshots | `src/observe_client/protocol.rs` |
| DICOMweb backend | Outbound | HTTPS (mTLS optional), Bearer relayed or `auth_token` fallback | PS3.18 (QIDO-RS, WADO-RS, STOW-RS) |
| DIMSE backend | Outbound | TCP, DICOM-TLS optional, User Identity relayed | PS3.7, PS3.15 |
| C-MOVE listener | Inbound (backend-owned) | C-STORE sub-operations from the PACS answering a C-MOVE | PS3.4 C.4.2 |
| C-STORE / STOW-RS push | Outbound | C-MOVE, SEND-RS and archive-browser deliveries | PS3.4, PS3.18 |
| FHIR push / rest-hook | Outbound | HTTPS, OAuth client credentials optional | FHIR R4 Subscription (rest-hook) |
| Config file | Local | TOML, watched for changes | [Configuration reference](../../doc/manual/03_configuration_reference.md) |
| Logs | Local | stdout / rotated files / journal | [Operations](../../doc/manual/06_operations.md) |

## Supported frontend × backend combinations

| Frontend \ Backend | DICOMweb | DIMSE SCU | Local archive |
|---|---|---|---|
| DIMSE SCP (`mode = "dimse"`) | ✓ | ✓ | ✓ |
| DICOMweb HTTP (`mode = "dicom_web"`) | ✓ (encoding translation) | ✓ | ✓ |
| Both (`mode = "both"`) | — | — | ✓ |
| FHIR (`[fhir]`) | — | — | ✓ |

DICOMweb → DICOMweb translates between the two DICOMweb instance encodings (ADR-20, plan 30). A frontend offering binary in front of a JSON-only server makes Part-10 from `/metadata` and bulk data, and turns binary STOW-RS into JSON STOW-RS. A frontend offering JSON in front of a binary-only server serves `/metadata`, bulk data and frames from the retrieve cache, and turns JSON STOW-RS into binary STOW-RS. With the same encoding on both sides the gateway is a plain proxy, which is allowed on purpose.
