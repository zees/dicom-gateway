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
| `application/dicom+json` | Requested (QIDO-RS Accept header, WADO-RS metadata) | Returned (QIDO-RS, WADO-RS metadata, STOW-RS responses); accepted (JSON STOW-RS parts) |
| `multipart/related; type="application/dicom"` | Parsed (WADO-RS responses) | Returned (WADO-RS responses) |
| `multipart/related; type="application/dicom+json"` | — | Accepted (JSON STOW-RS requests) |
| `application/dicom+xml` | — | Not supported: 406 for `Accept`, 415 for a STOW-RS `Content-Type` |

#### 5.3.2.1.2 DICOM Bulk Data Media Type

Bulk data and frames are sent **as stored**; the gateway does not transcode.

| Media Type | Origin Server |
|-----------|---------------|
| `application/octet-stream` | Native (uncompressed) bulk data and frames, labelled `transfer-syntax=1.2.840.10008.1.2.1`. Also compressed frames, when the `Accept` range carries `transfer-syntax=*` or the stored UID |
| `image/jpeg` | JPEG Baseline, Extended and Lossless frames |
| `image/jls` | JPEG-LS frames |
| `image/jp2`, `image/jpx` | JPEG 2000 frames |
| `image/jphc` | HTJ2K frames |
| `image/dicom-rle` | RLE Lossless frames |
| `video/mpeg`, `video/mp4` | MPEG-2 and MPEG-4 / HEVC pixel data |

Each part's `Content-Type` carries `transfer-syntax=<uid>`. The default (no `Accept`, or `application/octet-stream` without `transfer-syntax`) means Explicit VR Little Endian; compressed data asked for that way is answered **406 Not Acceptable**, the body naming the stored transfer syntax. `*/*` receives the data as stored.

Received in a JSON STOW-RS, native bulk data is `application/octet-stream`; compressed pixel data is one part per frame in its compressed media type, the transfer syntax taken from the part's `transfer-syntax` parameter, else the default of the media type.

#### 5.3.2.1.3 Supported Rendered Media Types

Not implemented.

#### 5.3.2.1.4 Encoding switches

`[frontend.dicomweb] encoding` limits the Origin Server to Part-10 (`"binary"`: no metadata, bulk data or frames, JSON STOW-RS 415) or to DICOM JSON (`"json"`: WADO-RS instance retrieve 406, binary STOW-RS 415); the default `"both"` offers both. `[dicomweb] encoding = "json"` makes the User Agent retrieve through `…/metadata` and bulk data and store through JSON STOW-RS, converting each instance to and from Part-10 (default `"binary"`).

With a DICOMweb frontend and a DICOMweb backend, the two switches combine into a translation between encodings:

| Origin Server offers | User Agent `encoding` | WADO-RS instance retrieve | Metadata, bulk data, frames | Binary STOW-RS | JSON STOW-RS |
|---|---|---|---|---|---|
| binary | `json` | built from `/metadata` + bulk data | — | sent as JSON STOW-RS | — |
| binary | `binary` | passed through | — | passed through | — |
| json | `binary` | — | from the retrieve cache | — | converted to Part-10, sent as binary STOW-RS |
| json | `json` | — | passed through, `BulkDataURI`s rewritten | — | converted to Part-10, sent as JSON STOW-RS |
| both | either | as above | as above | as above | as above |

QIDO-RS is re-issued at the User Agent with the same filters and `includefield`s, in tag form. No transcoding takes place.

### 5.3.2.2 Retrieve Transaction (WADO-RS)

#### 5.3.2.2.1 User Agent

The gateway sends HTTP GET requests to the upstream DICOMWeb server for study, series, or instance retrieval. The `Accept` header is not explicitly set; default server behaviour is assumed.

| Resource | HTTP Method | URL Pattern |
|----------|-------------|-------------|
| Study | GET | `{base_url}/studies/{StudyInstanceUID}` |
| Series | GET | `{base_url}/studies/{study}/series/{series}` |
| Instance | GET | `{base_url}/studies/{study}/series/{series}/instances/{sop}` |

