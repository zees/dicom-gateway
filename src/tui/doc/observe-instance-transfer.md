# Plan: Observe Instance Transfers in TUI

## Context

Users need visibility into which DICOM instances are flowing through the gateway — which arrived (from which peer) and which were sent out (to which destination). The current TUI only shows active associations and counters; there is no per-instance transfer history. The config/status panels take too much vertical space; compressing them frees room for two new scrollable, selectable transfer lists.

---

## New Layout

```
┌─ Title (1 line) ─────────────────────────────────────────────────────────┐
├─ Config strip (Length(4)) ───────────────────────────────────────────────┤
│ ┌DIMSE SCP─────┐┌DICOMWeb srv──┐│┌DIMSE SCU─────┐┌DICOMWeb cli─┐┌Archive┐│
│ │addr|TLS|N as ││addr|TLS|N req│││host:port|N op ││url|N ops    ││dir|N  ││
│ └──────────────┘└──────────────┘│└──────────────┘└─────────────┘└───────┘│
├─ Transfer panels (Min(8)) ───────────────────────────────────────────────┤
│ ┌ Incoming ──────────────────────┐┌ Outgoing ─────────────────────────┐  │
│ │  1  1.2.840.10008...1.789     ││  1  1.2.840.10008...1.123         │  │
│ │  2  1.2.840.10008...2.456 ◄  ││  2  1.2.840.10008...2.789         │  │
│ │  3  1.2.840.10008...3.123     ││                                    │  │
│ └────────────────────────────────┘└────────────────────────────────────┘  │
├─ Logs (Percentage(30)) ──────────────────────────────────────────────────┤
│  14:23:45 INFO  C-STORE archived                                   │#│   │
└──────────────────────────────────────────────────────────────────────────┘
```

Vertical constraints (after title):
- Config strip: `Constraint::Length(4)` (border + 2 lines + border)
- Transfer panels: `Constraint::Min(8)`
- Logs: `Constraint::Percentage(30)`

---

## Definitions

- **Incoming**: DICOM instance successfully received by the gateway via either:
  - DIMSE C-STORE (SCP path): source = peer AET + IP
  - DICOMWeb STOW-RS (HTTP server path): source = HTTP client IP (no AET; use empty string or "—")

- **Outgoing**: DICOM instance successfully sent from the gateway via either:
  - DIMSE C-STORE SCU (C-GET sub-ops, C-MOVE sub-ops): destination = peer AET + IP
  - DICOMWeb WADO-RS (HTTP server path, gateway serving instances to an HTTP client): destination = HTTP client IP (no AET; use "—")

---

## Step 1 — `src/tui/state.rs`: New Data Structures

Add `TransferEntry`:
```rust
#[derive(Clone, Debug)]
pub struct TransferEntry {
    pub seq:                u64,
    pub sop_instance_uid:   String,
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_class_uid:      String,
    pub peer_aet:           String,   // source AET (incoming) or dest AET (outgoing)
    pub peer_addr:          String,   // source addr (incoming) or dest addr (outgoing)
    pub time:               std::time::SystemTime,
}
```

Add to `GatewayState`:
```rust
pub incoming: Mutex<VecDeque<TransferEntry>>,
pub outgoing: Mutex<VecDeque<TransferEntry>>,
```

Initialize both in `GatewayState::new()` with `VecDeque::new()`.

Add methods:
```rust
pub fn push_incoming(&self, entry: TransferEntry) {
    let mut q = self.incoming.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= 200 { q.pop_front(); }
    q.push_back(entry);
}
pub fn push_outgoing(&self, entry: TransferEntry) { /* same, 200 cap */ }
```

Add to `ScpAssocGuard`:
```rust
pub fn gateway_state(&self) -> &Arc<GatewayState> { &self.state }

pub fn peer_info(&self) -> (String, String) {
    // returns (peer_addr, peer_aet)
    if let Ok(g) = self.state.scp_assocs.lock() {
        if let Some(e) = g.iter().find(|e| e.id == self.id) {
            return (e.peer_addr.clone(), e.peer_aet.clone());
        }
    }
    (String::new(), String::new())
}
```

---

## Step 2 — `src/dimse/scp/handler.rs`: Record Transfers

### 2a. Helper for extracting Study/Series UIDs

