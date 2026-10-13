# Concepts

## System Context

The gateway sits between DICOM clients (PACS workstations, viewers, modalities) and one of three backend targets. A client can speak either the DIMSE wire protocol or the DICOMWeb REST API; the gateway translates on the fly regardless of which backend is configured.

```mermaid
graph LR
    subgraph Clients
        C1[DICOM client\nDIMSE]
        C2[Browser / viewer\nDICOMWeb REST]
    end

    subgraph dicom-gateway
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

Each frontend works with every backend. Running both frontends simultaneously (`mode = "both"`) is restricted to the Local Archive backend because both frontends must share the same store instance.

| Frontend \ Backend | DICOMWeb | DIMSE SCU | Local Archive |
|---|---|---|---|
| DIMSE SCP | ✓ | ✓ | ✓ |
| DICOMWeb HTTP | ✓ | ✓ | ✓ |
| Both (concurrent) | — | — | ✓ |

### DICOMWeb → DICOMWeb: encoding translation

DICOMWeb has two ways to carry an instance. **Binary** sends Part-10 files (`multipart/related; type="application/dicom"`). **JSON** sends DICOM JSON from `/metadata`, with the pixel data and other large values as separate bulk data and frames; STOW-RS can take the same form. Not every client or server supports both. OHIF, for example, only uses JSON, and some archives only speak Part-10.

A DICOMWeb frontend in front of a DICOMWeb backend translates between the two. `[frontend.dicomweb] encoding` sets what clients are offered, and `[dicomweb] encoding` sets what the server speaks:

| Clients use | Server speaks | Set | The gateway |
|---|---|---|---|
| Binary | JSON only | frontend `binary` (or `both`), backend `json` | builds Part-10 from `/metadata` and bulk data; sends binary STOW-RS on as JSON STOW-RS |
| JSON | Binary only | frontend `json` (or `both`), backend `binary` | retrieves Part-10 once and serves `/metadata`, bulk data and frames from the retrieve cache; sends JSON STOW-RS on as Part-10 |
| Either | Both | same encoding on both sides | passes requests on as a proxy, adding its own TLS, service switches and observation |

The retrieve cache for a binary server is configured with `[dicomweb] retrieve_cache*`, the same keys as for a DIMSE backend. Without it, `/metadata`, bulk data and frames answer `501 Not Implemented`. The gateway does not transcode: a frame is delivered in the transfer syntax the server stored it in.

A `base_url` that points back at the gateway's own DICOMWeb listener is refused at startup.

---

## Operation Mapping

| Inbound | Outbound |
|---|---|
| C-FIND | QIDO-RS query / Local Archive lookup |
| C-GET | WADO-RS retrieve / Local Archive read |
| C-MOVE | WADO-RS / Local Archive read → C-STORE SCU to move destination |
| C-STORE | STOW-RS store / Local Archive write |
| C-ECHO | `GET /health` (fallback: `HEAD /`) |
| QIDO-RS | C-FIND / Local Archive lookup |
| WADO-RS | C-GET or C-MOVE / Local Archive read |
| STOW-RS | C-STORE / Local Archive write |

---

## The BackendTrait — Protocol Abstraction

All protocol translation goes through a single `BackendTrait` interface. The frontend never knows which backend is active; it calls `find`, `retrieve`, `store`, or `echo`, and the backend does the appropriate protocol work.

| Operation | DICOMWeb backend | DIMSE SCU backend | Local Archive backend |
|---|---|---|---|
| `echo` | `GET /health` then `HEAD /` | C-ECHO to remote PACS | `SELECT 1` on SQLite |
| `find` | QIDO-RS query | C-FIND (IMPLICIT_VR_LE) | SQLite SELECT with filters |
| `retrieve` | WADO-RS streaming | C-GET or C-MOVE per config | File paths from SQLite |
| `store` | STOW-RS multipart POST | Outbound C-STORE association | Write bytes + SQLite record |

---

## Data Flows

### Query (C-FIND / QIDO-RS)

```mermaid
sequenceDiagram
    participant CL as Client
    participant FE as Frontend
    participant BE as BackendTrait
    participant EXT as Backend target

    CL->>FE: C-FIND-RQ / GET /studies?...

    alt DIMSE SCP frontend
        FE->>FE: decode identifier dataset
        FE->>FE: extract QueryRetrieveLevel
    else DICOMWeb HTTP frontend
        FE->>FE: parse HTTP query params
        FE->>FE: build identifier bytes
    end

    FE->>BE: find(FindQuery { level, identifier })

    alt DicomWeb backend
        BE->>EXT: QIDO-RS GET /studies?...
        EXT-->>BE: application/dicom+json
    else DIMSE SCU backend
        BE->>EXT: C-FIND-RQ
        EXT-->>BE: C-FIND-RSP pending × N + success
    else LocalArchive backend
        BE->>EXT: SQLite SELECT with filters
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

### Retrieve (C-GET / WADO-RS)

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
    else DIMSE SCU backend (C-GET)
        BE->>EXT: C-GET-RQ
        EXT-->>BE: C-STORE sub-ops (one per instance)
    else DIMSE SCU backend (C-MOVE)
        BE->>EXT: C-MOVE-RQ → move listener
        EXT-->>BE: C-STORE to move_aet listener
    else LocalArchive backend
        BE->>EXT: SQLite lookup → file paths
        EXT-->>BE: bytes from filesystem
    end

    BE-->>FE: Vec<InstanceData>

    alt DIMSE SCP frontend (C-GET)
        loop for each InstanceData
            FE->>CL: C-STORE-RQ sub-op
            CL-->>FE: C-STORE-RSP
            FE->>CL: C-GET-RSP STATUS_PENDING
        end
        FE->>CL: C-GET-RSP final status
    else DICOMWeb HTTP frontend (WADO-RS)
        FE->>CL: 200 multipart/related
    end
