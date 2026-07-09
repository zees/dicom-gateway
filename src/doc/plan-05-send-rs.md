# Plan: DICOM Supplement 248 — DICOMweb Send (SEND-RS) Implementation

## Context

DICOM Supplement 248 (April 2026, Public Comment) adds **SEND-RS** ("Server-Enabled Network Delivery by RESTful Services") to DICOMweb. This is the DICOMweb equivalent of DIMSE's C-MOVE operation: a client asks an origin server to push matching DICOM instances to a third-party destination URL. The supplement is still in public comment, so no final normative text exists yet, but it is stable enough to plan against.

The dicom-gateway is a natural fit for the **Origin Server** role: it already supports find (QIDO-RS), retrieve (WADO-RS), and store (STOW-RS) across all three backends. SEND-RS is a composition of find + retrieve + STOW-to-destination.

---

## Inconsistencies Found

The following gaps exist between Supplement 248 and the current architecture:

| # | Gap | Location |
|---|-----|----------|
| 1 | No `/send-requests/` endpoints in Axum router | `src/dicomweb/server/mod.rs:88-113` |
| 2 | `BackendTrait` has no `send()` method | `src/backend.rs:119-124` |
| 3 | No transaction state store (required for async 202 polling pattern) | `src/app_state.rs` (none) |
| 4 | Send Request Response Module (Annex @) serialization missing — new DICOM JSON with Group 0000 tags (Status, counters, Failed UIDs) | New module needed |
| 5 | Destination is an absolute URL; current C-MOVE destination is an AE Title | Config/dispatch |
| 6 | C-MOVE SCP Proxy Option (C.4.2.3.1.2) not implemented | `src/dimse/scp/handler.rs` |
| 7 | C-MOVE Alternative Sub-op Mechanism (C.4.2.3.1.1) not implemented | `src/backend.rs` |
| 8 | No `[send]` config section for AE-title-to-URL mapping (proxy mode) | `src/config.rs` |
| 9 | DCS conformance sections N.5.3.2.X, N.6.3.2.X, N.7.3.3.3.X1-X4 absent | `doc/dcs/` |

**Not in scope for this plan** (supplement still open issues): cancellation of Send Transactions (closed issue 3), security supplement tie-in (issue 13).

---

## Implementation Plan

### Step 1 — New shared data types in `src/backend.rs`

Add after `InstanceData` (around line 76):

```rust
/// A request to send matching instances to a remote STOW-RS endpoint.
pub struct SendRequest {
    pub transaction_uid: String,
    pub destination_url: String,   // percent-decoded absolute URL of destination STOW-RS
    pub scope: InstanceId,         // Study / Series / Instance to send
    pub query: FindQuery,          // search filter from query params
}

/// Per-instance send outcome counters (mirrors C-MOVE response).
#[derive(Default, Clone)]
pub struct SendResult {
    pub status:     SendStatus,
    pub remaining:  u16,
    pub completed:  u16,
    pub failed:     u16,
    pub warning:    u16,
    pub failed_uids: Vec<String>,
}

#[derive(Default, Clone, PartialEq)]
pub enum SendStatus { #[default] Pending, Success, Warning, Failure }
```

### Step 2 — `execute_send()` as a free function, not on `BackendTrait`

`BackendTrait` is **not** extended with a `send()` method. The reason: C-MOVE and SEND-RS are functionally equivalent at the protocol level but differ at the implementation level in one key way:

- **C-MOVE-RQ** carries explicit UIDs — no `find()` step needed; `backend.retrieve()` is the entry point
- **SEND-RS POST** carries search query params — needs `find()` first, then `retrieve()` per match

Putting delivery inside `BackendTrait` would also leak STOW transport logic into the backend abstraction. Instead, SEND-RS orchestration lives as a free function in `src/dicomweb/server/send/`:

```rust
// src/dicomweb/server/send/execute.rs
pub async fn execute_send(
    backend: &dyn BackendTrait,
    stow: &StowClient,        // constructed from destination_url by the handler
    query: &FindQuery,
    token: Option<&str>,
) -> Result<SendResult> {
    let matches = backend.find(query, token).await?;
    // for each match: backend.retrieve() → stow.store_instance() → update counters
    …
}
```

This keeps `BackendTrait` unchanged and makes the shared primitives explicit:

| Path | Find | Retrieve | Deliver |
|------|------|----------|---------|
| C-MOVE current | — | `backend.retrieve()` | C-STORE (DIMSE) |
| C-MOVE + Alt Sub-op (Prio 2) | — | `backend.retrieve()` | `StowClient` |
| SEND-RS origin server (Prio 1) | `backend.find()` | `backend.retrieve()` | `StowClient` |
| C-MOVE Proxy Option (Prio 3) | — | — (delegated) | HTTP SEND-RS POST |

