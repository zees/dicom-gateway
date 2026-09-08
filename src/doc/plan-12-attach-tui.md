# Plan 12 — Attach the TUI to a running service

> **Status: implemented** (Changes 1–6). See "Implementation notes" at the end.

Companion to [plan 11](plan-11-service-tray-gui.md). Adds an **Observe** button
per instance: opens a terminal running `dicom-gateway attach --config <toml>`,
which renders the **existing** TUI against a service in another process.

## Feasibility summary

Better than expected. The decisive fact is in
[render.rs:58-64](../tui/render.rs#L58-L64):

```rust
pub fn render(frame: &mut Frame, state: &GatewayState, ui: &UiState,
              log_scroll: u16, show_cert_dialog: bool) -> u16
```

The whole 795-line render module reads `&GatewayState` and **nothing else** —
no runtime handle, no sockets, no archive, no tokio. It is already a pure
function of a state struct. So if a client process can materialise a
`GatewayState` from a snapshot received over IPC, *every pane renders
unchanged*: no reimplementation, no parallel TUI definition, no divergence
between console and attached mode.

The work is therefore not "refactor the TUI" but "make `GatewayState`
serialisable and ship it over a socket". Estimated ~600 lines net, most of it
mechanical.

### What is coupled to the in-process gateway

Auditing every access, the surface is small:

| Access | Where | Portable? |
| --- | --- | --- |
| `cfg` (static config, TLS cert details) | render.rs:93,107,584 | yes — computed once at startup |
| `scp_assocs` | render.rs:195 | **`started: Instant`** — process-local, see O1 |
| 4 atomics (`http_active`, `scu_active`, `dw_backend_active`, `archive_active`) | render.rs:205-291 | yes |
| `logs` ring buffer | render.rs:688 | yes — but empty under a service, see O2 |
| `incoming` / `outgoing` | render.rs:338,341 | yes — already carry `seq` |
| `archive_store.delete_subscription` | mod.rs:244,311-318 | **no** — see O3 |
| `stop_tx.send(true)` on `q` | mod.rs:126,134 | **semantics change** — see O4 |

Everything else (scroll offsets, selection, tab, dialogs) is local `UiState`
and needs no IPC at all.

### Obstacles

**O1 — `Instant` is not portable.** `ScpAssocEntry.started: Instant`
([state.rs:78](../tui/state.rs#L78)) is a process-local monotonic clock
reading; it is meaningless in another process. The wire format carries
`age_ms: u64` instead and the client reconstructs
`Instant::now() - Duration::from_millis(age_ms)`. `TransferEntry.time` is
already `SystemTime` and needs no such treatment.

**O2 — a service has no in-memory logs.** `TuiLogLayer` is installed only on
the `use_tui` branch of `init_logging` ([main.rs:635-637](../main.rs#L635-L637)),
and services run with `use_tui = false`. `state.logs` is therefore empty in
exactly the case this plan cares about — the attached log pane would be blank.
On Windows it is worse: `run_service` never calls `init_logging` at all
(plan 11, F3), so there is no logging of any kind.

**O3 — the subscriptions dialog talks to SQLite directly.**
`state.archive_store.get()` → `store.delete_subscription(&id)`
([mod.rs:311-318](../tui/mod.rs#L311-L318)). The client process has no
`ArchiveStore`. It *could* open the same SQLite file (WAL permits multi-process
access), but that makes the observer a second writer, which is worth avoiding.
Route it over IPC instead.

**O4 — `q` means "shut down the gateway".** [mod.rs:133-135](../tui/mod.rs#L133-L135)
sends on `stop_tx`. In attached mode `q` must *detach*, leaving the service
running — otherwise glancing at a production instance kills it. This is the
single most important behavioural difference and must be visible in the UI, not
just in code.

---

## Change 1 — Always populate the observable state

In `init_logging`, install `TuiLogLayer` on **both** branches, not just the TUI
one. It writes into a bounded `VecDeque` (capacity 1000, [state.rs:181](../tui/state.rs#L181))
and costs a mutex push per event — negligible, and it is the buffer the
attached client reads.

Add a monotonic `seq: u64` to `LogLine` (from the existing `next_id` counter or
its own) so the client can request deltas rather than the whole ring on every
tick.

Gate with `[log] ring_buffer = true` (default on) for anyone who wants it off.

Depends on plan 11 Change 2 for Windows, where `init_logging` is not called at all.

---

## Change 2 — A serialisable snapshot

New `src/tui/snapshot.rs`:

```rust
#[derive(Serialize, Deserialize)]
pub struct GatewaySnapshot {
    pub proto:      u32,              // wire version, refuse on mismatch
    pub pid:        u32,
    pub version:    String,           // service binary version
    pub started_unix: u64,            // service uptime
    pub cfg:        GatewayConfigDto, // sent once, on hello
    pub scp_assocs: Vec<ScpAssocDto>, // age_ms instead of Instant
    pub http_active: u32, pub scu_active: u32,
    pub dw_backend_active: u32, pub archive_active: u32,
    pub logs:     Vec<LogLineDto>,      // > since_log_seq only
    pub incoming: Vec<TransferDto>,     // > since_xfer_seq only
    pub outgoing: Vec<TransferDto>,
}
```

with `From<&GatewayState>` on the service side and, on the client side,
`fn apply(&self, state: &GatewayState)` that pushes deltas into the same ring
buffers. `GatewayConfig` and `FrontendTlsCertInfo` gain `Serialize`/`Deserialize`
derives; the rest are DTOs because of O1.

`TransferEntry.seq` already exists ([state.rs:80](../tui/state.rs#L80)), so
delta transfer is nearly free: at 4 Hz an idle instance sends an empty payload
of a few hundred bytes.

---

## Change 3 — IPC endpoint in the gateway

Endpoint, chosen for the "run in place" layout from plan 11:

* Unix: `<config dir>/.dicom-gateway-<stem>.sock`, mode `0600`
  (`$XDG_RUNTIME_DIR` if the config dir is read-only)
* Windows: `\\.\pipe\dicom-gateway-<stem>`

Both are covered by existing dependencies — `tokio::net::UnixListener` and
`tokio::net::windows::named_pipe` are in `tokio = { features = ["full"] }` — so
this adds **no new crate**. Protocol is newline-delimited JSON over `serde_json`,
also already present.

```
→ {"cmd":"hello","proto":1}
← {"proto":1,"pid":…,"version":"0.9.0","cfg":{…}}
→ {"cmd":"poll","since_log_seq":412,"since_xfer_seq":88}
← {…delta snapshot…}
→ {"cmd":"list_subscriptions"} | {"cmd":"delete_subscription","id":"…"}
```

Spawned from `run_frontend` alongside the other frontends and shut down on the
same `stop_rx`. If the listener cannot bind, log a warning and carry on — the
gateway must never fail to start because observation is unavailable.

### Access control

This channel exposes transfer metadata (patient-adjacent UIDs and peer AETs)
and can delete FHIR subscriptions. It is not a debug port.

* Unix: `0600`, owned by the service user, plus an `SO_PEERCRED` check that the
  peer uid matches the service uid or is 0. `--observe-group <grp>` relaxes to
  `0640` for a system-scope service running under a different account.
* Windows: named pipe with an explicit protected DACL and
  `PIPE_REJECT_REMOTE_CLIENTS`. LocalSystem, Administrators and the pipe's
  owner get full access; one further principal — `[observe] group`, defaulting
  to the owner of the config file — gets read/write on the byte stream only.
  That default is what makes a service observable at all: the SCM has no
  user-scope services, so every instance runs as LocalSystem while the tray
  never elevates, and the owner ACE resolves to LocalSystem rather than to the
  operator.
* **Read-only by default.** `list_subscriptions` and `delete_subscription`
  require `[observe] allow_control = true`; when it is off the attached TUI
  greys the `s` dialog's delete action and says why. "Stop the service" is
  deliberately *not* an IPC verb — the tray already does that through the
  proper elevated path.
* Off entirely with `[observe] enabled = false`.

---

## Change 4 — `dicom-gateway attach`

```
dicom-gateway attach --config <toml>     # derives socket path from the stem
dicom-gateway attach --socket <path>
```

The client:

1. connects, does `hello`, refuses on `proto` mismatch with a clear message
   ("service is 0.9.0, client is 0.10.0 — versions must match");
2. builds a local `Arc<GatewayState>` from `cfg`;
3. polls at the TUI's existing tick rate, applying deltas;
4. runs the **existing** `run_tui_loop`.

No tokio runtime needed on the client for a blocking socket — but reusing the
async transport is simpler; either is fine.

Reconnect handling matters: if the service restarts (`Restart=on-failure`), the
attached TUI should show a red "disconnected — retrying" banner and re-`hello`
rather than exiting. Observing a crash-looping instance is precisely when you
want the TUI attached.

---

## Change 5 — Make the TUI loop mode-aware

Smallest viable change to `run_tui_loop` (330-line `mod.rs`; `render.rs` is
untouched):

1. Replace the `stop_tx: &Arc<watch::Sender<bool>>` parameter with

   ```rust
   enum TuiMode {
       Embedded { stop_tx: Arc<watch::Sender<bool>> },   // q = quit gateway
       Attached { client: AttachClient },                // q = detach
   }
   ```

2. `q` → `stop_tx.send(true)` in `Embedded`, plain `break` in `Attached`.
   The title bar shows `ATTACHED — pid 4711 — q: detach` so the difference is
   unmistakable at a glance.
3. The subscriptions dialog goes through a trait
   (`trait Subscriptions { fn list(&self); fn delete(&self, id: &str); }`)
   implemented once over `archive_store` and once over the IPC client, replacing
   the direct `state.archive_store.get()` calls at mod.rs:244 and 311.

That is the entire refactoring. Everything else — layout, panes, dialogs,
scrolling, cert dialog, detail dialog — is untouched, so console and attached
mode cannot drift apart.

---

## Change 6 — The tray button

`Observe` spawns a terminal running `dicom-gateway attach --config <abs>`. This
is the least portable part of the whole plan, because launching a terminal has
no standard.

* **Linux**: try in order `$DICOM_GATEWAY_TERMINAL`, `$TERMINAL`,
  `x-terminal-emulator`, then a table of known emulators with their (differing)
  exec flags — `konsole -e`, `gnome-terminal --`, `xfce4-terminal -x`,
  `alacritty -e`, `kitty`, `wezterm start --`. Expose a
  `terminal_command` setting with a `{cmd}` placeholder for anything unlisted.
  Your KDE session resolves to `konsole -e`.
* **Windows**: `wt.exe` if present, else `cmd /c start "" dicom-gateway attach …`.
* **Fallback**: if nothing is found, show the command with a *Copy* button
  rather than failing silently.

### Two better uses of the same IPC

1. **Live counters in the tray rows.** Once the snapshot endpoint exists, the
   tray can poll it directly and show active associations / recent transfers
   per row in egui — no terminal, no TUI, and arguably the thing you actually
   want at a glance. This is a strictly smaller job than Change 6 and I would
   build it first.
2. **`--json` one-shot.** `dicom-gateway attach --json` prints a single
   snapshot and exits — trivial to add, and it makes the instance scriptable
   for monitoring without any of the terminal-spawning machinery.

---

## Honest scoping note

Plan 11's built-in log viewer (Change 7 there) already answers most of
"observe a running service": the log pane is the bottom 30% of the TUI, and the
service writes the same content to `logs/<stamp>_<stem>.log`. What the attached
TUI adds over tailing that file is the **live** part — active association table,
per-frontend concurrency counters, the transfer panels, the cert dialog — which
the log genuinely does not contain.

So: build plan 11 first, ship the log viewer, and see whether the live counters
in the tray row (idea 1 above) close the remaining gap before committing to the
terminal-spawning path. Changes 1–4 are the durable part and are useful on their
own; Change 6 is the optional finish.

## Sequencing

| Step | Content | Value alone |
| --- | --- | --- |
| 1 | Change 1 — always fill the ring buffer | prerequisite; also fixes a real gap |
| 2 | Changes 2 + 3 — snapshot + IPC endpoint | enables `--json` monitoring |
| 3 | Tray live counters (idea 1) | high value, no terminal needed |
| 4 | Changes 4 + 5 — `attach` + mode-aware loop | full TUI over IPC |
| 5 | Change 6 — Observe button | convenience wrapper |

## Verification

* Round-trip test: build a `GatewayState`, snapshot it, apply to a fresh state,
  assert the rendered frame buffers are identical (ratatui's `TestBackend`
  makes this a real assertion, not a smoke test).
* `age_ms` reconstruction across a snapshot boundary keeps association ages
  monotonic.
* Permission tests: a second uid cannot open the unix socket; the pipe DACL
  rejects a non-admin, non-owner client.
* Attach to a service, `systemctl restart` it, confirm the client reconnects
  rather than exiting.
* Attach, press `q`, confirm via `systemctl is-active` that the service is
  **still running** — the O4 regression test.


---

## Implementation notes

The feasibility claim held: `render.rs` is untouched, and the attached TUI is
the same 795 lines drawing a `GatewayState` fed from snapshots.

Deviations:

1. **Wire types live in the library**, not `src/tui/snapshot.rs` — the tray
   application needs them too and cannot link the gateway binary. `Snapshot`
   is a plain data type in `dicom_gateway::snapshot`; `capture`/`apply` became
   free functions in `src/tui/wire.rs`, next to `GatewayState`.

2. **`Response::Subscriptions` had to become a struct variant.** As
   `Subscriptions(Vec<SubscriptionDto>)` under `#[serde(tag = "reply")]` it
   failed *at run time* — serde's internally-tagged representation cannot
   serialize a newtype variant wrapping a sequence. Found by exercising the
   socket directly, not by the compiler.

3. **`--json` prints hello + snapshot together**, which makes it a usable
   one-shot health probe rather than just a debug dump.

4. **Live counters in the tray (Change 6, idea 1) were built**, and are the
   more useful half: no terminal involved.

### Verified on Linux

The ring buffer is populated in a service with no TUI (obstacle O2); QIDO
traffic against a running instance appears in an attached snapshot; protocol
mismatch, malformed requests and the `allow_control` gate all return clean
errors; `attach` without a TTY refuses with a pointer to `--json`.

`attach`'s interactive rendering and the O4 regression test (`q` detaches
without stopping the service) were **not** exercised — both need a real
terminal. The code path is the shared `run_tui_loop` with `TuiMode::Attached`,
whose `on_quit` is a no-op.