Add private helper (reuses existing `decode_dataset`):
```rust
fn extract_transfer_uids(data: &[u8], ts: &str) -> (String, String) {
    // Returns (study_uid, series_uid), empty strings on failure
    use dicom_core::Tag;
    const STUDY_UID:  Tag = Tag(0x0020, 0x000D);
    const SERIES_UID: Tag = Tag(0x0020, 0x000E);
    match decode_dataset(data, ts) {
        Ok(obj) => {
            let st = obj.element_opt(STUDY_UID).and_then(|e| e.to_str().ok().map(|s| s.trim().to_string())).unwrap_or_default();
            let se = obj.element_opt(SERIES_UID).and_then(|e| e.to_str().ok().map(|s| s.trim().to_string())).unwrap_or_default();
            (st, se)
        }
        Err(_) => (String::new(), String::new()),
    }
}
```

### 2b. Record incoming C-STORE in `run_association()` — zero hot-path penalty

The C-STORE-RSP must be sent to the peer *before* any recording work. Recording must never block the response.

Change `handle_cstore()` to return the Study/Series UIDs it already had to decode, avoiding a second parse:
```rust
async fn handle_cstore(...) -> Result<(String, String)> {
    // LocalArchive branch: already calls extract_instance_metadata() — return study/series UIDs from there
    // DicomWeb branch: no decode needed for forwarding — return (String::new(), String::new())
}
```

In `run_association()`, the sequence becomes:
```
1. handle_cstore() → backend store + returns (study_uid, series_uid)
2. Send C-STORE-RSP immediately
3. tokio::spawn background task → push_incoming(TransferEntry { ... })
```

The background task is fire-and-forget (just a mutex lock + VecDeque push), so the spawn overhead is negligible and the peer sees zero added latency.

Add `use crate::tui::state::TransferEntry;` to imports.

### 2c. Record outgoing C-STORE sub-ops (C-GET)

Change `handle_cget` signature to accept gateway state + peer info:
```rust
async fn handle_cget<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    backend: &Backend,
    gateway: &Arc<GatewayState>,
    peer_aet: &str,
    peer_addr: &str,
) -> Result<()>
```

In `run_association()`, update call site:
```rust
let (peer_addr, peer_aet) = guard.peer_info();
handle_cget(&mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, backend,
            guard.gateway_state(), &peer_aet, &peer_addr).await
```

Inside `handle_cget`, after each successful `do_cstore_subop()`, record outgoing:
```rust
Ok(status) => {
    update_counters(status, ...);
    // record outgoing for both DicomWeb and LocalArchive branches
    // subop/si has sop_class_uid + sop_instance_uid
    // study_uid/series_uid from request identifier or object
    gateway.push_outgoing(TransferEntry { ... });
}
```

For the DicomWeb branch: Study/Series available from `wi.object` via element_opt.
For the LocalArchive branch: `si.study_instance_uid` and `si.series_instance_uid` available directly.

### 2d. Record outgoing C-MOVE sub-ops

Add `gateway: Arc<GatewayState>`, `dest_aet: String`, `dest_addr: String` to `CmoveItem`:
```rust
struct CmoveItem {
    sop_class_uid: String,
    sop_instance_uid: String,
    study_instance_uid: String,
    series_instance_uid: String,
    dataset_bytes: Vec<u8>,
    transfer_syntax: String,
}
```

And add `gateway: Arc<GatewayState>`, `dest_aet: String`, `dest_addr: String` parameters to `run_cmove_inner()`. Inside the loop, after each successful `execute_cstore()`, call `gateway.push_outgoing(...)`.

Populate study/series UIDs for CmoveItem from the same sources as C-GET (wi.object or si.*).

### 2e. Record incoming STOW-RS (DICOMWeb server path)

Location: `src/dicomweb/server/stow/handlers.rs`

The axum handlers already have access to `Arc<GatewayState>` (since `http_active` is tracked there). After each instance is successfully processed and stored, extract UIDs from the already-parsed DICOM object and call `gateway.push_incoming(TransferEntry { incoming: true, ... })`.

The HTTP client IP comes from the axum `ConnectInfo<SocketAddr>` extractor already present (or extractable) in the handler. No AET is available; `peer_aet` is set to an empty string.

Study/Series UIDs: The `StowInstance` struct currently only has SOP class + SOP instance UIDs. Extend it to also carry `study_instance_uid` and `series_instance_uid`, extracted via `element_opt` on the parsed `dicom_obj` during `parse_instances()`.

### 2f. Record outgoing WADO-RS (DICOMWeb server path)

Location: `src/dicomweb/server/wado/handlers.rs` (or equivalent WADO-RS retrieval handler)