The response body is a `multipart/related` stream. Each part is parsed as a DICOM Part 10 file. The SOPClassUID, SOPInstanceUID, and TransferSyntaxUID are taken from the File Meta Information. The dataset is re-encoded in Explicit VR Little Endian for internal use.

#### 5.3.2.2.2 Origin Server

The gateway exposes the following WADO-RS endpoints under the configured base path (default `/dicomweb`):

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

**Metadata, bulk data and frames** (PS3.18 §10.4), what browser viewers such as OHIF load:

| Resource | HTTP Method | URL Pattern |
|----------|-------------|-------------|
| Study metadata | GET | `{path}/studies/{study}/metadata` |
| Series metadata | GET | `{path}/studies/{study}/series/{series}/metadata` |
| Instance metadata | GET | `{path}/studies/{study}/series/{series}/instances/{sop}/metadata` |
| Bulk data | GET | `{path}/studies/{study}/series/{series}/instances/{sop}/bulkdata/{tag path}` |
| Frames | GET | `{path}/studies/{study}/series/{series}/instances/{sop}/frames/{list}` |

- `/metadata` returns `application/dicom+json`: a JSON array, one dataset per instance. Pixel data, float pixel data and every binary (OB, OD, OF, OL, OV, OW, UN) value longer than 1 KiB, at any depth, is a `BulkDataURI`; shorter binary values are `InlineBinary`. DS and IS are JSON numbers, so a value's formatting is not kept (`"1.50"` is `1.5`). Specific Character Set is sent as `ISO_IR 192`, since every JSON string is UTF-8. The array is streamed: once the first instance has been sent, a failure truncates the body without its closing `]`, so the client sees invalid JSON rather than a short array.
- `BulkDataURI`s are absolute. Their base is `[frontend.dicomweb] public_url` when set, otherwise the listener's scheme, the request's `Host` and the mount path. A `Host` that is not `host[:port]` is answered 400.
- The tag path of a bulk data URI is `7FE00010` at top level and `00540016/0/00181072` inside a sequence item (tag / item index / tag). A path that does not parse is 400, one that names no bulk value 404.
- The frame list is comma-separated and 1-based: frame `0` is 400, a frame beyond NumberOfFrames 404. Native frames are sliced from the pixel data (Rows × Columns × SamplesPerPixel × BitsAllocated / 8 each); encapsulated frames are found through the Extended Offset Table, the Basic Offset Table, one fragment per frame, or — for a single frame — all fragments, in that order.
- The bulk data of encapsulated pixel data is its frames, one part each.
- Responses are `multipart/related`, one part per value or frame. A client asking for the single-part type itself (`Accept: application/octet-stream`) receives the bare value, as long as it is one part.

Through a **DIMSE backend**, `/metadata` retrieves the whole scope by C-GET into a short-lived cache (`[dimse_client] retrieve_cache`), from which the bulk data and frame requests that follow are served, as is a WADO-RS retrieve of a scope `/metadata` retrieved completely. An entry is served only to requests with the same bearer token as the one that filled it. Without the cache these resources answer 501. Through the local archive, they are read from the stored file.

Through a **DICOMweb backend** (plan 30), they depend on `[dicomweb] encoding`. With `"json"` they are passed through, and every `BulkDataURI` under the backend's `base_url` is rewritten to `{path}/bulkdata-relay/…` so that the client never contacts the backend; URIs on other origins are passed on unchanged. With `"binary"` the backend has no `/metadata` to pass through: the scope is retrieved as Part-10 into the same kind of cache (`[dicomweb] retrieve_cache`), which exists only when `[frontend.dicomweb] encoding` offers JSON. Without the cache these resources answer 501 and the capabilities document leaves them out.

### 5.3.2.3 Store Transaction (STOW-RS)

#### 5.3.2.3.1 User Agent

The gateway sends individual instances to the upstream DICOMWeb server as:

```
POST {base_url}/studies
Content-Type: application/dicom
```

