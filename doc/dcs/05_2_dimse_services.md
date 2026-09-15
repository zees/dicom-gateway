# 5.2 DIMSE Services

## 5.2.1 Basic Worklist Management Service

Not implemented.

## 5.2.2 Modality Performed Procedure Step Service

Not implemented.

## 5.2.3 Unified Worklist and Procedure Step Service

Not implemented.

## 5.2.4 Instance Availability Notification Service

Not implemented.

## 5.2.5 Storage Service

### 5.2.5.1 SCU of the Storage SOP Classes

The gateway acts as Storage SCU in two situations:

1. **C-GET sub-operations:** after the SCP retrieves instances from the backend, it sends each instance back to the requesting SCU on the same association as C-STORE-RQ sub-operations.
2. **C-MOVE forwarding:** the gateway opens a new outbound association to the C-MOVE destination AE and sends each retrieved instance as a C-STORE-RQ.
3. **DIMSE SCU backend (direct store):** when `backend.mode = "dimse"`, the gateway forwards incoming C-STORE or STOW-RS instances to the upstream PACS via C-STORE-RQ.

**Proposed SOP Classes:** All Storage SOP classes listed in 9 are proposed when establishing C-STORE outbound associations. The specific set may be limited to the SOP classes present in the instances being forwarded.

**Transfer Syntaxes Proposed:** Implicit VR Little Endian (1.2.840.10008.1.2), Explicit VR Little Endian (1.2.840.10008.1.2.1).

#### 5.2.5.1.1 Transcoding of Transfer Syntaxes

The gateway supports transcoding between Implicit VR Little Endian and Explicit VR Little Endian only. If the stored transfer syntax matches the negotiated transfer syntax, the dataset is forwarded without decoding. If they differ and both are uncompressed VR variants, the dataset is decoded and re-encoded. Compressed transfer syntaxes are not transcoded; if no compatible presentation context is negotiated for a compressed instance, the sub-operation for that instance fails.

### 5.2.5.2 SCP of the Storage SOP Classes

The **DICOM-GATEWAY-SCP** accepts C-STORE-RQ for all Storage SOP classes listed in 9. The accepted set is configurable: `[frontend.scp] extra_sop_classes` adds further SOP Classes, typically private (vendor) storage classes, and `accept_unknown_sop_classes = true` accepts any proposed abstract syntax. The received dataset is forwarded to the configured backend regardless of its SOP Class:

- **DICOMWeb backend:** forwarded via STOW-RS `POST {base_url}/studies`.
- **DIMSE SCU backend:** forwarded via C-STORE-RQ to the configured PACS.
- **Local Archive:** stored to `{archive.dir}/{StudyUID}/{SeriesUID}/{SOPUID}.dcm` and indexed in SQLite.

The C-STORE-RSP is sent before transfer recording bookkeeping completes (the peer is not blocked waiting for side-effects).

The same accepted set governs C-GET retrieval: the storage presentation contexts a C-GET SCU proposes for its sub-operations are negotiated against it, so an instance of a SOP Class the gateway did not accept cannot be returned on that association and is counted as a failed sub-operation.

When `accept_unknown_sop_classes` is enabled, services the gateway does not implement are refused after negotiation rather than during it: a C-FIND, C-GET or C-MOVE request on a Query/Retrieve information model other than Patient Root or Study Root (for example Modality Worklist) is answered with status 0122H (SOP Class not supported), and any DIMSE-N request (for example MPPS or Storage Commitment) causes an A-ABORT.

## 5.2.6 Storage Commitment Service

Not implemented.

## 5.2.7 Query/Retrieve Service Class

### 5.2.7.1 SCU of the Study Root Q/R Information Model – FIND SOP Class

Used when `backend.mode = "dimse"`. The gateway establishes an outbound association, encodes the C-FIND identifier in Implicit VR Little Endian, and collects all C-FIND-RSP (Pending) datasets. Attributes in the identifier are forwarded verbatim from the incoming C-FIND or QIDO-RS request (see 9 for the attribute set).

### 5.2.7.2 SCU of the Patient Root Q/R Information Model – FIND SOP Class

Not implemented. The gateway uses only Study Root on outbound associations.

### 5.2.7.3 SCU of the Study Root Q/R Information Model – MOVE SOP Class

Used when `backend.mode = "dimse"` and `dimse_client.retrieve_method = "c_move"`. The gateway sends a C-MOVE-RQ to the upstream PACS with the local C-MOVE listener AE title as the move destination. It then accepts the resulting inbound C-STORE sub-operations on the local listener port.

### 5.2.7.4 SCU of the Patient Root Q/R Information Model – MOVE SOP Class

Not implemented.

### 5.2.7.5 SCP of the Study Root Q/R Information Model – FIND SOP Class

The gateway accepts C-FIND-RQ with QueryRetrieveLevel = STUDY, SERIES, or IMAGE. PATIENT level is accepted and mapped to STUDY internally.

The identifier dataset is decoded from the negotiated transfer syntax, query attributes are extracted, and the query is dispatched to the configured backend. Each match is returned as a C-FIND-RSP (Pending) with a dataset; when all matches are returned, a final C-FIND-RSP (Success) is sent.

See 9 for the supported query and return attributes.

### 5.2.7.6 SCP of the Patient Root Q/R Information Model – FIND SOP Class

Accepted but internally mapped to Study Root semantics (same implementation path as 5.2.7.5).

### 5.2.7.7 SCP of the Study Root Q/R Information Model – MOVE SOP Class

The gateway accepts C-MOVE-RQ with QueryRetrieveLevel = STUDY, SERIES, or IMAGE. Move destination resolution:

1. If MoveDestination matches the pattern `RET<port>` (e.g., `RET11113`): the gateway connects to the requesting peer's IP address on the specified port without TLS.
2. Otherwise: the gateway looks up the AE title in the `move_destinations` list in `config.toml`. If not found, C-MOVE-RSP (Failure, 0xC000) is returned.

For each retrieved instance the gateway sends a C-STORE-RQ sub-operation to the destination, then sends a C-MOVE-RSP (Pending) to the requesting SCU. A final C-MOVE-RSP with appropriate status is sent when all sub-operations complete.

### 5.2.7.8 SCP of the Patient Root Q/R Information Model – MOVE SOP Class

Accepted but internally mapped to Study Root semantics (same implementation path as 5.2.7.7).

## 5.2.8 Print Management Service

Not implemented.
