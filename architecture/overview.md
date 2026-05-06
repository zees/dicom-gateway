# DICOM Broker — Architecture Overview

For detailed architecture documentation see the [arc42 documentation](arc42/index.md).

## System Context

The broker sits between DICOM clients (PACS workstations, viewers, modalities) and one of three backend targets. A client can speak either the DIMSE wire protocol or the DICOMWeb REST API; the broker translates on the fly regardless of which backend is configured.

```mermaid
graph LR
    subgraph Clients
        C1[DICOM client\nDIMSE]
        C2[Browser / viewer\nDICOMWeb REST]
    end

    subgraph dicom-broker
        FE_DIMSE[DIMSE SCP\nfrontend]
        FE_WEB[DICOMWeb HTTP\nfrontend]
        TRAIT[[BackendTrait]]
        BE_DW[DicomWeb\nbackend]
        BE_DIMSE[DIMSE SCU\nbackend]
        BE_ARC[LocalArchive\nbackend]
    end

    subgraph External targets
        EXT_DW[DICOMWeb server\nWADO · QIDO · STOW]
        EXT_PACS[PACS\nDIMSE]
        DISK[(SQLite + filesystem)]
    end

    C1 -->|DICOM assoc.| FE_DIMSE
    C2 -->|HTTP| FE_WEB
    FE_DIMSE --> TRAIT
    FE_WEB   --> TRAIT
    TRAIT --> BE_DW
    TRAIT --> BE_DIMSE
    TRAIT --> BE_ARC
    BE_DW    -->|WADO/QIDO/STOW| EXT_DW
    BE_DIMSE -->|C-FIND/GET/MOVE/STORE| EXT_PACS
    BE_ARC   --> DISK
```

---

## Frontend / Backend Combinations

Each frontend works with every backend. `Both` (concurrent DIMSE + HTTP) is currently restricted to the `LocalArchive` backend because both frontends must share the same store instance.

| Frontend \ Backend | DicomWeb | DIMSE SCU | LocalArchive |
|---|---|---|---|
| DIMSE SCP | ✓ | ✓ | ✓ |
| DICOMWeb HTTP | ✓ | ✓ | ✓ |
| Both (concurrent) | — | — | ✓ |

---

## BackendTrait — The Protocol Abstraction

```mermaid
classDiagram
    class BackendTrait {
        <<trait>>
        +echo() Result~()~
        +find(query FindQuery) Result~Vec~InMemDicomObject~~
        +retrieve(id InstanceId) Result~Vec~InstanceData~~
        +store(instance InstanceData) Result~()~
    }

    class Backend {
        <<enum>>
        DicomWeb
        Dimse
        LocalArchive
    }

    class DicomWebBackend {
        config Arc~DicomWebConfig~
        qido Arc~QidoClient~
        wado Arc~WadoClient~
        stow Arc~StowClient~
    }

    class DimseBackend {
        config Arc~DimseClientConfig~
        semaphore Arc~Semaphore~
    }

    class LocalArchiveBackend {
        store Arc~ArchiveStore~
    }

    class FindQuery {
        level String
        identifier InMemDicomObject
    }

    class InstanceId {
        <<enum>>
        Study: study_uid
        Series: study_uid, series_uid
        Instance: study_uid, series_uid, sop_uid
    }

    class InstanceData {
        sop_class_uid String
        sop_instance_uid String
        transfer_syntax String
        bytes Vec~u8~
    }

    BackendTrait <|.. Backend : impl
    Backend *-- DicomWebBackend : variant
    Backend *-- DimseBackend : variant
    Backend *-- LocalArchiveBackend : variant
    BackendTrait ..> FindQuery : uses
    BackendTrait ..> InstanceId : uses
    BackendTrait ..> InstanceData : uses
```

### What each backend does per operation