When the HTTP server sends an instance in a WADO-RS multipart response, record an outgoing entry. The handler already has the gateway state and the HTTP client IP. For each instance part written to the response, call `gateway.push_outgoing(TransferEntry { incoming: false, peer_aet: String::new(), peer_addr: client_ip, ... })`.

Study/Series/SOP UIDs are available from the backend response (archive row or WADO-RS client result).

---

## Step 3 — `src/tui/mod.rs`: Interactive UI State

Add enum and state:
```rust
#[derive(PartialEq, Clone, Copy)]
enum FocusPanel { None, Incoming, Outgoing }
```

In `run_tui_loop`, add variables:
```rust
let mut focus = FocusPanel::None;
let mut incoming_sel: usize = 0;
let mut outgoing_sel: usize = 0;
let mut detail_entry: Option<crate::tui::state::TransferEntry> = None;
```

Update `render::render()` call to pass the new UI state (see Step 4 for signature).

Key binding additions/changes:

| Key | Action |
|-----|--------|
| `Tab` | Cycle: None → Incoming → Outgoing → None |
| `↑` | If focused: move selection up in panel; else scroll logs up |
| `↓` | If focused: move selection down in panel; else scroll logs down |
| `Enter` | Open detail dialog for selected item in focused panel |
| `Esc` | Close detail dialog if open; else unfocus (set focus = None) |

When focus changes, clamp `incoming_sel`/`outgoing_sel` to valid range.

Update title bar text:
```
" dicom-gateway 0.5.0  │  Tab focus  ↑↓ select/scroll  Enter details  Esc close  q quit  c cert "
```

---

## Step 4 — `src/tui/render.rs`: New Layout and Panels

### 4a. UiState struct (defined in render.rs or as pub in mod.rs)

```rust
pub struct UiState {
    pub focus: FocusPanel,
    pub incoming_sel: usize,
    pub outgoing_sel: usize,
    pub detail_entry: Option<TransferEntry>,
}
```

New `render()` signature:
```rust
pub fn render(frame: &mut Frame, state: &GatewayState, ui: &UiState, log_scroll: u16, show_cert_dialog: bool) -> u16
```

### 4b. New vertical layout

```rust
let [title_area, config_area, transfers_area, logs_area] = Layout::default()
    .direction(Direction::Vertical)
    .constraints([
        Constraint::Length(1),
        Constraint::Length(4),
        Constraint::Min(8),
        Constraint::Percentage(30),
    ])
    .areas(content_area);
```

### 4c. Config strip

Split `config_area` into frontends | separator | backends:
```rust
let [fe_area, sep_area, be_area] = Layout::default()
    .direction(Direction::Horizontal)
    .constraints([Constraint::Percentage(40), Constraint::Length(1), Constraint::Percentage(60)])
    .areas(config_area);

let [scp_a, dw_srv_a] = Layout::default()
    .direction(Direction::Horizontal)
    .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
    .areas(fe_area);

let [scu_a, dw_cli_a, arc_a] = Layout::default()
    .direction(Direction::Horizontal)
    .constraints([Constraint::Ratio(1,3), Constraint::Ratio(1,3), Constraint::Ratio(1,3)])
    .areas(be_area);
```

The `sep_area` renders a vertical bar using a `Paragraph` with `│` repeated for each line, styled in dark gray — visually separating "FRONTENDS" from "BACKENDS".

Panels and their titles:
- `scp_a` → ` DIMSE SCP ` (frontend)
- `dw_srv_a` → ` DICOMWeb server ` (frontend, was "DICOMWeb HTTP frontend")
- `scu_a` → ` DIMSE SCU ` (backend)
- `dw_cli_a` → ` DICOMWeb client ` (backend, was "DICOMWeb backend")
- `arc_a` → ` Archive `

Each renders a Block with 2 content lines (address on line 1, active count on line 2). TLS indicator stays in the block title for the two frontend panels.

### 4d. Transfer panels

Split `transfers_area` 50/50:
```rust
let [incoming_area, outgoing_area] = Layout::default()
    .direction(Direction::Horizontal)
    .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
    .areas(transfers_area);
```

Each panel renders using `render_transfer_panel()`:
- Border with title ` Incoming ` or ` Outgoing `; border color cyan when focused, default otherwise
- Lock the queue, collect into Vec (newest last = highest index)
- Each row: `  {seq:>4}  {shortened_uid}` 
- Selected row rendered with `Style::default().add_modifier(Modifier::REVERSED)`
- Scroll offset: keep selected item visible
- Empty state: dimmed "no transfers yet"

