# 7 Network and Media Communication Details

## 7.1 General

### 7.1.1 General Association Parameters

| Parameter | Value |
|-----------|-------|
| Maximum PDU size (receive) | 262144 bytes (configurable via `frontend.scp.max_pdu_length`) |
| Maximum PDU size (receive – SCU) | 262144 bytes (configurable via `dimse_client.max_pdu_length`) |
| Asynchronous operations | Not supported. A retrieve of many instances is instead split over several C-GET associations (`dimse_client.parallel_retrieve_threshold`, `dimse_client.retrieve_associations`). |
| Extended Negotiation | Not supported; extended negotiation items from the SCU are silently ignored |
| User Identity Negotiation | Not supported |
| Implementation Class UID | Delegated to `dicom-ul` library (no explicitly registered UID) |
| Implementation Version Name | Not set |

## 7.2 Specifications

### 7.2.1 DICOM-GATEWAY-SCP Application Entity

#### 7.2.1.1 Sequencing of Real-World Activities for DICOM-GATEWAY-SCP

The SCP processes one DIMSE command at a time per association. Multiple concurrent associations are supported up to `max_associations`. Within a single association, commands are processed sequentially. The overall sequence is:

1. Accept A-ASSOCIATE-RQ; negotiate presentation contexts.
2. Repeat: receive and dispatch DIMSE command until A-RELEASE-RQ or A-ABORT.
3. On A-RELEASE-RQ: send A-RELEASE-RP and close.
4. On internal error: send A-ABORT and close.
5. On idle timeout (`idle_timeout_secs` elapsed with no inbound data): send A-ABORT and close. The timeout only runs while the SCP is waiting for peer data, so it never interrupts an active transfer.

#### 7.2.1.2 Association Parameters of DICOM-GATEWAY-SCP

**Association Acceptance Policy:**
- Any calling AE title is accepted (configurable allowlist in archive mode; see 6.2.7).
- A-ASSOCIATE-RJ (Reason: Local Limit Exceeded) is sent if `max_associations` is exceeded, or if the requesting source IP is already at its per-peer cap. The per-peer cap is evaluated first, so one caller cannot exhaust the global pool and starve other AEs. By default that cap is elastic — `max_associations` divided by the number of peers connected — so a lone caller is limited only by `max_associations`.
- The per-peer cap is keyed on source IP, not calling AE title: the association slot is claimed before the A-ASSOCIATE-RQ is read, so the AE title is not yet known at admission time.

**Proposed/Accepted Presentation Contexts:**

| Abstract Syntax | SOP Class UID | Transfer Syntaxes |
|----------------|--------------|-------------------|
| Verification | 1.2.840.10008.1.1 | Implicit VR LE, Explicit VR LE |
| Study Root Q/R – Find | 1.2.840.10008.5.1.4.1.2.2.1 | Implicit VR LE, Explicit VR LE |
| Patient Root Q/R – Find | 1.2.840.10008.5.1.4.1.2.1.1 | Implicit VR LE, Explicit VR LE |
| Study Root Q/R – Get | 1.2.840.10008.5.1.4.1.2.2.3 | Implicit VR LE, Explicit VR LE |
| Patient Root Q/R – Get | 1.2.840.10008.5.1.4.1.2.1.3 | Implicit VR LE, Explicit VR LE |
| Study Root Q/R – Move | 1.2.840.10008.5.1.4.1.2.2.2 | Implicit VR LE, Explicit VR LE |
| Patient Root Q/R – Move | 1.2.840.10008.5.1.4.1.2.1.2 | Implicit VR LE, Explicit VR LE |
| Storage SOP Classes (see 9) | various | Implicit VR LE, Explicit VR LE, RLE Lossless (configurable) |

Every context accepts the same transfer syntaxes. Besides the two native ones, `[frontend.scp] compressed_transfer_syntaxes` lists the compressed ones accepted; by default RLE Lossless (1.2.840.10008.1.2.5), the only one allowed so far. Set to `[]`, only the native syntaxes are accepted. Of the syntaxes proposed for a context, the first in the requestor's order that the SCP accepts is chosen. A context none of whose transfer syntaxes is accepted is rejected with result 4 (transfer-syntaxes-not-supported).