| Operation | DicomWeb backend | DIMSE SCU backend | LocalArchive backend |
|---|---|---|---|
| `echo` | `GET /health` then `HEAD /` | C-ECHO to remote PACS | `SELECT 1` on SQLite |
| `find` | QIDO-RS query, convert response | C-FIND (IMPLICIT_VR_LE) | SQLite SELECT with filters |
| `retrieve` | WADO-RS streaming channel | C-GET or C-MOVE per config | Read file paths from SQLite |
| `store` | STOW-RS multipart POST | Outbound C-STORE association | Write bytes + SQLite record |

> **DIMSE retrieve** uses C-GET by default; set `retrieve_method = "c_move"` and `move_aet` to use C-MOVE instead.

---

## DIMSE SCP Frontend — Association Handler

```mermaid
flowchart TD
    TCP[TCP connection\naccepted]
    OPTS[Build\nServerAssociationOptions\nStudy/Patient Root Find/Get/Move\nStorage SOP classes · Verification]
    TLS{TLS\nenabled?}
    TLSH[establish_tls]
    PLAIN[establish plain]
    AETF{AET/IP\nfilter\narchive mode}
    REJECT[Abort\nassociation]
    LOOP[Receive\nDIMSE message]
    CFIND[handle_cfind\nbackend.find]
    CGET[handle_cget\nbackend.retrieve\n+ C-STORE sub-ops]
    CMOVE[handle_cmove\nbackend.retrieve\n→ forward to dest]
    CSTORE[handle_cstore\nbackend.store]
    CECHO[handle_cecho\nbackend.echo]
    REL[A-RELEASE-RP\nclose]
    ERR[Error\nAbort]

    TCP --> OPTS --> TLS
    TLS -->|yes| TLSH --> AETF
    TLS -->|no| PLAIN --> AETF
    AETF -->|rejected| REJECT
    AETF -->|allowed| LOOP
    LOOP -->|C-FIND-RQ| CFIND --> LOOP
    LOOP -->|C-GET-RQ| CGET --> LOOP
    LOOP -->|C-MOVE-RQ| CMOVE --> LOOP
    LOOP -->|C-STORE-RQ| CSTORE --> LOOP
    LOOP -->|C-ECHO-RQ| CECHO --> LOOP
    LOOP -->|A-RELEASE-RQ| REL
    LOOP -->|A-ABORT / error| ERR
```

### C-MOVE destination resolution

```mermaid
flowchart LR
    DEST[move_destination\nfrom C-MOVE-RQ]
    RET{starts with\nRET&lt;port&gt;?}
    AUTO[auto-route to\npeer IP:port\nno TLS]
    CFG[look up in\nmove_destinations\nconfig]
    NOTFOUND[error: unknown\ndestination]
    STORE[open C-STORE\nSCU association\nforward instances]

    DEST --> RET
    RET -->|yes| AUTO --> STORE
    RET -->|no| CFG
    CFG -->|found| STORE
    CFG -->|not found| NOTFOUND
```

---

## DICOMWeb HTTP Frontend — Route Structure

```mermaid
graph LR
    subgraph HTTP routes
        HEALTH[GET /health\nbackend.echo]
        QIDO_ST[GET /studies\nbackend.find STUDY]
        QIDO_SE[GET /studies/:uid/series\nbackend.find SERIES]
        QIDO_IN[GET /studies/:uid/series/:uid/instances\nbackend.find IMAGE]
        WADO_ST[GET /studies/:uid\nbackend.retrieve Study]
        WADO_SE[GET /studies/:uid/series/:uid\nbackend.retrieve Series]
        WADO_IN[GET /studies/:uid/series/:uid/instances/:uid\nbackend.retrieve Instance]
        STOW[POST /studies\nbackend.store per instance]
        SEND_ST[POST /studies/send-requests/:tx\nexecute_send async · study scope]
        SEND_SE[POST /studies/:uid/series/send-requests/:tx\nexecute_send async · series scope]
        SEND_IN[POST /studies/:uid/series/:uid/instances/send-requests/:tx\nexecute_send async · instance scope]
        CHK[GET .../send-requests/:tx\npoll send_requests map]
    end

    subgraph Response format
        HEALTH --> R1[JSON status/error\n200 · 503]
        QIDO_ST & QIDO_SE & QIDO_IN --> R2[application/dicom+json\narray]
        WADO_ST & WADO_SE & WADO_IN --> R3[multipart/related\napplication/dicom]
        STOW --> R4[JSON succeeded/failed\n200 · 202 · 409]
        SEND_ST & SEND_SE & SEND_IN --> R5[application/dicom+json\nSendResult · 202 Accepted]
        CHK --> R6[application/dicom+json\nSendResult · 200 OK or 202 Pending]
    end
```