The body is the raw dataset bytes as received from the frontend. The server's response status is checked; any non-2xx response is treated as a store failure.

#### 5.3.2.3.2 Origin Server

The gateway accepts `POST {path}/studies` requests.

**Request:** `Content-Type: multipart/related; type="application/dicom"; boundary=<boundary>`

Each part must be a complete DICOM Part 10 file (with File Meta Information). SOPClassUID, SOPInstanceUID, StudyInstanceUID, and SeriesInstanceUID are extracted from each file before forwarding to the backend.

With the Local Archive backend, an instance whose SOP Instance UID is already stored is listed in the response's Referenced SOP Sequence as stored, but discarded: the archive keeps the first copy (see 5.2.5.2).

**JSON request:** `Content-Type: multipart/related; type="application/dicom+json"; boundary=<boundary>`

JSON parts (`application/dicom+json`) each hold an array of datasets, or one dataset; the other parts are bulk data, named by `Content-Location` and matched to the datasets' `BulkDataURI`s (absolute, or relative to the request URL). An instance is converted to Part 10 as soon as all its bulk data has arrived, and stored like any other: Explicit VR Little Endian, or the transfer syntax of its compressed pixel data, encapsulated with an empty Basic Offset Table and one fragment per frame; Specific Character Set `ISO_IR 192`. An instance without SOP Class or SOP Instance UID, with bulk data missing, or whose native pixel data does not match Rows × Columns × … fails alone, with Failure Reason `C000`. Bulk data waiting for its dataset is limited to 1 GiB per request. Any other part type is answered **415**.

**Response:**

| HTTP Status | Condition |
|-------------|-----------|
| 200 OK | All instances stored successfully |
| 202 Accepted | Partial success (some failed) |
| 400 Bad Request | No parseable instances in request body, or missing boundary |
| 409 Conflict | All instances failed to store |

Response body (PS3.18 §10.5.3), `application/dicom+json`:

- (0008,1190) Retrieve URL of the study, when every stored instance is in one study;
- (0008,1199) Referenced SOP Sequence: SOP Class UID, SOP Instance UID and Retrieve URL of each stored instance;
- (0008,1198) Failed SOP Sequence: SOP Class UID, SOP Instance UID and (0008,1197) Failure Reason — `C000` for data that cannot be processed, `0110` for a backend failure, `A700` for a backend out of resources.

Retrieve URLs are built like `BulkDataURI`s, and left out when the request's `Host` is unusable.

**Limitations:** The `POST /studies/{studyInstanceUID}` variant is not implemented. XML media type (`application/dicom+xml`) is not accepted.

### 5.3.2.4 Search Transaction (QIDO-RS)

#### 5.3.2.4.1 User Agent

The gateway sends HTTP GET requests with filter parameters encoded as URL query string parameters in the 8-digit DICOM tag format (`{group:04X}{element:04X}={value}`, e.g., `00100020=P001`). The `Accept: application/dicom+json` header is included.

| Resource | HTTP Method | URL Pattern |
|----------|-------------|-------------|
| Studies | GET | `{base_url}/studies[?filters]` |
| Series (with study UID) | GET | `{base_url}/studies/{uid}/series[?filters]` |
| Series (without study UID) | GET | `{base_url}/series[?filters]` |
| Instances (with study + series) | GET | `{base_url}/studies/{study}/series/{series}/instances[?filters]` |
| Instances (without UIDs) | GET | `{base_url}/instances[?filters]` |

The JSON response array is parsed; each element is deserialized into a `InMemDicomObject`. The `QueryRetrieveLevel` attribute is inserted before returning results to the frontend.

#### 5.3.2.4.2 Origin Server

The gateway exposes the following QIDO-RS search endpoints:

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
| `SeriesDate` | (0008,0021) | DA |
| `SeriesTime` | (0008,0031) | TM |
| `PerformedProcedureStepStartDate` | (0040,0244) | DA |
| `PerformedProcedureStepStartTime` | (0040,0245) | TM |

*Instance level (in addition to study + series UIDs from path):*

