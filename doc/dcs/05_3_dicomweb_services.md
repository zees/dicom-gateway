# 5.3 DICOM Web Services

## 5.3.1 URI Web Service (WADO-URI)

Not implemented.

## 5.3.2 Studies Web Service

The Studies Web Service (QIDO-RS, WADO-RS, STOW-RS) is implemented in both the User Agent role (DICOMWeb backend) and the Origin Server role (DICOMWeb HTTP frontend).

### 5.3.2.1 Supported Web Media Types

#### 5.3.2.1.1 DICOM Media Types

| Media Type | User Agent (client) | Origin Server (server) |
|-----------|--------------------|-----------------------|
| `application/dicom` | Sent (STOW-RS request parts) | Accepted (STOW-RS request parts); returned (WADO-RS response parts) |
| `application/dicom+json` | Requested (QIDO-RS Accept header) | Returned (QIDO-RS responses) |
| `multipart/related; type="application/dicom"` | Parsed (WADO-RS responses) | Returned (WADO-RS responses) |

#### 5.3.2.1.2 DICOM Bulk Data Media Type

Not implemented.

#### 5.3.2.1.3 Supported Rendered Media Types

Not implemented.

### 5.3.2.2 Retrieve Transaction (WADO-RS)

#### 5.3.2.2.1 User Agent

The broker sends HTTP GET requests to the upstream DICOMWeb server for study, series, or instance retrieval. The `Accept` header is not explicitly set; default server behaviour is assumed.

| Resource | HTTP Method | URL Pattern |
|----------|-------------|-------------|
| Study | GET | `{base_url}/studies/{StudyInstanceUID}` |
| Series | GET | `{base_url}/studies/{study}/series/{series}` |
| Instance | GET | `{base_url}/studies/{study}/series/{series}/instances/{sop}` |

The response body is a `multipart/related` stream. Each part is parsed as a DICOM Part 10 file. The SOPClassUID, SOPInstanceUID, and TransferSyntaxUID are taken from the File Meta Information. The dataset is re-encoded in Explicit VR Little Endian for internal use.

#### 5.3.2.2.2 Origin Server

The broker exposes the following WADO-RS endpoints under the configured base path (default `/dicomweb`):

| Resource | HTTP Method | URL Pattern |
|----------|-------------|-------------|
| Study | GET | `{path}/studies/{StudyInstanceUID}` |
| Series | GET | `{path}/studies/{study}/series/{series}` |
| Instance | GET | `{path}/studies/{study}/series/{series}/instances/{sop}` |

**Response:** `multipart/related; type="application/dicom"` with a fixed boundary string. Each DICOM part includes a `Content-Type: application/dicom` part header and a `Content-Length` field. Instances are serialized as complete DICOM Part 10 files in the transfer syntax in which they are stored.

**Status codes:**

| HTTP Status | Condition |
|-------------|-----------|
| 200 OK | One or more instances returned |
| 204 No Content | No instances found for the requested scope |
| 500 Internal Server Error | Backend retrieve failure |

**Limitations:** Transfer syntax negotiation via the `Accept` header is not implemented. Metadata-only (`/metadata`), bulk data, and frame-level retrieval are not implemented.

### 5.3.2.3 Store Transaction (STOW-RS)

#### 5.3.2.3.1 User Agent

The broker sends individual instances to the upstream DICOMWeb server as:

```
POST {base_url}/studies
Content-Type: application/dicom
```

The body is the raw dataset bytes as received from the frontend. The server's response status is checked; any non-2xx response is treated as a store failure.

#### 5.3.2.3.2 Origin Server

The broker accepts `POST {path}/studies` requests.

**Request:** `Content-Type: multipart/related; type="application/dicom"; boundary=<boundary>`

Each part must be a complete DICOM Part 10 file (with File Meta Information). SOPClassUID, SOPInstanceUID, StudyInstanceUID, and SeriesInstanceUID are extracted from each file before forwarding to the backend.

**Response:**

| HTTP Status | Condition |
|-------------|-----------|
| 200 OK | All instances stored successfully |
| 202 Accepted | Partial success (some failed) |
| 400 Bad Request | No parseable instances in request body, or missing boundary |
| 409 Conflict | All instances failed to store |

Response body: `application/json` object `{"succeeded": [...UIDs...], "failed": [...UIDs...]}`.

**Limitations:** The `POST /studies/{studyInstanceUID}` variant is not implemented. XML media type (`application/dicom+xml`) is not accepted.

### 5.3.2.4 Search Transaction (QIDO-RS)

#### 5.3.2.4.1 User Agent

The broker sends HTTP GET requests with filter parameters encoded as URL query string parameters in the 8-digit DICOM tag format (`{group:04X}{element:04X}={value}`, e.g., `00100020=P001`). The `Accept: application/dicom+json` header is included.

| Resource | HTTP Method | URL Pattern |
|----------|-------------|-------------|
| Studies | GET | `{base_url}/studies[?filters]` |
| Series (with study UID) | GET | `{base_url}/studies/{uid}/series[?filters]` |
| Series (without study UID) | GET | `{base_url}/series[?filters]` |
| Instances (with study + series) | GET | `{base_url}/studies/{study}/series/{series}/instances[?filters]` |
| Instances (without UIDs) | GET | `{base_url}/instances[?filters]` |

The JSON response array is parsed; each element is deserialized into a `InMemDicomObject`. The `QueryRetrieveLevel` attribute is inserted before returning results to the frontend.

#### 5.3.2.4.2 Origin Server

The broker exposes the following QIDO-RS search endpoints:

| Resource | HTTP Method | URL Pattern |
|----------|-------------|-------------|
| Studies | GET | `{path}/studies` |
| Series | GET | `{path}/studies/{StudyInstanceUID}/series` |
| Instances | GET | `{path}/studies/{study}/series/{series}/instances` |

**Query parameters accepted:**

*Study level:*

| Parameter | Tag | VR |
|-----------|-----|----|
| `StudyDate` | (0008,0020) | DA |
| `StudyTime` | (0008,0030) | TM |
| `AccessionNumber` | (0008,0050) | SH |
| `ModalitiesInStudy` | (0008,0061) | CS |
| `ReferringPhysicianName` | (0008,0090) | PN |
| `StudyDescription` | (0008,1030) | LO |
| `PatientName` | (0010,0010) | PN |
| `PatientID` | (0010,0020) | LO |
| `StudyInstanceUID` | (0020,000D) | UI |
| `StudyID` | (0020,0010) | SH |

*Series level (in addition to study UID from path):*

| Parameter | Tag | VR |
|-----------|-----|----|
| `Modality` | (0008,0060) | CS |
| `SeriesDescription` | (0008,103E) | LO |
| `SeriesInstanceUID` | (0020,000E) | UI |
| `SeriesNumber` | (0020,0011) | IS |
| `PerformedProcedureStepStartDate` | (0040,0244) | DA |

*Instance level (in addition to study + series UIDs from path):*

| Parameter | Tag | VR |
|-----------|-----|----|
| `SOPClassUID` | (0008,0016) | UI |
| `SOPInstanceUID` | (0008,0018) | UI |
| `InstanceNumber` | (0020,0013) | IS |

**Response:** `200 OK` with `Content-Type: application/dicom+json`; JSON array of DICOM attribute objects.

**Limitations:** Pagination (`limit`, `offset`), `includefield`, and `fuzzymatching` query parameters are not implemented. All matches are returned in a single response.

## 5.3.3 – 5.3.8

Not implemented. (Worklist, Non-Patient Instance, Storage Commitment, Modality SPS/MPPS web services are not implemented.)