```

### SEND-RS (Supplement 248)

A client instructs the gateway to push matching instances to a third-party STOW-RS destination. No instance data flows through the client.

```mermaid
sequenceDiagram
    participant CL as Client
    participant FE as DICOMWeb HTTP frontend
    participant TX as send_requests map
    participant BG as background task
    participant BE as BackendTrait
    participant DST as Destination STOW-RS

    CL->>FE: POST /studies/send-requests/{tx_uid}?destination=URL&filters
    FE->>TX: register (status=Pending)
    FE->>BG: spawn execute_send
    FE-->>CL: 202 Accepted + Retry-After:30 + SendResult{Pending}

    loop for each matching instance
        BG->>BE: find → retrieve → store_instance
        BG->>DST: STOW-RS POST
        BG->>TX: update counters
    end
    BG->>TX: update to terminal SendResult

    CL->>FE: GET /studies/send-requests/{tx_uid}
    FE-->>CL: 200 OK + SendResult{Success|Warning|Failure}
```

---

## C-MOVE Destination Resolution

When a C-MOVE-RQ arrives, the gateway looks up the `MoveDestination` AE title:

```mermaid
flowchart LR
    DEST[MoveDestination\nfrom C-MOVE-RQ]
    RET{starts with\nRET&lt;port&gt;?}
    AUTO[auto-route to\npeer IP:port\nno TLS]
    CFG[look up in\nmove_destinations config]
    NOTFOUND[error: unknown\ndestination]
    STORE[open C-STORE SCU\nforward instances]

    DEST --> RET
    RET -->|yes| AUTO --> STORE
    RET -->|no| CFG
    CFG -->|found| STORE
    CFG -->|not found| NOTFOUND
```

The `RET<port>` convention (e.g., `RET11112`) lets a client pull to itself without any gateway-side configuration: the gateway routes back to the requesting peer's IP on the given port.

---

## Local Archive — Internal Structure

```mermaid
graph TD
    subgraph ArchiveStore
        DB[(SQLite\ninstances table)]
        FS[Filesystem\n&lt;dir&gt;/&lt;study&gt;/&lt;series&gt;/&lt;sop&gt;.dcm]
    end

    DB -.->|file_path| FS
```

The SQLite `instances` table holds patient, study, series, and instance metadata plus a `file_path` column pointing to the stored `.dcm` file. Indexes exist on `study_uid`, `series_uid`, `patient_id`, and `study_date` to support efficient C-FIND / QIDO-RS queries. The `instance_attrs` table keeps attributes read from the files for instance-level queries (below).

### Queries on the local archive

Study and series searches are answered from the `instances` table. They match on the attributes it has columns for — at study level Patient's Name, Patient ID, Birth Date, Sex, Study Date and Time, Accession Number, Study Description, Study ID, Study Instance UID, Referring Physician's Name, Modality and Modalities in Study; at series level Study and Series Instance UID, Patient's Name and ID, Modality, Series Description, Number, Date and Time, and the Performed Procedure Step start date and time. A value on any other attribute is **refused** rather than ignored: ignoring it would answer with every study, and the client could not tell. An empty attribute the archive does not have is simply left out of the answer.

Instance searches can use **any attribute of the stored instances**, including sequences — for example the RT Doses that reference one structure set:

```
findscu -S -aec GATEWAY host 11112 -k 0008,0052=IMAGE -k 0020,000D=<study> \
    -k 0020,000E=<dose series> -k "300C,0060[0].0008,1155=<structure set UID>"
```

```
GET /dicomweb/studies/<study>/series/<series>/instances?300C0060.00081155=<uid>&includefield=300C0002
```

An attribute without a column is read from the instance's file the first time a search needs it and kept in the database, so the next search on it is answered without opening the file. Elements larger than 64 KB, such as a structure set's ROI Contour Sequence, are read from the file each time instead of being kept. Storing an instance again, deleting it and a patient change drop what was kept for it.

Such a search must name **one series or one instance** (a single Series or SOP Instance UID, no wildcards); otherwise it is refused, whether or not the values happen to be known already. This keeps the file reads to one series. Patient and study attributes in an instance search are read from the file too. The attributes a QIDO-RS instance search returns by default (Rows, Columns, Number of Frames, Bits Allocated) are indexed, so a plain instance search reads no file.

A refused C-FIND fails with status `0xC000` and an Error Comment naming the attribute; a refused QIDO-RS search gets `400` with the same text. The full rules are in the DICOM Conformance Statement, section 9.4.

---

## Configuration Hierarchy

```mermaid
graph TD
    CFG[config.toml]

    CFG --> FE[frontend]
    CFG --> BE[backend]
    CFG --> DWC[dicomweb]
    CFG --> DIM[dimse_client]
    CFG --> ARC[archive]
    CFG --> MV["[[move_destinations]]"]
    CFG --> AUTH[auth]
    CFG --> LOG[log]

    FE --> FM["mode: dimse · dicom_web · both"]
    FE --> SCP["[frontend.scp]"]
    FE --> FWEB["[frontend.dicomweb]"]
    FE --> FTLS["tls_cert / tls_key / tls_version_mode"]

    BE --> BM["mode: archive · dicom_web · dimse"]
```