#### 7.2.1.3 Association Initiation

The DICOM-GATEWAY-SCP does not initiate associations for its primary role. As part of C-MOVE sub-operation forwarding, it initiates a C-STORE outbound association to the move destination (described under DIMSE SCU AE, §7.2.2).

#### 7.2.1.4 Association Acceptance

**Real-World Activity: Receive C-ECHO**

The SCP accepts C-ECHO-RQ on the Verification SOP class. It issues an echo test against the configured backend and returns C-ECHO-RSP (Success) if the backend is reachable, or C-ECHO-RSP (Failure) if not.

**Real-World Activity: Receive C-FIND**

The SCP accepts C-FIND-RQ on Study Root or Patient Root Q/R – Find SOP classes. It decodes the identifier, dispatches a query to the backend, and returns one C-FIND-RSP (Pending) per match followed by a final C-FIND-RSP (Success or Failure).

**Real-World Activity: Receive C-GET**

The SCP accepts C-GET-RQ on Study Root or Patient Root Q/R – Get SOP classes. It retrieves instances from the backend and sends each as a C-STORE-RQ sub-operation on the same association. A C-GET-RSP (Pending) is sent after each sub-operation; a final C-GET-RSP (with success, warning, or failure status) closes the operation.

**Real-World Activity: Receive C-MOVE**

The SCP accepts C-MOVE-RQ on Study Root or Patient Root Q/R – Move SOP classes. After retrieving instances from the backend, it opens a separate C-STORE outbound association to the specified move destination and forwards each instance. C-MOVE-RSP (Pending) is sent after each successful or failed sub-operation; a final C-MOVE-RSP closes the operation.

**Real-World Activity: Receive C-STORE**

The SCP accepts C-STORE-RQ for any Storage SOP class listed in 9. It forwards the dataset to the configured backend and returns C-STORE-RSP (Success or Failure).

---

### 7.2.2 DIMSE SCU Application Entity

#### 7.2.2.1 Sequencing of Real-World Activities

The SCU backend is invoked by the BackendTrait interface. For each invocation, it:
1. Acquires a connection semaphore permit (max `max_connections` concurrent outbound associations). The permit is held for the whole operation, including the full duration of a C-GET/C-MOVE transfer. Callers queue when the pool is full, in arrival order, and give up after `acquire_timeout_secs` so a queued caller can be told the gateway is busy instead of waiting indefinitely.
2. Opens a new TCP connection and negotiates the association.
3. Executes the requested DIMSE operation.
4. Releases the association and the semaphore permit.

#### 7.2.2.2 Association Parameters of DIMSE SCU

| Parameter | Value |
|-----------|-------|
| Calling AE title | Configurable (`dimse_client.calling_ae_title`) |
| Called AE title | Configurable (`dimse_client.called_ae_title`) |
| Max PDU size (receive) | 262144 bytes (configurable via `dimse_client.max_pdu_length`); it also bounds the C-STORE PDUs a PACS sends back on a C-GET association, and applies to the C-MOVE sub-operation listener |

#### 7.2.2.3 Association Initiation

**Real-World Activity: C-ECHO (echo test)**

Proposed presentation context: Verification (1.2.840.10008.1.1) with Implicit VR LE.

**Real-World Activity: C-FIND (query)**

Proposed presentation context: Study Root Q/R – Find (1.2.840.10008.5.1.4.1.2.2.1) with Implicit VR LE.

**Real-World Activity: C-GET (retrieve)**

Proposed presentation contexts: Study Root Q/R – Get (1.2.840.10008.5.1.4.1.2.2.3) with Implicit VR LE, plus all Storage SOP classes listed in 9 with Implicit VR LE (for C-STORE sub-operations received from the PACS).

**Real-World Activity: C-MOVE (retrieve)**

Proposed presentation context: Study Root Q/R – Move (1.2.840.10008.5.1.4.1.2.2.2) with Implicit VR LE.

**Real-World Activity: C-STORE (forward)**