### 4e. UID shortening helper

```rust
fn shorten_uid(uid: &str, max_width: usize) -> String {
    if uid.len() <= max_width { return uid.to_string(); }
    if max_width < 8 { return uid[..max_width.min(uid.len())].to_string(); }
    let avail = max_width.saturating_sub(3); // "..."
    let left = avail / 2;
    let right = avail - left;
    format!("{}...{}", &uid[..left], &uid[uid.len()-right..])
}
```

### 4f. Detail dialog

Triggered when `ui.detail_entry.is_some()`. Centered popup (80% x 60%):
```
┌─ Instance Details ─────────────────────────────────────────────────┐
│                                                                      │
│  SOP Instance:  1.2.840.10008.5.1.4.1.1.2.1.12345678...            │
│  Study UID:     1.2.840.113619.2.25.1234567890...                   │
│  Series UID:    1.2.840.113619.2.25.9876543210...                   │
│  SOP Class:     1.2.840.10008.5.1.4.1.1.2                           │
│                 CT Image Storage                                     │
│                                                                      │
│  Source AET:    PACS_SOURCE            (for incoming)               │
│  Source addr:   192.168.1.100:11112                                 │
│                                                                      │
│  Time:          14:23:45                                             │
│                                                                      │
│  Press Esc to close                                                  │
└──────────────────────────────────────────────────────────────────────┘
```

Label is "Source AET" / "Source addr" for incoming; "Dest AET" / "Dest addr" for outgoing (requires knowing direction — store `is_incoming: bool` in `TransferEntry`, or use two separate types).

### 4g. SOP Class name lookup

Use `dicom-dictionary-std` (already part of the dicom-rs family, version `"0.9"` to match). Add to `Cargo.toml`:
```toml
dicom-dictionary-std = "0.9"
```

In `render.rs`, look up the name via the standard UID dictionary:
```rust
use dicom_dictionary_std::StandardDataDictionary;
use dicom_core::dictionary::UidDictionary;

fn sop_class_name(uid: &str) -> &'static str {
    StandardDataDictionary
        .by_uid(uid)
        .map(|e| e.name())
        .unwrap_or("")
}
```

This covers all standard DICOM SOP classes without any manual table.

---

## Step 5 — Direction flag in TransferEntry

Add `pub incoming: bool` to `TransferEntry` so the detail dialog can label the peer field correctly.

---

## Files Modified

| File | Changes |
|------|---------|
| `Cargo.toml` | Add `dicom-dictionary-std = "0.9"` |
| `src/tui/state.rs` | Add `TransferEntry`, new `GatewayState` fields + methods, `ScpAssocGuard::gateway_state()` + `peer_info()` |
| `src/dimse/scp/handler.rs` | `extract_transfer_uids()` helper, record incoming after C-STORE, thread gateway state through `handle_cget`/`handle_cmove`, record outgoing in both, add fields to `CmoveItem` |
| `src/dicomweb/server/stow/handlers.rs` | Extend `StowInstance` with Study/Series UIDs, record incoming after each successful store |
| `src/dicomweb/server/wado/handlers.rs` | Record outgoing for each instance part written to WADO-RS multipart response |
| `src/tui/mod.rs` | `FocusPanel` enum, UI state variables, updated key bindings, updated render call |
| `src/tui/render.rs` | `UiState` struct, new layout, compact config strip, `render_transfer_panel()`, `render_transfer_detail_dialog()`, `shorten_uid()`, `sop_class_name()` |

---

## Housekeeping

Copy this plan document to `src/tui/doc/observe-instance-transfer.md` at the start of implementation (create the `doc/` directory if it doesn't exist).

---

## Verification

1. `cargo build` — no warnings/errors
2. Run the gateway with a config that has DIMSE SCP and a backend
3. Send a C-STORE via DIMSE (`storescu`) — entry appears in Incoming list with source AET + IP
4. POST an instance via STOW-RS (HTTP) — entry appears in Incoming list with source IP, no AET
5. Tab to Incoming panel, navigate with ↑/↓, press Enter — detail dialog shows all UIDs + peer info
6. Send a C-GET from a DICOM client — sub-op entries appear in Outgoing list with destination AET + IP
7. Retrieve an instance via WADO-RS (HTTP GET) — entry appears in Outgoing list with client IP, no AET
8. Verify UID shortening works at different terminal widths
9. Verify ring buffer: after 200+ transfers, oldest entries are dropped
