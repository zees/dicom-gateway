# Plan: Server-Push Send — DICOM Browser

## Context

The gateway-side plan (`plan-05-send-rs.md`) adds SEND-RS Origin Server support: a client can POST
a send-request and the gateway pushes matching instances to a third-party STOW-RS destination without
any data flowing through the client.

This plan describes the **DICOM Browser** side: extending its existing transfer capability from a
single "Trans-Move" mode into a full three-mode **Send** feature. The distinction is which party
carries the data:

| Mode | Who carries data | Source → Destination | Browser role |
|------|-----------------|---------------------|--------------|
| **Direct** (Trans-Move, current) | Browser | any → any | data pipe |
| **C-MOVE Push** (new) | Source SCP | DIMSE SCP → DIMSE AET | orchestrator only |
| **SEND-RS Push** (new) | Origin Server | DICOMweb → DICOMweb URL | orchestrator only |

**C-MOVE Push**: the browser issues a C-MOVE-RQ with a Move Destination set to an *external* AET
(not the browser's own listener). The source SCP delivers the data directly to that AET; the browser
only monitors C-MOVE-RSP status counters. No local C-STORE listener is needed.

**SEND-RS Push**: the browser POSTs a send-request to the DICOMweb source server with a destination
URL. The server pushes via STOW-RS; the browser polls GET for progress.

The key constraint on C-MOVE Push: the destination AET must already be registered on the source
SCP — the browser cannot inject that configuration. For SEND-RS Push any reachable URL may be used
as destination.

---

## Gaps

| # | Gap | Location |
|---|-----|----------|
| 1 | No SEND-RS HTTP client — no POST/GET to `/send-requests/{tx_uid}` | `src/backend/dicomweb.rs` |
| 2 | No SEND-RS response parser for Group 0000 DICOM JSON | new `src/backend/send_rs.rs` |
| 3 | No DICOM UID generator for client-supplied transaction UIDs | new helper |
| 4 | `TransMoveTransport` implicit (always Direct); no server-push variants | `src/ui/trans_move_dialog.rs` |
| 5 | Background worker has no polling loop for SEND-RS | `src/ui/trans_move_dialog.rs` |
| 6 | No C-MOVE Push path — C-MOVE always targets the browser's own listener | `src/backend/dimse.rs` |
| 7 | C-MOVE-RSP counter monitoring not exposed independently of data receipt | `src/backend/dimse.rs` |
| 8 | No unified saved-destination list (AETs + URLs) in config | `src/config.rs` |
| 9 | `TransMoveDialog` UI has no server-push toggle or destination picker | `src/ui/trans_move_dialog.rs` |
| 10 | `TransMoveUpdate` channel has no server-push counter variant | `src/ui/trans_move_dialog.rs` |
| 11 | Multi-study scope needs one SEND-RS transaction per study | `src/ui/trans_move_dialog.rs` |

**Not in scope**: DIMSE source → DICOMweb AET push (no standard mechanism), FileSystem source
(no server to push from), C-MOVE Proxy detection.

---

## Implementation Plan

### Step 1 — New module `src/backend/send_rs.rs`

Owns all SEND-RS-specific types, the response parser, and the UID generator. These are used by
the DICOMweb backend (Step 2) and the worker (Step 5).

**Types:**

```rust
#[derive(Debug, Clone, PartialEq, Default)]
pub enum SendRsStatus { #[default] Pending, Success, Warning, Failure }

#[derive(Debug, Clone, Default)]
pub struct SendRsResult {
    pub status:      SendRsStatus,
    pub remaining:   u16,
    pub completed:   u16,
    pub failed:      u16,
    pub warning:     u16,
    pub failed_uids: Vec<String>,
    /// Raw HTTP status code (200 = terminal, 202 = pending).
    pub http_status: u16,
    /// Server-requested polling interval from Retry-After header (seconds).
    pub retry_after: Option<u64>,
}

pub enum SendRsScope<'a> {
    Studies,
    Series   { study_uid:  &'a str },
    Instances { study_uid: &'a str, series_uid: &'a str },
}
```

**Response parser** (Annex @, Table @.1-1 — Group 0000 DICOM JSON):

```rust
pub fn parse_send_result(json: &serde_json::Value, http_status: u16) -> SendRsResult {
    // (0000,0900) Status — u16 hex: 0xFF00=Pending, 0x0000=Success,
    //                                0xB000=Warning, 0xA702=Failure
    // (0000,1020) Remaining   (1C: present when Pending)
    // (0000,1021) Completed
    // (0000,1022) Failed
    // (0000,1023) Warning
    // (0008,0058) Failed SOP Instance UID List (1C: when failed > 0 and not Pending)
    …
}
```

**Transaction UID generator:**

```rust
/// DICOM UID from a random UUID: 2.25.<uuid-as-128bit-decimal>
pub fn new_transaction_uid() -> String {
    let n = u128::from_be_bytes(*uuid::Uuid::new_v4().as_bytes());
    format!("2.25.{n}")
}
```

Expose from `src/backend/mod.rs`:

```rust
pub mod send_rs;
pub use send_rs::{SendRsResult, SendRsStatus, SendRsScope, new_transaction_uid, parse_send_result};
```

---

### Step 2 — SEND-RS HTTP client on `DicomwebBackend`

Add to the `impl DicomwebBackend` block in `src/backend/dicomweb.rs`. Both methods share the same
URL-building logic (scope → path segment) and call `parse_send_result()`.

**Issue a send transaction:**

```rust
pub fn post_send_request(
    &self,
    scope:           SendRsScope<'_>,
    tx_uid:          &str,
    destination_url: &str,
    extra_params:    &[(String, String)],  // StudyInstanceUID / etc. filter
) -> Result<SendRsResult, BackendError> {
    // URL:
    //   Studies:   {base}/studies/send-requests/{tx_uid}
    //   Series:    {base}/studies/{study}/series/send-requests/{tx_uid}
    //   Instances: {base}/studies/{study}/series/{series}/instances/send-requests/{tx_uid}
    //
    // Query: destination={pct-encoded URL}, ...extra_params
    // POST with empty body; Accept: application/dicom+json
    // 202 → parse body + Retry-After header → return result
    // 409 → Err("duplicate transaction UID — retry with a new UID")
    // other 4xx/5xx → Err(status + body text)
}
```

**Poll for result:**

```rust
pub fn get_send_result(
    &self,
    scope:  SendRsScope<'_>,
    tx_uid: &str,
) -> Result<SendRsResult, BackendError> {
    // GET same path (no query params)
    // 202 → parse body → status = Pending
    // 200 → parse body → status = terminal
    // 404 → Err("transaction not found")
    // 410 → Err("transaction expired (410 Gone)")
}
```

Add `SendRsCapable` trait so the transport layer can detect capability without knowing the concrete type:

```rust
// src/backend/mod.rs
pub trait SendRsCapable: Send + Sync {
    fn post_send_request(&self, scope: SendRsScope<'_>, tx_uid: &str,
        destination_url: &str, extra_params: &[(String,String)])
        -> Result<SendRsResult, BackendError>;
    fn get_send_result(&self, scope: SendRsScope<'_>, tx_uid: &str)
        -> Result<SendRsResult, BackendError>;
}

pub trait DicomBackend: Send + Sync {
    // … existing methods unchanged …

    /// Returns Some when this backend can act as a SEND-RS User Agent.
    /// Default: None (DIMSE and FileSystem backends).
    fn as_send_rs_capable(&self) -> Option<&dyn SendRsCapable> { None }

    /// Returns Some when this backend can issue C-MOVE to an external AET.
    /// Default: None (DICOMweb and FileSystem backends).
    fn as_cmove_push_capable(&self) -> Option<&dyn CMovePushCapable> { None }
}
```

`DicomwebBackend` implements `SendRsCapable` and overrides `as_send_rs_capable()`.

---

### Step 3 — C-MOVE Push on `DimseBackend`

Add `CMovePushCapable` trait and implement it on `DimseBackend` in `src/backend/dimse.rs`.

```rust
// src/backend/mod.rs
pub trait CMovePushCapable: Send + Sync {
    /// Issue C-MOVE-RQ to the source SCP with an external Move Destination.
    /// Calls on_progress for each C-MOVE-RSP Pending received.
    /// Returns Ok(()) on terminal Success; Err on Warning or Failure (caller
    /// inspects final counters from the last on_progress call).
    fn cmove_push(
        &self,
        scope:           &CMovePushScope,
        destination_aet: &str,
        on_progress:     &mut dyn FnMut(CMovePushProgress),
    ) -> Result<(), BackendError>;
}

pub struct CMovePushScope {
    pub study_uid:  String,
    pub series_uid: Option<String>,   // None = study level
    pub sop_uid:    Option<String>,   // None = series level
}

pub struct CMovePushProgress {
    pub remaining:  u16,
    pub completed:  u16,
    pub failed:     u16,
    pub warning:    u16,
    pub status:     u16,   // raw C-MOVE-RSP status word (0xFF00=Pending, 0x0000=Success, …)
}
```

**Implementation in `DimseBackend`:**

1. Open a DIMSE association to the source SCP (reuse the existing association helper).
2. Send C-MOVE-RQ:
   - Query/Retrieve Level = STUDY / SERIES / IMAGE depending on scope
   - Identifier dataset: StudyInstanceUID (+ SeriesInstanceUID / SOPInstanceUID as applicable)
   - Move Destination AE Title = `destination_aet`
3. Read C-MOVE-RSP PDUs in a loop:
   - Each Pending RSP (0xFF00) → call `on_progress` with current counters
   - Terminal RSP (0x0000 / 0xB000 / 0xA702) → call `on_progress` once more, then return
4. No local C-STORE listener is opened — the sub-operations go to `destination_aet`, not the browser.

`DimseBackend` overrides `as_cmove_push_capable()` to return `Some(self)`.

---

### Step 4 — Unified send-destination list in `src/config.rs`

Add a global list of named send destinations to `Config`. These are shown in the Send dialog
regardless of which source connection is active, since they represent the known DICOM nodes
in the environment.

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SendDestination {
    /// DIMSE AE — used for C-MOVE Push.
    Dimse {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// AE Title as registered on the source SCP (e.g. "WORKSTATION").
        ae_title: String,
    },
    /// DICOMweb URL — used for SEND-RS Push or Direct STOW-RS.
    DicomWeb {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        url: String,
    },
}

impl SendDestination {
    pub fn display_label(&self) -> String { … }
    pub fn address(&self) -> &str { … }   // ae_title or url
    pub fn kind(&self) -> AddressKind { … }
}
```

Add to `Config`:

```rust
pub struct Config {
    pub connections: Vec<Connection>,
    pub last_connection_idx: Option<usize>,
    #[serde(default)]
    pub send_destinations: Vec<SendDestination>,   // NEW
}
```

**Connection settings dialog** (`src/ui/connection_settings_dialog.rs`): add a tab or section
"Send Destinations" with add/edit/delete for `SendDestination` entries. Both DIMSE AE Titles
and DICOMweb URLs share the list.

---

### Step 5 — Extend `TransMoveRequest` and the worker channel

**Transport enum** (replaces the implicit "always Direct"):

```rust
pub enum TransMoveTransport {
    /// Browser retrieves then stores — works for all source/destination combos.
    Direct,
    /// Source SCP pushes to an external DIMSE AE Title via C-MOVE.
    CMovePush { destination_aet: String },
    /// DICOMweb origin server pushes to a destination URL via STOW-RS.
    SendRsPush { destination_url: String },
}
```

**Updated `TransMoveRequest`:**

```rust
pub struct TransMoveRequest {
    pub spec:           TransMoveSpec,
    pub source:         TransMoveSource,
    pub target_address: String,        // kept for Direct mode / display
    pub transport:      TransMoveTransport,   // NEW — defaults to Direct
}
```

**New `TransMoveUpdate` variant** (shared by both push modes — both produce counters):

```rust
pub enum TransMoveUpdate {
    SeriesStart { label: String, total: usize },
    InstanceDone { … },    // unchanged — Direct mode only
    Log { message: String, is_error: bool },
    Done { total_done: usize, total_errors: usize },

    /// Emitted by both C-MOVE Push and SEND-RS Push on each poll/RSP.
    ServerPushProgress {
        label:     String,   // study UID or description for display
        completed: u16,
        failed:    u16,
        warning:   u16,
        remaining: u16,
    },
}
```

---

### Step 6 — New worker paths

Add two functions alongside `run_backend_trans_move` in `src/ui/trans_move_dialog.rs`.
The top-level `run_trans_move` dispatches on `transport`:

```rust
fn run_trans_move(source, target, spec, cancel, tx, ctx) {
    match transport {
        TransMoveTransport::Direct         => run_backend_trans_move(…),
        TransMoveTransport::CMovePush {..} => run_cmove_push(…),
        TransMoveTransport::SendRsPush {..} => run_send_rs_push(…),
    }
}
```

**`run_cmove_push()`:**

```rust
fn run_cmove_push(
    source:          Arc<dyn DicomBackend>,
    spec:            TransMoveSpec,
    destination_aet: String,
    cancel:          Arc<AtomicBool>,
    tx:              Sender<TransMoveUpdate>,
    ctx:             egui::Context,
) {
    let capable = source.as_cmove_push_capable().expect("checked before dispatch");
    let mut total_done = 0u32;
    let mut total_errors = 0u32;

    for study in &spec.studies {
        if cancel.load(Ordering::Relaxed) { break; }
        for series in &study.series {          // iterate collected scope
            let scope = CMovePushScope { … };
            let label = …;
            let result = capable.cmove_push(&scope, &destination_aet, &mut |p| {
                let _ = tx.send(TransMoveUpdate::ServerPushProgress {
                    label: label.clone(),
                    completed: p.completed,
                    failed: p.failed,
                    warning: p.warning,
                    remaining: p.remaining,
                });
                ctx.request_repaint();
            });
            match result {
                Ok(()) => total_done += 1,
                Err(e) => { total_errors += 1; log error … }
            }
        }
    }
    tx.send(TransMoveUpdate::Done { total_done: total_done as usize, total_errors: total_errors as usize });
}
```

**`run_send_rs_push()`:**

```rust
fn run_send_rs_push(
    source:          Arc<dyn DicomBackend>,
    spec:            TransMoveSpec,
    destination_url: String,
    cancel:          Arc<AtomicBool>,
    tx:              Sender<TransMoveUpdate>,
    ctx:             egui::Context,
) {
    let capable = source.as_send_rs_capable().expect("checked before dispatch");
    // For each study in spec.studies:
    //   1. Determine scope (instances / series / studies level) from spec structure
    //   2. Generate tx_uid = new_transaction_uid()
    //   3. Call capable.post_send_request(scope, &tx_uid, &destination_url, &params)
    //      → on error: log, count, continue
    //   4. Polling loop:
    //      a. Sleep retry_after secs (default 5, clamp 2–30)
    //      b. Call capable.get_send_result(scope, &tx_uid)
    //      c. Send TransMoveUpdate::ServerPushProgress
    //      d. If terminal or cancel → break
    //   5. Accumulate totals from final result.completed / .failed
    // Send TransMoveUpdate::Done
}
```

**Scope selection logic** (shared helper, used by both workers):

- 1 study, 1 series, 1 instance → instance-level
- 1 study, 1 series, N instances → series-level
- 1 study, N series → study-level, one transaction per study
- N studies → study-level, one transaction per study (loop)

---

### Step 7 — UI changes in `TransMoveDialog`

**Destination picker** — replaces the plain free-text address field for push modes:

```
Target:  [ WORKSTATION (AET) ▼ ]  [+ custom…]
         ↑ populated from Config.send_destinations
```

For Direct mode the existing free-text input (with history combo) remains as-is.

When "Server Push" is selected the picker shows only entries from `Config.send_destinations`.
A "custom…" option opens a small inline input for a free-text AET or URL (also saved to the
list on confirm).

**Transport selector** — shown when source supports at least one push mode:

```
[ Direct ]   [ Server Push ]     ← radio buttons
              ↑ shown only when source.as_send_rs_capable().is_some()
                or source.as_cmove_push_capable().is_some()
```

When "Server Push" is selected, the destination picker filters entries compatible with the
available push mechanism:
- Source is DICOMweb (`as_send_rs_capable()` → Some): show only `SendDestination::DicomWeb` entries
- Source is DIMSE (`as_cmove_push_capable()` → Some): show only `SendDestination::Dimse` entries

The chosen destination feeds `TransMoveTransport` in the request:

```rust
let transport = match (&self.push_enabled, &chosen_destination) {
    (true, SendDestination::Dimse { ae_title, .. }) =>
        TransMoveTransport::CMovePush { destination_aet: ae_title.clone() },
    (true, SendDestination::DicomWeb { url, .. }) =>
        TransMoveTransport::SendRsPush { destination_url: url.clone() },
    _ =>
        TransMoveTransport::Direct,
};
```

**Progress display for push modes** — handle `ServerPushProgress` in `apply_update()`:

```rust
TransMoveUpdate::ServerPushProgress { label, completed, failed, warning, remaining } => {
    // Replace last log line for same label rather than appending every poll tick
    // to avoid flooding the log area.
    // Display: "  [label]  ✓ 12  ✗ 0  ⚠ 0  ↻ 45 remaining"
}
```

No per-instance progress bar for push modes — only the aggregate counter row. The existing
`done_in_series` / `total_in_series` progress bar is shown for Direct mode only.

---

### Step 8 — Scope mapping

The `TransMoveSpec` built by `app/trans_move.rs` already encodes the tree selection.
No change is needed there: the worker reads `spec.studies` and decides scope level as described
in Step 6. The `build_trans_move_spec()` function in `app/trans_move.rs` remains unchanged.

---

## Critical Files

| File | Change |
|------|--------|
| `src/backend/send_rs.rs` (new) | `SendRsResult`, `SendRsStatus`, `SendRsScope`, `SendRsCapable`, `parse_send_result()`, `new_transaction_uid()` |
| `src/backend/mod.rs` | Re-export `send_rs`; add `SendRsCapable`, `CMovePushCapable`, `CMovePushScope`, `CMovePushProgress` traits; add opt-in methods to `DicomBackend` |
| `src/backend/dicomweb.rs` | Implement `SendRsCapable`; add `post_send_request()`, `get_send_result()` |
| `src/backend/dimse.rs` | Implement `CMovePushCapable`; add `cmove_push()` — C-MOVE-RQ to external AET, read RSP counters only |
| `src/config.rs` | Add `SendDestination` enum; add `Config.send_destinations` |
| `src/ui/connection_settings_dialog.rs` | Add Send Destinations tab for editing the list |
| `src/ui/trans_move_dialog.rs` | Add `TransMoveTransport`, `TransMoveUpdate::ServerPushProgress`, destination picker, push toggle, `run_cmove_push()`, `run_send_rs_push()` |
| `src/app/trans_move.rs` | Pass `transport` field in `TransMoveRequest`; read `send_destinations` from config for the picker |

---

## Reusable Existing Code

- `DicomwebBackend` HTTP client and URL builder — extend directly for SEND-RS calls
- DIMSE association helper in `DimseBackend` — reuse for opening the C-MOVE-RQ association
- `TransMoveUpdate` channel — add one new variant; `Done` / `Log` unchanged
- `classify_address()` — used to distinguish AET from URL in destination picker
- `uuid` crate (already a dependency) — used in `new_transaction_uid()`
- Existing `TransMoveDialog` progress and log area — reuse; add one new display branch

---

## Code Path Summary

| Scenario | Source backend | Transport | Data flows through |
|----------|---------------|-----------|-------------------|
| DICOMweb → DICOMweb (direct) | `DicomwebBackend` | Direct | Browser |
| DICOMweb → DICOMweb URL (push) | `DicomwebBackend` | SendRsPush | Origin server |
| DIMSE → DIMSE AET (direct, C-GET) | `DimseBackend` | Direct | Browser |
| DIMSE → DIMSE AET (push, C-MOVE) | `DimseBackend` | CMovePush | Source SCP |
| DIMSE → DICOMweb URL (direct) | `DimseBackend` | Direct | Browser (C-GET + STOW) |
| LocalFiles → any | `LocalFiles` | Direct | Browser |

---

## Verification

1. **Unit tests** for `parse_send_result()` — all four status codes:
   - `0xFF00` → `SendRsStatus::Pending`, `remaining` populated
   - `0x0000` → `SendRsStatus::Success`, `completed` populated
   - `0xB000` → `SendRsStatus::Warning`
   - `0xA702` → `SendRsStatus::Failure`, `failed_uids` populated

2. **Unit test** for `new_transaction_uid()`:
   - Starts with `"2.25."`
   - Max 64 chars
   - Only digits and dots

3. **Manual integration — SEND-RS Push** (browser + running gateway + a second STOW-RS receiver):
   ```
   1. Set source = gateway DICOMweb address
   2. Add "Test Receiver" (URL http://localhost:8081/wado) to Send Destinations
   3. Open Send dialog on a study node → select Server Push → pick "Test Receiver"
   4. Click Send
   Expected: log shows initial SEND-RS counters updating, then "✓ Complete"
   ```

4. **Manual integration — C-MOVE Push** (browser + DIMSE SCP + a second DIMSE AE):
   ```
   1. Set source = hospital PACS (DIMSE)
   2. Add "WORKSTATION" (AET) to Send Destinations
   3. Open Send dialog on a study → select Server Push → pick "WORKSTATION"
   4. Click Send
   Expected: C-MOVE-RSP counters appear in log, WORKSTATION receives the data
   ```

5. **Fallback test**: Direct mode with same source/target → existing retrieve+store path, unchanged
   per-instance progress bar.

6. **Toggle visibility**: Server Push toggle is hidden for FileSystem source; destination picker
   shows only compatible destination types (Dimse entries for DIMSE source, DicomWeb entries for
   DICOMweb source).
