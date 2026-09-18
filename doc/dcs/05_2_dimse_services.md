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
2. **C-MOVE forwarding:** the gateway opens new outbound associations to the C-MOVE destination AE and sends each retrieved instance as a C-STORE-RQ. Up to `[frontend.scp] cmove_associations` associations (default 5, overridable per destination with `[[move_destinations]] max_associations`) carry the sub-operations in parallel. The first opens with the first instance; another opens only while instances wait for a free association. If the destination refuses an additional association, the remaining sub-operations continue over the associations already open.
3. **DIMSE SCU backend (direct store):** when `backend.mode = "dimse"`, the gateway forwards incoming C-STORE or STOW-RS instances to the upstream PACS via C-STORE-RQ.

**Proposed SOP Classes:** An outbound C-STORE association proposes the SOP Classes of the instances it forwards:

- **DIMSE SCU backend (direct store):** one presentation context per distinct SOP Class and transfer syntax of the instances being sent.
- **C-MOVE forwarding:** the SOP Classes the backend lists for the retrieve scope. A backend that cannot list them (the DIMSE SCU backend) proposes the Storage SOP Classes listed in 9, then `[dimse_client] extra_sop_classes`, then the classes learned by the C-GET recovery (5.2.7.6). The SOP Class of the first retrieved instance is always proposed.

An instance whose SOP Class has no accepted presentation context on that association is sent on a supplementary association that proposes only its SOP Class. No outbound association proposes more than 128 presentation contexts; SOP Classes beyond that are not proposed and a warning naming them is logged.

**Transfer Syntaxes Proposed:** the instance's own transfer syntax, then Explicit VR Little Endian (1.2.840.10008.1.2.1). Instances are held in Implicit VR Little Endian (1.2.840.10008.1.2) or Explicit VR Little Endian.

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

### 5.2.7.6 SCU of the Study Root Q/R Information Model – GET SOP Class

Used when `backend.mode = "dimse"` and `dimse_client.retrieve_method = "c_get"` (the default). The PACS returns the retrieved instances as C-STORE sub-operations on the gateway's C-GET association, so that association proposes a presentation context for every Storage SOP Class the gateway expects to receive, next to Study Root Q/R GET:

- **Serving a DIMSE C-GET requester:** exactly the storage SOP Classes accepted on the requester's own association. An instance of any other SOP Class could not be delivered to the requester.
- **Otherwise** (WADO-RS, C-MOVE, SEND-RS): the Storage SOP Classes listed in 9, then `[dimse_client] extra_sop_classes`, then SOP Classes learned by earlier recoveries (most recently needed first), up to 128 presentation contexts in all.

RT SOP Classes are proposed with Implicit VR Little Endian only; all other SOP Classes with Explicit VR Little Endian, then Implicit VR Little Endian.

**Recovery of unproposed SOP Classes.** When a C-GET that proposed the second list completes with a Number of Failed Sub-operations (0000,1022) greater than zero — whatever its final status — the gateway:

1. queries the scope with Study Root C-FIND on a separate association: IMAGE level for an instance or a series, SERIES level then IMAGE level per series for a study, returning SOP Instance UID (0008,0018) and SOP Class UID (0008,0016);
2. takes the instances it did not receive whose SOP Class was not proposed, and requests them with a second C-GET at IMAGE level, one request per series naming the SOP Instance UIDs as a list (PS3.4 C.4.2.2.1), on an association proposing only those SOP Classes. A PACS that answers the list with a failure status and no sub-operations is asked for each instance with its own C-GET on the same association;
3. proposes each SOP Class it recovered on later C-GETs of the second kind, and keeps it in `learned-sop-classes.json` next to the configuration file, per PACS (Called AE Title, host and port).

Instances already received are never requested again. No second C-GET is issued when the missing instances' SOP Classes were all proposed, when the C-FIND fails, or when it returns no SOP Class UID; the failed count is then reported as received. A retrieve whose SOP Classes were all proposed issues no C-FIND. A PACS that skips instances of unproposed SOP Classes without counting them as failed is not detected.

Any Failed SOP Instance UID List (0008,0058) in the final C-GET-RSP identifier is read and logged only.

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

For each retrieved instance the gateway sends a C-STORE-RQ sub-operation to the destination, over up to `cmove_associations` parallel associations (see 5.2.5.1). As each sub-operation completes, the gateway sends a C-MOVE-RSP (Pending) to the requesting SCU with the Number of Completed, Failed and Warning Sub-operations so far. The Number of Remaining Sub-operations is counted down from the instance total when the backend can list the scope from metadata (the local archive and the DICOMweb backend); with the DIMSE backend it is 0, except at IMAGE level. A final C-MOVE-RSP with appropriate status is sent when all sub-operations complete.

### 5.2.7.8 SCP of the Patient Root Q/R Information Model – MOVE SOP Class

Accepted but internally mapped to Study Root semantics (same implementation path as 5.2.7.7).

## 5.2.8 Print Management Service

Not implemented.