Proposed presentation context: the specific Storage SOP class of the instance being forwarded, with Implicit VR LE and Explicit VR LE.

## 7.3 Status Codes

### 7.3.1 General AE Communication and Failure Behavior and Handling

#### 7.3.1.1 Communication Failure Behavior as Association Initiator

If a TCP connection or association negotiation fails, the BackendTrait call returns an error. The frontend responds with the corresponding DIMSE failure status code (see per-service tables below) or HTTP 500.

#### 7.3.1.2 Communication Failure Handling as Association Acceptor

If a PDU receive error occurs on an accepted association, the SCP sends A-ABORT and closes the TCP connection.

### 7.3.2 DIMSE Services

#### 7.3.2.5 Storage Service

##### 7.3.2.5.1 SCU of the Storage SOP Classes – C-STORE

| Status | Code | Meaning |
|--------|------|---------|
| Success | 0x0000 | Destination accepted the instance |

Any non-zero C-STORE-RSP status from the destination is logged as a failure; the sub-operation counter is incremented accordingly.

##### 7.3.2.5.2 SCP of the Storage SOP Classes – C-STORE

| Status | Code | Meaning |
|--------|------|---------|
| Success | 0x0000 | Instance forwarded to backend |
| Failure – Unable to Process | 0xC000 | Backend store error (any exception) |

#### 7.3.2.7 Query/Retrieve Service

##### 7.3.2.7.1 SCU of the Q/R FIND SOP Classes – C-FIND

The SCU does not explicitly inspect C-FIND-RSP status codes; Pending (0xFF00) responses are collected, Success (0x0000) terminates collection, and any other code is treated as failure.

##### 7.3.2.7.2 SCU of the Q/R MOVE SOP Classes – C-MOVE

| Status | Code | Meaning |
|--------|------|---------|
| Success | 0x0000 | All sub-operations completed |

Any failure or warning in C-MOVE-RSP from the upstream PACS is logged and surfaced to the calling frontend as a backend error.

##### 7.3.2.7.3 SCP of the Q/R FIND SOP Classes – C-FIND

| Status | Code | Meaning |
|--------|------|---------|
| Pending – matches continuing | 0xFF00 | One result dataset follows |
| Success – matching complete | 0x0000 | All matches returned |
| Failure – Unable to Process | 0xC000 | Backend query error (any exception) |

##### 7.3.2.7.4 SCP of the Q/R MOVE SOP Classes – C-MOVE

| Status | Code | Meaning |
|--------|------|---------|
| Pending | 0xFF00 | One sub-operation completed; progress update |
| Success | 0x0000 | All sub-operations succeeded |
| Warning – Incomplete | 0xB000 | Some sub-operations succeeded, some failed |
| Failure – Unable to Process | 0xC000 | Unknown destination or all sub-operations failed |

The same status codes apply to C-GET-RSP (replacing Move with Get).

### 7.3.3 DICOM Web Services

#### 7.3.3.1 General Status Codes

##### 7.3.3.1.1 Common Transaction as Origin Server

| HTTP Status | Meaning |
|-------------|---------|
| 200 OK | Request succeeded |
| 204 No Content | No results found (WADO-RS) |
| 400 Bad Request | Malformed request (STOW-RS missing boundary) |
| 409 Conflict | All stores failed |
| 500 Internal Server Error | Backend error |

##### 7.3.3.1.2 Common Transaction as User Agent

Non-2xx responses from the upstream server are treated as errors and propagated to the frontend as backend failures.

#### 7.3.3.3 Studies Web Service

##### 7.3.3.3.1 Retrieve Transaction as Origin Server

See 7.3.3.1.1.

##### 7.3.3.3.2 Retrieve Transaction as User Agent

See 7.3.3.1.2.

##### 7.3.3.3.3 Store Transaction as Origin Server

See 7.3.3.1.1.

##### 7.3.3.3.4 Store Transaction as User Agent

See 7.3.3.1.2.

##### 7.3.3.3.5 Search Transaction as Origin Server

See 7.3.3.1.1.

##### 7.3.3.3.6 Search Transaction as User Agent

See 7.3.3.1.2.
