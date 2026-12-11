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
2. **C-MOVE forwarding:** the gateway opens new outbound associations to the C-MOVE destination AE and sends each retrieved instance as a C-STORE-RQ. Up to `[frontend.scp] cmove_associations` associations (default 5, overridable per destination with `[[move_destinations]] max_associations`) carry the sub-operations in parallel. The first opens with the first instance; another opens only while instances wait for a free association. If the destination refuses an additional association, or accepts one and drops it before its first C-STORE completes, the remaining sub-operations continue over the associations already open. A sub-operation lost to a dropped association is retried once over another association.
3. **DIMSE SCU backend (direct store):** when `backend.mode = "dimse"`, the gateway forwards incoming C-STORE or STOW-RS instances to the upstream PACS via C-STORE-RQ. A STOW-RS request is parsed as its body arrives and each instance is sent on as it is parsed, so the first C-STORE-RQ leaves the gateway while the client is still uploading. One association carries every instance whose SOP Class and transfer syntax it negotiated; an instance of a pair it does not carry is sent on a new association proposing every pair seen so far.

**Proposed SOP Classes:** An outbound C-STORE association proposes the SOP Classes of the instances it forwards:

- **DIMSE SCU backend (direct store):** one presentation context per distinct SOP Class and transfer syntax of the instances being sent. For a streamed STOW-RS, the pairs seen so far, since the instances still to come are not yet known.
- **C-MOVE forwarding:** the SOP Classes the backend lists for the retrieve scope. A backend that cannot list them (the DIMSE SCU backend) proposes the Storage SOP Classes listed in 9, then `[dimse_client] extra_sop_classes`, then the classes learned by the C-GET recovery (5.2.7.6). The SOP Class of the first retrieved instance is always proposed.

An instance whose SOP Class has no accepted presentation context on that association is sent on a supplementary association that proposes only its SOP Class. No outbound association proposes more than 128 presentation contexts; SOP Classes beyond that are not proposed and a warning naming them is logged.

**Transfer Syntaxes Proposed:** the instance's own transfer syntax, then Explicit VR Little Endian (1.2.840.10008.1.2.1). Instances are held in the transfer syntax they were received in: Implicit VR Little Endian (1.2.840.10008.1.2), Explicit VR Little Endian, or a compressed syntax received by STOW-RS or by C-STORE (those in `[frontend.scp] compressed_transfer_syntaxes`, by default RLE Lossless).

#### 5.2.5.1.1 Transcoding of Transfer Syntaxes

If the stored transfer syntax matches the negotiated transfer syntax, the dataset is forwarded without decoding. Otherwise the gateway transcodes between:

- Implicit VR Little Endian and Explicit VR Little Endian, by decoding and re-encoding the dataset;
- RLE Lossless (1.2.840.10008.1.2.5) and either of them: the pixel data is decoded or encoded by the gateway's own RLE codec (PS3.5 Annex G), for Bits Allocated 1, 8, 16 and 32 with one sample, and 8 and 16 with three. One fragment per frame; for Bits Allocated 1 each frame is bit-packed on its own, and frames are joined at the bit level in native pixel data. Decoded pixel data is bounded by `[render] max_decoded_bytes`. Photometric Interpretation and Lossy Image Compression are left unchanged; decoded colour data has Planar Configuration 0.

Other compressed transfer syntaxes are not transcoded; if no compatible presentation context is negotiated for such an instance, the sub-operation for that instance fails.

### 5.2.5.2 SCP of the Storage SOP Classes

The **DICOM-GATEWAY-SCP** accepts C-STORE-RQ for all Storage SOP classes listed in 9. The accepted set is configurable: `[frontend.scp] extra_sop_classes` adds further SOP Classes, typically private (vendor) storage classes, and `accept_unknown_sop_classes = true` accepts any proposed abstract syntax. The received dataset is forwarded to the configured backend regardless of its SOP Class:

- **DICOMWeb backend:** forwarded via STOW-RS `POST {base_url}/studies`.
- **DIMSE SCU backend:** forwarded via C-STORE-RQ to the configured PACS.
- **Local Archive:** stored to `{archive.dir}/{StudyUID}/{SeriesUID}/{SOPUID}.dcm` and indexed in SQLite. The archive keeps the **first** copy of an instance: a C-STORE-RQ whose SOP Instance UID is already stored is answered with status `0000` (Success), but the received dataset is discarded and the stored file is not changed. To replace an instance, delete it first. A correction made on the admin UI's Patients page is therefore never undone by a sender resending its original data.

The C-STORE-RSP is sent before transfer recording bookkeeping completes (the peer is not blocked waiting for side-effects).

**Pipelines (alpha).** Besides `[frontend.scp] ae_title`, the SCP answers on the AE titles of `[[frontend.scp.pipelines]]`, and as before it accepts associations whatever called AE title they carry. On a pipeline AE title a configured script sees every received instance:

- Before the instance is forwarded, the script may change any attribute except SOP Class UID and SOP Instance UID. The changed dataset is forwarded in the transfer syntax it was received in. If the script fails, the C-STORE-RSP carries a failure status (`C000`) and nothing is forwarded.
- After the instance was stored, and when the association ends, the script may create new instances of any Storage SOP Class, which the gateway stores to the same backend as their creator. Their status never affects a C-STORE-RSP. They are encoded in the transfer syntax of the dataset they were made from, or Explicit VR Little Endian for one made from scratch.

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