`StowClient` gains a `new_with_base_url(url: &str)` constructor (add to `src/dicomweb/client/stow.rs`) so both the SEND-RS handler and the C-MOVE Alternative Sub-op handler can point it at an arbitrary destination URL.

### Step 3 — Transaction state store

Add to `src/app_state.rs`:

```rust
use std::collections::HashMap;
use tokio::sync::RwLock;
use crate::backend::{SendResult, SendStatus};

pub struct SendState {
    pub result: SendResult,
    pub created_at: std::time::Instant,
}

// Inside AppState:
pub send_requests: RwLock<HashMap<String, SendState>>,
```

- Insert entry with `status = Pending, remaining = N` before spawning the send task
- Update entry atomically as instances are processed
- Expire entries after a configurable TTL (default: 1 hour) or on next poll after completion (410 Gone path)
- 409 Conflict: if `transaction_uid` already exists in the map and is not expired

### Step 4 — Send Request Response Module serialization

New file `src/dicomweb/server/send/response.rs`:

Serializes `SendResult` to `application/dicom+json` per Annex @, Table @.1-1:

```rust
// Status codes mirror C-MOVE (PS3.4 Table C.4-2):
// Success=0x0000, Warning=0xB000, Failure=0xA702, Pending=0xFF00 (=65280)
pub fn send_result_to_dicom_json(r: &SendResult) -> serde_json::Value { … }
```

Tags used (Group 0000, as permitted by Annex @ note):
- `(0000,0900)` Status
- `(0000,1020)` Remaining (1C: required when Pending)
- `(0000,1021)` Completed
- `(0000,1022)` Failed
- `(0000,1023)` Warning
- `(0008,0058)` Failed SOP Instance UID List (1C: required when not Pending and failed > 0)

### Step 5 — New Axum routes (`src/dicomweb/server/send/`)

New module `src/dicomweb/server/send/` with `mod.rs` and `handlers.rs`.

**Routes to add** (mandatory resources per Table 10.X.1-1 Native column):

```
POST /studies/send-requests/{transaction_uid}
     ?destination={URL}&{search_params}*            → send_studies
GET  /studies/send-requests/{transaction_uid}        → check_send_studies

POST /studies/{study_uid}/series/send-requests/{transaction_uid}
     ?destination={URL}&{search_params}*            → send_series_in_study
GET  /studies/{study_uid}/series/send-requests/{transaction_uid}
                                                    → check_send_series_in_study

POST /studies/{study_uid}/series/{series_uid}/instances/send-requests/{transaction_uid}
     ?destination={URL}&{search_params}*            → send_instances_in_series
GET  /studies/{study_uid}/series/{series_uid}/instances/send-requests/{transaction_uid}
                                                    → check_send_instances_in_series
```

**Handler logic for POST (Send Transaction)**:

```
1. Extract destination URL from query params (400 if missing/invalid)
2. Check for duplicate transaction_uid → 409 Conflict
3. Register pending SendState in app_state.send_requests
4. Spawn tokio::task for the actual send (calls backend.send())
5. Return 202 Accepted immediately with initial SendResult payload
   + Retry-After: 30 header
   (Return 200 OK synchronously only if backend completes in < ~100ms — not expected for production)
```

**Handler logic for GET (Check Send Result)**:

```
1. Look up transaction_uid in app_state.send_requests
   → 404 Not Found if absent
   → 410 Gone if TTL expired but UID still recorded
2. Return current SendResult as application/dicom+json
   + 202 if still Pending, 200 if terminal (Success/Warning/Failure)
   + Retry-After: N if Pending
```

**Wire routes into router** in `src/dicomweb/server/mod.rs:88`:

```rust
pub mod send;
// …
.route("/studies/send-requests/{tx_uid}", post(send::handlers::send_studies).get(…))
// etc.
```

### Step 6 — Config extension (`src/config.rs`)

Extend the existing `[[move_destinations]]` entries with an optional `send_rs_url` field. Presence of the URL selects the SEND-RS proxy path for that destination; absence keeps the current C-STORE behavior. No separate section is needed.

```toml
# Current behavior — C-STORE sub-ops (unchanged)
[[move_destinations]]
ae_title = "WORKSTATION"
host = "192.168.1.20"
port = 11112

# New: SEND-RS proxy — gateway delegates to a remote origin server
[[move_destinations]]
ae_title = "CLOUD_PACS"
send_rs_url = "https://cloud.pacs.example.org/wado/studies"
# no host/port required when send_rs_url is set
```

Changes to `MoveDestinationConfig` in `src/config.rs`:
- Add `send_rs_url: Option<String>`
- Validation: require **at least one** of `(host + port)` or `send_rs_url` — both may be present simultaneously