| Parameter | Tag | VR |
|-----------|-----|----|
| `SOPClassUID` | (0008,0016) | UI |
| `SOPInstanceUID` | (0008,0018) | UI |
| `InstanceNumber` | (0020,0013) | IS |

**Response:** `200 OK` with `Content-Type: application/dicom+json`; JSON array of DICOM attribute objects.

*Any other attribute*, on every route: as keyword or as eight hex digits,
with dotted paths into sequences (`300C0060.00081155=1.2.3` is a sequence
with one item holding the value). `includefield` takes a comma-separated
list of the same forms and adds them as return keys; `includefield=all`
adds nothing beyond the defaults. An unknown keyword, a dotted path through
an attribute that is not a sequence, and a value on a binary attribute are
answered `400 Bad Request`. What the Local Archive does with these keys is
in 9.4: at IMAGE level they are matched and returned from the stored files;
at STUDY and SERIES level a value on one it has no index for gets `400`.

`limit` and `offset` page the matches; `fuzzymatching` is accepted and
ignored.

### 5.3.2.5 Send Transaction (SEND-RS)

SEND-RS is defined in DICOM Supplement 248 (DICOMweb Send, April 2026 Public Comment). It is the DICOMweb equivalent of the DIMSE C-MOVE operation: a client asks an origin server to push matching instances to a third-party STOW-RS destination URL without any data flowing through the client.

#### 5.3.2.5.1 Origin Server

The gateway implements the **Origin Server** role for SEND-RS. On receipt of a Send Transaction request the gateway:

1. Resolves the matching instances using the same QIDO-RS search logic (§5.3.2.4).
2. Retrieves each instance from the active backend (§5.3.2.2).
3. Delivers each instance to the caller-supplied destination URL via STOW-RS (§5.3.2.3).
4. Returns 202 Accepted immediately; the transfer runs asynchronously in the background.
5. Exposes a polling endpoint (GET) that returns running counters until the transaction completes.

The three mandatory resource scopes from Supplement 248, Table 10.X.1-1 (Native column) are all supported:

| Resource | POST (Send Transaction) | GET (Check Send Result) |
|----------|------------------------|------------------------|
| Studies  | `{path}/studies/send-requests/{tx_uid}` | same path |
| Series in Study | `{path}/studies/{study}/series/send-requests/{tx_uid}` | same path |
| Instances in Series | `{path}/studies/{study}/series/{series}/instances/send-requests/{tx_uid}` | same path |

**POST — Send Transaction request parameters:**

| Parameter | Location | Required | Description |
|-----------|----------|----------|-------------|
| `destination` | Query string | Yes | Percent-encoded absolute STOW-RS base URL of the delivery destination |
| QIDO-RS filter params | Query string | No | Same filter parameters as the corresponding QIDO-RS scope (§5.3.2.4) |
| `{tx_uid}` | Path | Yes | Client-supplied Transaction UID (DICOM UID format recommended) |

**POST — Send Transaction status codes:**

| HTTP Status | Condition |
|-------------|-----------|
| 202 Accepted | Transaction registered; delivery running asynchronously. `Retry-After: 30` header included. Body: initial `SendResult` with Status = 0xFF00 (Pending). |
| 400 Bad Request | Missing or empty `destination` parameter, or identifier dataset could not be constructed. |
| 409 Conflict | A non-expired transaction with the same `{tx_uid}` already exists. |

**GET — Check Send Result status codes:**

| HTTP Status | Condition |
|-------------|-----------|
| 202 Accepted | Transaction still running. `Retry-After: 30` header included. Body: current `SendResult` with Status = 0xFF00 (Pending). |
| 200 OK | Transaction complete (terminal status). Body: final `SendResult`. |
| 404 Not Found | No transaction with this `{tx_uid}` exists. |
| 410 Gone | Transaction existed but has exceeded the configured TTL (`send_request_ttl_secs`). |

**Response body — Send Request Response Module (Annex @, Table @.1-1):**