The listener is bound once at startup, not per retrieve, so several retrieves can be in flight at the same time; a `move_port` already in use is a startup error. Each retrieve is registered with it under a Message ID unique among the retrieves in flight, sent as the C-MOVE-RQ's Message ID (0000,0110). An arriving sub-operation is routed to its retrieve by Move Originator Message ID (0000,1031). That element is type 3: when it is absent and exactly one retrieve is in flight, that one receives the instance; when several are, the sub-operation is answered with 0xA700 (Refused: Out of Resources) rather than delivered to the wrong requester, and every retrieve in flight counts it as a failed sub-operation of its own. Up to 16 sub-operation associations are served at once, across all retrieves. `[dimse_client] max_pdu_length` is what the listener accepts on them.

### 5.2.7.4 SCU of the Patient Root Q/R Information Model – MOVE SOP Class

Not implemented.

### 5.2.7.6 SCU of the Study Root Q/R Information Model – GET SOP Class

Used when `backend.mode = "dimse"` and `dimse_client.retrieve_method = "c_get"` (the default). The PACS returns the retrieved instances as C-STORE sub-operations on the gateway's C-GET association, so that association proposes a presentation context for every Storage SOP Class the gateway expects to receive, next to Study Root Q/R GET:

- **Serving a DIMSE C-GET requester:** exactly the storage SOP Classes accepted on the requester's own association. An instance of any other SOP Class could not be delivered to the requester.
- **Otherwise** (WADO-RS, C-MOVE, SEND-RS): the Storage SOP Classes listed in 9, then `[dimse_client] extra_sop_classes`, then SOP Classes learned by earlier recoveries (most recently needed first), up to 128 presentation contexts in all.

RT SOP Classes are proposed with Implicit VR Little Endian only; all other SOP Classes with Explicit VR Little Endian, then Implicit VR Little Endian.

**Retrieval over several associations.** One C-GET association carries its instances strictly one after another: no Asynchronous Operations Window is negotiated, so the PACS waits for each C-STORE-RSP before sending the next instance. A study or series retrieve is therefore split over up to `[dimse_client] retrieve_associations` associations (default 4) once the scope holds at least `[dimse_client] parallel_retrieve_threshold` instances (default 50; `0` keeps one association). The split works from one Study Root C-FIND of the scope — the same query as step 1 of the recovery below, and reused by it, so the two together cost one C-FIND:

- the scope's instances are shared out by series, whole where a series fits one association's share, and a series larger than a share is cut into runs of one share;
- each association asks at IMAGE level, one request per series, naming the SOP Instance UIDs as a list (PS3.4 C.4.2.2.1), with the same per-instance fallback as the recovery below;
- each takes a connection from `[dimse_client] max_connections`, which the operations in flight share fairly, so a retrieve cannot leave a query queued behind it;
- a share whose association the PACS refuses goes back once for another association to take, and no further additional associations are opened for that retrieve. A share no association could take has its instances counted as failed sub-operations. A retrieve that received nothing at all fails as a single-association one would.

An instance-level retrieve and a retrieve below the threshold ask for the scope itself on one association, and cost no C-FIND.

**Recovery of unproposed SOP Classes.** When a C-GET that proposed the second list completes with a Number of Failed Sub-operations (0000,1022) greater than zero — whatever its final status — the gateway:

1. queries the scope with Study Root C-FIND on a separate association: IMAGE level for an instance or a series, SERIES level then IMAGE level per series for a study, returning SOP Instance UID (0008,0018) and SOP Class UID (0008,0016);
2. takes the instances it did not receive whose SOP Class was not proposed, and requests them with a second C-GET at IMAGE level, one request per series naming the SOP Instance UIDs as a list (PS3.4 C.4.2.2.1), on an association proposing only those SOP Classes. A PACS that answers the list with a failure status and no sub-operations is asked for each instance with its own C-GET on the same association;
3. proposes each SOP Class it recovered on later C-GETs of the second kind, and keeps it in `learned-sop-classes.json` next to the configuration file, per PACS (Called AE Title, host and port).

Instances already received are never requested again. No second C-GET is issued when the missing instances' SOP Classes were all proposed, when the C-FIND fails, or when it returns no SOP Class UID; the failed count is then reported as received. A retrieve whose SOP Classes were all proposed issues no C-FIND of its own — a split retrieve has already taken one, which the recovery reuses. A PACS that skips instances of unproposed SOP Classes without counting them as failed is not detected.

Any Failed SOP Instance UID List (0008,0058) in the final C-GET-RSP identifier is read and logged only.

### 5.2.7.5 SCP of the Study Root Q/R Information Model – FIND SOP Class

The gateway accepts C-FIND-RQ with QueryRetrieveLevel = STUDY, SERIES, or IMAGE. PATIENT level is accepted and mapped to STUDY internally.

The identifier dataset is decoded from the negotiated transfer syntax, query attributes are extracted, and the query is dispatched to the configured backend. Each match is returned as a C-FIND-RSP (Pending) with a dataset; when all matches are returned, a final C-FIND-RSP (Success) is sent.

A query the Local Archive cannot answer correctly — a matching key it has no index for at STUDY or SERIES level, or an IMAGE-level key outside the index without a single Series or SOP Instance UID — is refused with status C000H and an Error Comment (0000,0902) that names the attribute, never answered as if the key were absent. Any other failure is answered with C000H without a comment.

See 9 for the supported query and return attributes, and 9.4 for the Local Archive's rules.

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
