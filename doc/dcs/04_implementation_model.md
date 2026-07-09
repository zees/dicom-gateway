# 4 Implementation Model

## 4.1 Application Entities and Data Flow

The DICOM Gateway contains two conceptual Application Entities that may be active simultaneously depending on configuration:

| AE Name | Role | Active When |
|---------|------|-------------|
| **DICOM-GATEWAY-SCP** | DIMSE SCP (acceptor) | `frontend.mode = "dimse"` or `"both"` |
| **DICOM-GATEWAY-HTTP** | DICOMWeb Origin Server | `frontend.mode = "dicomweb"` or `"both"` |

Both AEs share the same backend abstraction layer (BackendTrait), which dispatches operations to one of three possible backends:

| Backend | Active When |
|---------|-------------|
| DICOMWeb client (User Agent) | `backend.mode = "dicomweb"` |
| DIMSE SCU | `backend.mode = "dimse"` |
| Local Archive | `backend.mode = "archive"` (default) |

**Data flow diagram:**

```mermaid
flowchart TD
    SCU["External DICOM SCU"]
    HTTP["External HTTP Client"]

    SCP["DICOM-GATEWAY-SCP\nC-ECHO / C-FIND / C-GET\nC-MOVE / C-STORE"]
    HTTPFE["DICOM-GATEWAY-HTTP\nQIDO-RS / WADO-RS / STOW-RS"]

    BT["BackendTrait\necho / find / retrieve / store"]

    DWC["DICOMWeb Client\nQIDO-RS / WADO-RS / STOW-RS"]
    DSCU["DIMSE SCU\nC-FIND / C-GET / C-MOVE"]
    ARC["Local Archive\nSQLite + Filesystem"]

    DWS["DICOMWeb Server"]
    PACS["PACS / DICOM Node"]

    SCU -->|"DIMSE (TCP)"| SCP
    HTTP -->|"HTTP(S)"| HTTPFE
    SCP --> BT
    HTTPFE --> BT
    BT --> DWC
    BT --> DSCU
    BT --> ARC
    DWC --> DWS
    DSCU --> PACS
```

### 4.1.1 Functional Definition of DICOM-GATEWAY-SCP

The **DICOM-GATEWAY-SCP** AE is an association acceptor. It:

- Listens for inbound DICOM TCP connections on a configurable host and port (default: `0.0.0.0:11112`).
- Negotiates presentation contexts for Verification, Query/Retrieve, and Storage SOP classes.
- Dispatches each received DIMSE command to the configured backend via the BackendTrait interface.
- For C-GET: acts simultaneously as SCP (receiving C-GET-RQ) and SCU (sending C-STORE-RQ sub-operations back on the same association).
- For C-MOVE: acts as SCP (receiving C-MOVE-RQ) and opens a separate outbound DIMSE association to the specified move destination as SCU.
- Optionally uses DICOM-TLS on all inbound connections (PS3.15).

### 4.1.2 Functional Definition of DICOM-GATEWAY-HTTP

The **DICOM-GATEWAY-HTTP** AE is a DICOMWeb Origin Server. It:

- Listens for inbound HTTP(S) connections on a configurable bind address (default: `0.0.0.0:8080`).
- Exposes QIDO-RS search, WADO-RS retrieve, and STOW-RS store endpoints under a configurable base path (default: `/dicomweb`).
- Translates each HTTP request into the corresponding BackendTrait call, with the identical backend dispatch as DICOM-GATEWAY-SCP.
- Optionally uses HTTPS (TLS 1.2/1.3) using the same certificate as the DIMSE SCP frontend.

### 4.1.3 Functional Definition of DICOMWeb Backend (User Agent)

When `backend.mode = "dicomweb"`, the gateway functions as a DICOMWeb User Agent (client), connecting to a remote DICOMWeb Origin Server. It issues QIDO-RS search, WADO-RS retrieve, and STOW-RS store requests in response to BackendTrait calls from either frontend.

### 4.1.4 Functional Definition of DIMSE SCU Backend

When `backend.mode = "dimse"`, the gateway functions as a DIMSE SCU, opening outbound associations to a configured PACS. It issues C-FIND, C-GET or C-MOVE, and C-STORE operations in response to BackendTrait calls.

### 4.1.5 Functional Definition of Local Archive Backend

When `backend.mode = "archive"`, the gateway maintains a local DICOM store. Datasets are stored as DICOM Part 10 files under `{archive.dir}/{StudyInstanceUID}/{SeriesInstanceUID}/{SOPInstanceUID}.dcm` with a SQLite metadata index for queries.