All responses carry `Content-Type: application/dicom+json`. The JSON object contains the following Group 0000 attributes:

| Tag | Keyword | VR | Condition |
|-----|---------|----|-----------
| (0000,0900) | Status | US | Always. Values: 0xFF00 = Pending, 0x0000 = Success, 0xB000 = Warning, 0xA702 = Failure. |
| (0000,1020) | NumberOfRemainingSuboperations | US | When Pending or when remaining > 0. |
| (0000,1021) | NumberOfCompletedSuboperations | US | Always. |
| (0000,1022) | NumberOfFailedSuboperations | US | Always. |
| (0000,1023) | NumberOfWarningSuboperations | US | Always. |
| (0008,0058) | FailedSOPInstanceUIDList | UI | When terminal and failed > 0. |

**Terminal status mapping:**

| Condition | Status |
|-----------|--------|
| All instances delivered without error | 0x0000 Success |
| At least one delivered, at least one failed or warning | 0xB000 Warning |
| No instances delivered (all failed, or find returned no matches) | 0xA702 Failure |

#### 5.3.2.5.2 User Agent

Not implemented. The gateway does not currently issue SEND-RS requests to remote origin servers. The C-MOVE Proxy Option (Supplement 248, §C.4.2.3.1.2) — which would translate an incoming C-MOVE-RQ into a SEND-RS POST — is deferred (see §5.2, C-MOVE Proxy Option).

#### 5.3.2.5.3 Limitations

- Cancellation of Send Transactions (Supplement 248, open issue 3) is not implemented.
- The gateway makes no attempt to resume a failed transaction; each POST creates a new send attempt.
- Concurrent delivery is not implemented; instances are sent one at a time to the destination.

### 5.3.2.6 Change Feed (private extension)

**Not a DICOM standard mechanism.** The change feed is a private extension of
this implementation, offered under the DICOMWeb mount for convenience. No part
of PS3.18 defines it, and no conformance to it may be claimed or expected.

DICOMWeb defines no notification service. A user agent that needs to know
whether new instances have arrived can otherwise only re-run a Search
Transaction and compare the result, at a cost that grows with the number of
polling clients rather than with the number of changes. Where an inbound webhook
is possible, the FHIR Subscription frontend (§5.4) remains the better channel;
the change feed is the *pull* complement for user agents that cannot accept one.

#### 5.3.2.6.1 Availability

Served only when the gateway runs the local archive backend
(`backend.mode = "archive"`) and `[archive] changes` is enabled. Any other
backend proxies to a remote node whose changes the gateway does not observe, so
the route is not registered and requests are answered `404 Not Found`.

The feed sits inside the same authentication layer as the Study Web Services: it
exposes Patient IDs and Study Instance UIDs, and must never be reachable without
the credential a Search Transaction requires.

A user agent discovers the feed from the Retrieve Capabilities transaction
(§8.9 / Annex H) rather than by probing for it. Where the feed is served, the
capabilities document carries a `changes` resource alongside `studies`:

```json
"changes": {
  "CHANGES-RS": {
    "description": "Monotonic change log for the local archive (private extension)",
    "mimeTypes": ["application/json"],
    "queryParameters": ["since", "limit", "patient", "level"],
    "levels": ["instance", "patient", "series"]
  }
}
```

The presence of the key is the feature flag, and `queryParameters` is
self-describing: a user agent that needs a particular parameter checks for it
rather than assuming it. `queryParameters` can only say that `level` exists,
not which values it accepts, so `levels` enumerates those separately — a user
agent that requires a particular collapse level checks for it there. Both lists
may grow; a user agent must ignore what it does not recognise.

#### 5.3.2.6.2 Origin Server

```
GET {mount}/changes?since={seq}&limit={n}&patient={PatientID}&level={instance|patient|series}
```

| Parameter | Default | Meaning |
|---|---|---|
| `since` | *absent* | Return changes with `seq` greater than this value. **Absent means "report the current head and no changes"** — how a user agent establishes a cursor without replaying history. |
| `limit` | 100 | Maximum entries returned; capped at 1000. Not applicable at `level=patient` or `level=series`. |
| `patient` | *absent* | Exact match on `PatientID`. Absent means all patients. |
| `level` | `instance` | Granularity. |