---

## Data Flow: Query (C-FIND / QIDO-RS)

```mermaid
sequenceDiagram
    participant CL as Client
    participant FE as Frontend
    participant BE as BackendTrait
    participant EXT as Backend target

    CL->>FE: C-FIND-RQ / GET /studies?...

    alt DIMSE SCP frontend
        FE->>FE: decode identifier dataset (IMPLICIT_VR_LE)
        FE->>FE: extract QueryRetrieveLevel
    else DICOMWeb HTTP frontend
        FE->>FE: parse HTTP query params
        FE->>FE: build identifier bytes
    end

    FE->>BE: find(FindQuery { level, identifier })

    alt DicomWeb backend
        BE->>EXT: QIDO-RS GET /studies?...
        EXT-->>BE: application/dicom+json
        BE->>BE: convert to C-FIND response datasets
    else DIMSE SCU backend
        BE->>EXT: C-FIND-RQ (IMPLICIT_VR_LE)
        EXT-->>BE: C-FIND-RSP pending × N
        EXT-->>BE: C-FIND-RSP success
    else LocalArchive backend
        BE->>EXT: SQLite SELECT with filters
        EXT-->>BE: rows → C-FIND datasets
    end

    BE-->>FE: Vec<InMemDicomObject>

    alt DIMSE SCP frontend
        loop for each match
            FE->>CL: C-FIND-RSP STATUS_PENDING + dataset
        end
        FE->>CL: C-FIND-RSP STATUS_SUCCESS
    else DICOMWeb HTTP frontend
        FE->>CL: 200 application/dicom+json array
    end
```

---

## Data Flow: Retrieve (C-GET / WADO-RS)

```mermaid
sequenceDiagram
    participant CL as Client
    participant FE as Frontend
    participant BE as BackendTrait
    participant EXT as Backend target

    CL->>FE: C-GET-RQ / GET /studies/:uid/...

    FE->>BE: retrieve(InstanceId::Study|Series|Instance)

    alt DicomWeb backend
        BE->>EXT: WADO-RS GET /studies/:uid/...
        EXT-->>BE: multipart stream of DICOM parts
        BE->>BE: decode each part → InstanceData bytes
    else DIMSE SCU backend (C-GET)
        BE->>EXT: C-GET-RQ
        EXT-->>BE: C-STORE sub-ops (one per instance)
        BE->>BE: collect → Vec<InstanceData>
    else DIMSE SCU backend (C-MOVE)
        BE->>EXT: C-MOVE-RQ → move listener
        EXT-->>BE: C-STORE to move_aet listener
        BE->>BE: collect → Vec<InstanceData>
    else LocalArchive backend
        BE->>EXT: SQLite lookup → file paths
        EXT-->>BE: bytes from filesystem
    end

    BE-->>FE: Vec<InstanceData>

    alt DIMSE SCP frontend (C-GET)
        loop for each InstanceData
            FE->>FE: do_cstore_subop_raw\n(transcode if TS mismatch)
            FE->>CL: C-STORE-RQ sub-op
            CL-->>FE: C-STORE-RSP
            FE->>CL: C-GET-RSP STATUS_PENDING
        end
        FE->>CL: C-GET-RSP final status
    else DICOMWeb HTTP frontend (WADO-RS)
        FE->>FE: build_multipart_response\nre-attach file meta header
        FE->>CL: 200 multipart/related
    end
```

---

## Data Flow: Store (C-STORE / STOW-RS)