When both are configured the gateway gains mixed-mechanism capability (Sup 248, C.4.2.3.1.1.5 and C.4.2.3.1.1.7):
- prefer one transport (e.g. STOW, configurable)
- retry a failed sub-operation with the other transport
- maintain a single unified set of sub-op counters across both transports

Also add optional `send_request_ttl_secs: u64` to `[frontend]` (default 3600).

**RET\<port\> auto-routing** always uses the existing C-STORE path — there is no way to know whether the auto-detected IP:port speaks SEND-RS, so the proxy option is not applicable there.

### Step 7 — C-MOVE Proxy Option (stretch goal, not blocking)

This implements PS3.4 Section C.4.2.3.1.2. Whether the gateway handles C-MOVE itself or proxies via SEND-RS is controlled per-destination by the presence of `send_rs_url` in `[[move_destinations]]`.

C-MOVE handler dispatch in `src/dimse/scp/handler.rs`:

```
Incoming C-MOVE-RQ
  │
  ├─ move destination has send_rs_url?
  │     YES → SEND-RS proxy path:
  │             POST {send_rs_url}/send-requests/{generated_txUID}?destination={send_rs_url}&{scope}
  │             poll GET until 200 OK or failure
  │             translate each poll result → C-MOVE-RSP Pending
  │             final poll → C-MOVE-RSP Success/Warning/Failure
  │
  └─ NO (or RET<port> auto-route) → existing C-STORE path (unchanged)
```

Additional requirements:
- Transaction UID generation: derive a deterministic DICOM UID from the incoming DIMSE Message ID + association parameters, or generate a random one
- The gateway acts as both C-MOVE SCP (toward the SCU) and SEND-RS User Agent (toward the origin server)
- Sub-operation counters reported back on the DIMSE association come directly from the SEND-RS polling responses (Annex @, Table @.1-1 maps directly to C-MOVE-RSP fields)

### Step 8 — DCS (Conformance Statement) updates

Update `doc/dcs/` to add:
- `N.5.3.2.X` Send Transactions (SEND-RS) — User Agent + Origin Server roles
- `N.6.3.2.X` Send Transaction configuration parameters (Table N.6-X)
- `N.7.3.3.3.X1-X4` Status codes for Studies Service Send and Check Send Result
- Capabilities Description (`H`) additions: Send Study/Series/Instance entries

---

## Critical Files

| File | Change |
|------|--------|
| `src/backend.rs` | Add `SendRequest`, `SendResult`, `SendStatus`; add `send()` to `BackendTrait` + `Backend` |
| `src/app_state.rs` | Add `send_requests: RwLock<HashMap<String, SendState>>` |
| `src/dicomweb/server/mod.rs` | Register new `send` routes |
| `src/dicomweb/server/send/` (new) | Send + Check Send Result handlers, response module serializer |
| `src/dicomweb/client/stow.rs` | Add `new_with_base_url()` constructor for ad-hoc destination |
| `src/config.rs` | Add `SendDestinationConfig`, `send_request_ttl_secs` |
| `doc/dcs/` | Add SEND-RS conformance sections |

---

## Reusable Existing Code

- `StowClient` (`src/dicomweb/client/stow.rs`) — reuse for sending to destination, just needs a URL override
- `BackendTrait::find()` — already handles all three backends; SEND-RS search reuses this exactly
- `BackendTrait::retrieve()` — already handles all three backends; fetch-before-send reuses this
- `qido::params` parsing (`src/dicomweb/server/qido/params.rs`) — reuse for parsing SEND-RS query parameters into `FindQuery`
- `auth::require_auth` middleware — Send routes go behind the same auth middleware as all other routes

---

## Verification

1. `cargo test` — all existing tests must pass; add new unit tests for:
   - `send_result_to_dicom_json()` covering Pending/Success/Warning/Failure states
   - `Backend::Test::send()` returning a configurable result
   - HTTP handler tests: 202 on first POST, 200 on GET after completion, 409 on duplicate UID

2. Integration smoke test (requires running gateway + a local STOW-RS receiver):
   ```bash
   # Issue a Send Transaction (async)
   curl -X POST "http://localhost:8080/dicomweb/studies/send-requests/1.2.3.99?destination=http%3A%2F%2Flocalhost%3A8081%2Fwado%2Fstudies" -H "Accept: application/dicom+json"
   # Expected: HTTP 202, payload with Status=0xFF00 (Pending)

   # Poll for result
   curl "http://localhost:8080/dicomweb/studies/send-requests/1.2.3.99" -H "Accept: application/dicom+json"
   # Expected: HTTP 200 when done, payload with Status=0x0000 (Success)

   # Duplicate UID
   curl -X POST "http://localhost:8080/dicomweb/studies/send-requests/1.2.3.99?destination=..."
   # Expected: HTTP 409 Conflict
   ```