Responses are `application/json` (not `application/dicom+json`: the payload is
not a DICOM dataset).

At `level=instance`:

```json
{
  "changes": [
    { "seq": 4213,
      "type": "NewInstance",
      "patient_id": "P4711",
      "study_instance_uid":  "1.2.826…",
      "series_instance_uid": "1.2.826…",
      "sop_instance_uid":    "1.2.826…",
      "time": "2026-09-10T10:15:00Z" }
  ],
  "last": 4213,
  "done": true,
  "truncated": false
}
```

At `level=patient` the log is collapsed to the set of patients touched, which is
what a user agent maintaining a patient list needs; a bulk send of 3000
instances yields one name rather than 3000 rows:

```json
{ "patients": ["P4711", "P0815"], "last": 4213, "done": true, "truncated": false }
```

An instance stored without a `PatientID` is reported under the empty string, so
it stays visible rather than being silently dropped. This level is not
paginated: the number of *distinct* patients touched since a cursor is small by
nature. Above 1000 distinct patients the response is an empty list with
`truncated: true`, which asks the user agent to refresh — the correct response
to "everything changed" in any case.

At `level=series` the log is collapsed to the distinct
(patient, study, series) triples touched, which is what a user agent presenting
a tree needs in order to mark *where* something changed:

```json
{ "series": [
    { "patient_id": "P4711",
      "study_instance_uid":  "1.2.826…",
      "series_instance_uid": "1.2.826…" }
  ],
  "last": 4213, "done": true, "truncated": false }
```

Each entry carries its ancestors, so a user agent can mark the whole chain
without a second lookup. A coordinate the underlying entry did not name — a
study-scoped deletion has no Series Instance UID — is reported as the empty
string rather than dropped, because "this study changed, series unknown" is
still actionable. Like `level=patient` this level is not paginated and applies
the same 1000-group ceiling.

| Field | Meaning |
|---|---|
| `last` | The user agent's next `since`. The highest `seq` in this response, or the current head where the response is complete — so a `patient`-filtered user agent does not re-read other patients' entries on every poll. |
| `done` | `false` when `limit` truncated the result and more entries are already available. The user agent should poll again immediately rather than waiting out its interval. |
| `truncated` | `true` when changes in the requested range were lost — either pruned by retention, or dropped before they reached the log. The user agent must treat its view as stale and perform a full refresh. |

`type` is `NewInstance` or `Deleted`. A deletion names the UIDs of the scope
deleted and leaves those below it absent (a study-level deletion carries no
Series or SOP Instance UID). The field is an open string and may gain values; a
user agent must ignore types it does not recognise.

| Status | Condition |
|---|---|
| 200 | Normal, including an empty result |
| 400 | Unparseable `since` or `limit`, or unknown `level` |
| 401 / 403 | From the authentication layer |
| 404 | Archive backend not running, or the feed disabled by configuration |

`seq` is issued by the local archive and is meaningful only against the gateway
instance that issued it. A user agent holding a cursor from one gateway must not
present it to another.

#### 5.3.2.6.3 Limitations

- Poll only. There is no push, long-poll, or WebSocket form; idle latency is the
  user agent's polling interval. A polling interval of 10 s or more is
  recommended.
- Retention is by entry count, not age. A user agent offline longer than the
  retained window is told `truncated` and must do a full refresh.
- No "study complete" signal. A user agent that needs to know a send has
  finished, rather than that instances are arriving, must infer it.
- The feed reports changes, not content; a user agent retrieves through the
  Search and Retrieve transactions as before.

#### 5.3.2.6.4 User Agent

Not implemented. The gateway does not consume change feeds from other origin
servers.

## 5.3.3 – 5.3.8

Not implemented. (Worklist, Non-Patient Instance, Storage Commitment, Modality SPS/MPPS web services are not implemented.)