```mermaid
sequenceDiagram
    participant CL as Client
    participant FE as Frontend
    participant BE as BackendTrait
    participant EXT as Backend target

    alt DIMSE SCP frontend
        CL->>FE: C-STORE-RQ
        FE->>FE: wrap as InstanceData\n(raw dataset bytes + TS)
    else DICOMWeb HTTP frontend
        CL->>FE: POST /studies multipart/related
        FE->>FE: parse multipart → StowInstance list\nextract study/series UIDs
    end

    loop for each instance
        FE->>BE: store(InstanceData)

        alt DicomWeb backend
            BE->>EXT: STOW-RS multipart POST
        else DIMSE SCU backend
            BE->>EXT: C-STORE-RQ (new assoc per instance)
            EXT-->>BE: C-STORE-RSP
        else LocalArchive backend
            BE->>BE: decode dataset\nextract metadata
            BE->>EXT: write bytes to disk
            BE->>EXT: INSERT INTO instances (SQLite)
        end

        BE-->>FE: Ok(())
        FE->>FE: record TransferEntry (incoming)
    end

    alt DIMSE SCP frontend
        FE->>CL: C-STORE-RSP STATUS_SUCCESS
    else DICOMWeb HTTP frontend
        FE->>CL: 200/202/409 JSON {succeeded, failed}
    end
```

---

## Data Flow: SEND-RS (Supplement 248)

A client instructs the broker to push matching instances to a third-party STOW-RS destination. No instance data flows through the client.

```mermaid
sequenceDiagram
    participant CL as Client
    participant FE as DICOMWeb HTTP frontend
    participant TX as send_requests<br/>RwLock&lt;HashMap&gt;
    participant BG as tokio background task
    participant BE as BackendTrait
    participant DST as Destination<br/>STOW-RS server

    CL->>FE: POST /studies/send-requests/{tx_uid}?destination=URL&filters
    FE->>FE: validate destination URL (400 if missing)
    FE->>TX: check for duplicate tx_uid (409 if non-expired)
    FE->>TX: register_send(tx_uid, remaining=0, status=Pending)
    FE->>BG: tokio::spawn execute_send(backend, stow_client, query)
    FE-->>CL: 202 Accepted + Retry-After:30 + SendResult{Pending}

    loop for each matching instance
        BG->>BE: find(FindQuery)
        BE-->>BG: Vec&lt;InMemDicomObject&gt;
        BG->>BE: retrieve(InstanceId::Instance)
        BE-->>BG: channel rx
        BG->>DST: STOW-RS POST (store_instance)
        DST-->>BG: 200 OK / error
        BG->>TX: try_write → update counters
    end

    BG->>TX: update_send(tx_uid, terminal SendResult)

    CL->>FE: GET /studies/send-requests/{tx_uid}
    FE->>TX: read entry
    alt still Pending
        FE-->>CL: 202 Accepted + Retry-After:30 + SendResult{Pending}
    else terminal
        FE-->>CL: 200 OK + SendResult{Success|Warning|Failure}
    else TTL expired
        FE-->>CL: 410 Gone
    end
```

**Terminal status mapping:**

| Condition | Status code | Hex |
|-----------|-------------|-----|
| All delivered without error | Success | `0x0000` |
| At least one delivered, at least one failed | Warning | `0xB000` |
| None delivered (all failed or find returned nothing) | Failure | `0xA702` |

---

## Local Archive — Internal Structure

```mermaid
graph TD
    subgraph ArchiveStore
        DB[(SQLite\ninstances table)]
        FS[Filesystem\n&lt;dir&gt;/&lt;study&gt;/&lt;series&gt;/&lt;sop&gt;.dcm]
    end

    subgraph instances table columns
        KEY[sop_instance_uid PRIMARY KEY]
        UIDS[study_instance_uid\nseries_instance_uid\nsop_class_uid]
        PT[patient_id\npatient_name\npatient_birth_date\npatient_sex]
        ST[study_date · study_time\nstudy_description\naccession_number]
        SE[series_number\nmodality\nbody_part]
        IN[instance_number\nrows · columns\ntransfer_syntax\nfile_path]
        RT[rt_label · rt_type\nreferenced_rtplan_uid\nframe_of_reference_uid]
    end

    subgraph Indexes
        IDX1[idx: study_uid]
        IDX2[idx: series_uid]
        IDX3[idx: patient_id]
        IDX4[idx: study_date]
    end

    DB --> KEY & UIDS & PT & ST & SE & IN & RT
    DB --> IDX1 & IDX2 & IDX3 & IDX4
    DB -.->|file_path| FS
```

