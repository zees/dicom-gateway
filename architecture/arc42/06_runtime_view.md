# 6 — Runtime View

The full sequence diagrams live in [../overview.md](../overview.md). This section gives a concise narrative for each major flow.

## Query (C-FIND / QIDO-RS)

1. Client sends C-FIND-RQ (DIMSE) or `GET /studies?…` (HTTP).
2. Frontend parses the request and calls `backend.find(FindQuery { level, identifier })`.
3. Backend translates to QIDO-RS, C-FIND SCU, or SQLite SELECT.
4. Results are returned as `Vec<InMemDicomObject>`.
5. Frontend encodes them as C-FIND pending responses or a `application/dicom+json` array.

## Retrieve (C-GET / WADO-RS)

1. Client sends C-GET-RQ or `GET /studies/:uid/…`.
2. Frontend calls `backend.retrieve(InstanceId)`.
3. Backend fetches instances via WADO-RS, C-GET/C-MOVE sub-ops, or filesystem reads.
4. Results arrive as `Vec<InstanceData>` (raw DICOM bytes + metadata).
5. DIMSE frontend sends C-STORE sub-operations back to the requesting AE; HTTP frontend builds a `multipart/related` response.

## Store (C-STORE / STOW-RS)

1. Client sends C-STORE-RQ or `POST /studies` multipart.
2. Frontend wraps each instance as `InstanceData` and calls `backend.store(…)` per instance.
3. Backend forwards via STOW-RS, outbound C-STORE, or writes to the local archive.
4. Frontend responds with C-STORE-RSP or a JSON `{succeeded, failed}` body.

## C-MOVE destination resolution

```mermaid
flowchart LR
    DEST[MoveDestination AE title]
    RET{RET&lt;port&gt; pattern?}
    AUTO[Auto-route to peer IP:port]
    CFG[Look up in move_destinations config]
    ERR[Error: unknown destination]
    PUSH[C-STORE SCU to destination]

    DEST --> RET
    RET -->|yes| AUTO --> PUSH
    RET -->|no| CFG
    CFG -->|found| PUSH
    CFG -->|not found| ERR
```