---

## Configuration Hierarchy

```mermaid
graph TD
    CFG[config.toml\nConfig]

    CFG --> FE[frontend\nFrontendConfig]
    CFG --> BE[backend\nBackendConfig]
    CFG --> DWC[dicomweb\nDicomWebConfig]
    CFG --> DIM[dimse_client\nDimseClientConfig]
    CFG --> ARC[archive\nArchiveConfig]
    CFG --> MV[move_destinations\nVec&lt;MoveDestinationConfig&gt;\nae_title · host? · port? · send_rs_url?]
    CFG --> LOG[log\nLogConfig]

    FE --> FM[mode: Dimse · DicomWeb · Both]
    FE --> SCP[scp: ScpConfig\nae_title · host · port\nmax_pdu_length · max_associations]
    FE --> FWEB[dicomweb: DicomWebFrontendConfig\nbind_addr · path · send_request_ttl_secs]
    FE --> FTLS[tls_cert · tls_key\ntls_version_mode\ntls_dimse_enabled\ntls_dicomweb_enabled]

    BE --> BM[mode: Archive · DicomWeb · Dimse]

    DWC --> DWF[base_url\ntls_ca_cert · tls_client_cert\ntls_client_key · tls_server_name]

    DIM --> DCF[host · port\ncalling_ae_title · called_ae_title\nmax_connections\nretrieve_method: CGet · CMove\nmove_aet · move_port\ntls_*]

    ARC --> ACF[dir: PathBuf\naccept_any_aet\nallowed_callers: Vec&lt;AllowedCaller&gt;]
```

---

## Observability — BrokerState

```mermaid
graph LR
    subgraph BrokerState
        CFG2[BrokerConfig\nstatic display info]
        ASSOC[scp_assocs\nMutex&lt;Vec&lt;ScpAssocEntry&gt;&gt;\nactive DIMSE associations]
        CTR[activity counters\nAtomicU32 × 4\nhttp · scu · dw_backend · archive]
        LOGS[logs\nMutex&lt;VecDeque&lt;LogLine&gt;&gt;\nring buffer 1000 entries]
        IN[incoming\nMutex&lt;VecDeque&lt;TransferEntry&gt;&gt;\nmax 200]
        OUT[outgoing\nMutex&lt;VecDeque&lt;TransferEntry&gt;&gt;\nmax 200]
        SEQ[next_id\nAtomicU64]
    end

    subgraph Producers
        SCP[DIMSE SCP handlers]
        HTTP[DICOMWeb HTTP handlers]
        TLOG[tracing subscriber]
    end

    subgraph Consumer
        TUI[Terminal UI\nratatui]
    end

    SCP -->|push_incoming\npush_outgoing\nassoc guard RAII| BrokerState
    HTTP -->|push_incoming\npush_outgoing| BrokerState
    TLOG -->|push_log| BrokerState
    BrokerState -->|2 s poll| TUI
```

---

## Async / Blocking Boundary

The broker runs on a Tokio multi-thread runtime. DIMSE I/O and SQLite are synchronous; they are isolated behind `block_in_place` (for code already in a `spawn_blocking` context or direct handler calls) or `spawn_blocking` (for stand-alone blocking tasks).

```mermaid
graph TD
    subgraph Async executor tokio
        AH[axum HTTP handlers\nasync]
        SC[DIMSE SCP message loop\nasync outer loop]
        BC[backend.find / retrieve / store\nasync dispatch]
    end

    subgraph Blocking thread pool
        BP[spawn_blocking\nDIMSE SCU ops\nSQLite queries]
        BIP[block_in_place\nPDU send/receive\ndataset encode/decode]
    end

    AH --> BC
    SC --> BIP
    BC --> BP
    BC --> BIP
```
