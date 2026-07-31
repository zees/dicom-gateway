# Plan 11 — Service Tray GUI (`dicom-gateway-tray`)

> **Status: implemented.** See "Implementation notes" at the end for where the
> result differs from this plan.

## Motivation

A deployment folder like `~/app/DICOMGateway` holds several configurations
side by side (`gateway.toml`, `archive.toml`), each of which is a separate
gateway instance with its own ports, its own archive directory and its own
log files (`logs/<stamp>_<stem>.log`). Today the only tooling for that folder
is `dicom-gateway-config`, which edits *one* config; installing, starting and
inspecting the instances means `install-service.sh`, `systemctl`, `sc.exe`
and hand-navigating to log files.

This plan adds a third binary, **`dicom-gateway-tray`**: a small tray-resident
application that scans its working directory for `*.toml`, shows one row per
configuration, and offers per row

* install / uninstall as a service,
* start / stop the service,
* open the current log file,

on **Linux (systemd)** and **Windows (SCM)**, with the structure in place for
macOS (launchd) later.

The GUI itself is the easy part. Reading the current code turned up four
prerequisites that must be fixed first — without them the buttons would either
manage the wrong thing or point at files that do not exist.

---

## Findings — why prerequisites are needed

### F1 — Relative paths resolve against the process CWD, not the config

`main.rs::make_log_path` (src/main.rs:617-626) returns a **relative**
`PathBuf::from("logs")`, and `ArchiveConfig::dir` (src/config.rs:296) is used
verbatim — `config.toml` ships `dir = "./dicom-archive"`.

Both therefore land relative to whatever CWD the process happens to have.
Interactively that is the deployment folder, which is why the current layout
works. Under a service it is not:

* the systemd unit written by `install-service.sh` has no `WorkingDirectory=`,
  so systemd's default (`/`) applies — the `dicom-gateway` service user cannot
  create `/logs` at all;
* a Windows service started by SCM inherits `C:\Windows\System32`.

Consequence for this plan: the tray app cannot know where the log file is.

### F2 — The Windows service ignores its config argument

`service::install` passes `--config <path>` as `launch_arguments`
(src/service.rs:133-136), so the path reaches the process as argv. But
`run_service` throws it away and hardcodes

```rust
let config_path = std::path::Path::new("config.toml");   // src/service.rs:74
```

Every installed service therefore runs whatever `config.toml` sits next to the
CWD, regardless of what was installed.

### F3 — The Windows service never initialises logging

`run_service` (src/service.rs:46-105) goes `config::load` → `build_gateway_config`
→ `run_frontend` and never calls `init_logging`. A `dicom-gateway` running as a
Windows service currently produces **no log file at all** — so "open log file"
would have nothing to open on Windows even after F1 and F2 are fixed.

### F4 — Service identity is a single hardcoded constant

`SERVICE_NAME = "DicomGateway"` (src/service.rs:31) is used by `install`,
`uninstall`, `start`, `stop` and `try_dispatch`; `install-service.sh` likewise
hardcodes `dicom-gateway` / `/etc/dicom-gateway/config.toml`. Only one instance
can be installed per machine. The whole premise of this plan is *n* instances
from one folder.

---

## Design decisions (agreed)

| Decision | Choice |
| --- | --- |
| Service scope | **Both**, selectable per row: user-level (`systemctl --user`) or system-wide (`/etc/systemd/system`, Windows SCM) |
| Layout | **Run in place** — `ExecStart` points at the binary and `.toml` where they already are; `logs/` and the archive stay next to the config |
| Packaging | **New binary** `dicom-gateway-tray` (`src/bin/service_gui/`) |
| Platforms | Linux + Windows now; macOS structured for, not implemented |

### Architectural consequence: privileged work lives in the main binary

All service manipulation is implemented as `dicom-gateway service <verb>`
subcommands. The tray app never writes a unit file or talks to SCM itself — it
discovers configs, decides whether elevation is required, and shells out:

```
dicom-gateway service install --config <abs.toml> --scope user|system
dicom-gateway service uninstall --config <abs.toml> --scope user|system
dicom-gateway service start|stop|restart --config <abs.toml> --scope ...
dicom-gateway service status --config <abs.toml> --scope ... --json
```

Benefits: one implementation of the platform logic, testable from a shell,
reusable by `install-service.sh`, and a single well-defined elevation boundary
(`pkexec <binary> service …` / `ShellExecute runas`). Status queries need no
elevation on either platform, so polling never raises a prompt.

---

## Change 1 — Resolve instance paths against the config file's directory

### Goal
Every path an instance owns is deterministic from the config file's location,
independent of CWD, so both the service and the tray app agree on it.

### Approach

1. `make_log_path` takes the log directory from the config's parent:

   ```rust
   fn make_log_path(config_path: &Path) -> Result<(PathBuf, String)> {
       let stem = config_path.file_stem()…;
       let dir = config_path.parent()
           .filter(|p| !p.as_os_str().is_empty())
           .unwrap_or(Path::new("."))
           .join("logs");
       let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
       Ok((dir, format!("{stamp}_{stem}.log")))
   }
   ```

2. Add an optional `[log] dir = "…"` override to `LogConfig`
   (src/config.rs:427-432); when relative it too resolves against the config's
   directory, when absolute it wins.

3. Resolve `ArchiveConfig::dir` the same way, once, in `config::load` — a
   relative `dir` becomes `config_parent.join(dir)` before validation. This is
   the same class of bug and would otherwise make a system-scope service create
   a second, empty archive somewhere else.

### Compatibility
For every existing interactive invocation (`dicom-gateway --config X.toml run`
from the folder containing `X.toml`) the resolved paths are byte-identical to
today's. The behaviour only changes where it was previously broken.

### Tests
* `make_log_path` for `./x.toml`, `/abs/dir/x.toml`, `x.toml` (no parent).
* `config::load` from a `tempfile` dir asserts `archive.dir` came back absolute
  and rooted at the config's parent.

---

## Change 2 — Per-instance Windows services that honour their config

Rework `src/service.rs`:

1. **Derive the service name from the config stem.**

   ```rust
   pub fn service_name(config_stem: &str) -> String { format!("DicomGateway${config_stem}") }
   ```

   with display name `DICOM Gateway ({stem})`. `$` is legal in an SCM name and
   is not valid in a filename component we would otherwise collide with; the
   stem is sanitised to `[A-Za-z0-9._-]` and length-capped at 200 (SCM limit
   is 256). Keep the bare `DicomGateway` name accepted on uninstall so existing
   single-instance installs can still be removed.

   Note: for `SERVICE_TYPE_OWN_PROCESS`, SCM ignores the name passed to
   `StartServiceCtrlDispatcher` and to the control handler registration — the
   name matters for `create_service`/`open_service`. Deriving it consistently
   anyway keeps `services.msc` readable.

2. **`run_service` reads the config path from its own argv** (the
   `launch_arguments` baked into the ImagePath by `install`), falling back to
   `config.toml` next to the executable rather than next to the CWD. Fixes F2.

3. **`run_service` calls `init_logging`** before `run_frontend`, with
   `use_tui = false`. Fixes F3. Requires making `init_logging` and
   `make_log_path` `pub(crate)`.

4. **Add `status()`** returning a small enum (`NotInstalled | Stopped |
   StartPending | Running | StopPending | Failed`) via
   `open_service(name, ServiceAccess::QUERY_STATUS)` → `query_status()`. The
   `NotInstalled` case is distinguished by the `ERROR_SERVICE_DOES_NOT_EXIST`
   error rather than treated as a hard failure.

5. **`uninstall` stops first** and waits for `Stopped` (bounded, ~10 s) before
   `delete()`, otherwise the service lingers as "marked for deletion" until
   reboot and a reinstall of the same name fails.

6. **Set a description and a recovery action** per instance; keep
   `ServiceStartType::AutoStart` but expose `--manual` for instances that
   should not start at boot.

7. Simplify the argv sniffing in `main.rs:89-97`: dispatch-as-service should be
   attempted when the process has *no* recognised subcommand, which is easier
   to state as "`Cli::try_parse` yielded `command == None` and stdout is not a
   console" than as the current allow-list of argv[1] values. Behaviour for the
   documented invocations is unchanged.

---

## Change 3 — `dicom-gateway service <verb>` on all platforms

Replace the four Windows-only subcommands (src/main.rs:191-197) with one
cross-platform `service` subcommand group; keep `install`/`uninstall`/`start`/
`stop` as hidden aliases so the existing `install-service.ps1` keeps working.

```rust
#[derive(Subcommand)]
enum ServiceCmd {
    Install { #[arg(long, value_enum, default_value_t = Scope::User)] scope: Scope,
              #[arg(long)] user: Option<String>,     // system scope only, unix
              #[arg(long)] manual: bool },           // do not enable at boot
    Uninstall { … }, Start { … }, Stop { … }, Restart { … },
    Status { #[arg(long)] json: bool, … },
}
```

### Unix backend (`src/service_unix.rs`, `#[cfg(unix)]`)

Unit name: `dicom-gateway-<stem>.service` (sanitised stem; a plain unit per
instance rather than a `dicom-gateway@.service` template, because the template
instance name cannot carry the arbitrary directory the config lives in).

Generated unit, **user scope** → `~/.config/systemd/user/`:

```ini
[Unit]
Description=DICOM Gateway (<stem>)
After=network.target

[Service]
Type=simple
WorkingDirectory=<config dir>
ExecStart=<abs binary> --config <abs config> --no-tui run
Restart=on-failure
RestartSec=5
KillSignal=SIGINT

[Install]
WantedBy=default.target
```

then `systemctl --user daemon-reload` and `enable --now`. `WorkingDirectory`
is belt-and-braces after Change 1, but keeps any future relative path honest.

**System scope** → `/etc/systemd/system/`, additionally `User=`/`Group=` and
`WantedBy=multi-user.target`. Default the user to **the invoking user**
(`SUDO_USER`/`PKEXEC_UID` when re-executed elevated), not the `dicom-gateway`
system user: running in place means the service must be able to write `logs/`
and the archive directory inside the operator's folder. `--user <name>` selects
a different account explicitly, in which case `service install` warns if that
account cannot write the config directory.

`status` shells to `systemctl [--user] is-active`/`is-enabled` and maps the
output onto the same enum as Windows.

For user scope, `install` also checks `loginctl show-user --property=Linger`
and, if linger is off, reports it in the result (see Change 5) rather than
silently producing a service that dies at logout.

### Windows backend
Delegates to the reworked `src/service.rs` from Change 2.

### macOS (not implemented now)
The `ServiceBackend` trait is the seam: a later `service_macos.rs` writes
`~/Library/LaunchAgents/org.ihe-ro.dicom-gateway.<stem>.plist` and drives
`launchctl bootstrap gui/$UID` / `bootout` / `kickstart` / `print`. LaunchAgents
are user-scope and need no elevation, which is why user scope is the default
everywhere.

### Tests
* Unit-file rendering is a pure function `render_unit(&UnitSpec) -> String`;
  snapshot-test it for both scopes, including a config path containing spaces
  (systemd needs the `ExecStart` argument quoted).
* Stem sanitisation: `my config.toml`, `../evil.toml`, a 300-char stem, a stem
  with `/` or `\`.
* Backends behind a trait so the tray-side logic can be tested against a fake.

---

## Change 4 — The tray application

New binary, mirroring the `config_gui` module layout:

```
src/bin/service_gui/
    mod.rs         # entry point, tray + eframe wiring
    discovery.rs   # *.toml scan, stem → instance model
    instance.rs    # per-row state: scope, status, ports, log path
    service.rs     # spawn `dicom-gateway service …`, parse --json status
    elevate.rs     # pkexec / ShellExecute-runas wrappers
    logs.rs        # newest log file, open / tail
    tray.rs        # #[cfg]-split ksni vs tray-icon
    render.rs      # egui table
```

`Cargo.toml`:

```toml
[[bin]]
name = "dicom-gateway-tray"
path = "src/bin/service_gui/mod.rs"

opener = "0.8"                                   # open log file / folder
[target.'cfg(target_os = "linux")'.dependencies]
ksni = "0.3"                                     # pure-Rust StatusNotifierItem
[target.'cfg(not(target_os = "linux"))'.dependencies]
tray-icon = "0.24"
```

### Discovery
Same rule as `config_gui/mod.rs:31-51`: scan the CWD (overridable by an
optional path argument) for `*.toml`, sort, take the file stem as the display
name. Reject files that fail `config::load` — show them greyed with the parse
error as tooltip rather than hiding them, so a typo is visible instead of a
row silently disappearing. Re-scan on window focus and on a manual refresh.

### Row contents

```
● gateway     DIMSE 11112 · Web 0.0.0.0:5136   [user ▾]  ⏹ Stop  ⟳ Restart  🗑 Uninstall  📄 Log  ✎ Edit
○ archive     DIMSE 11113 · Web 0.0.0.0:5137   [user ▾]  ▶ Start           ⤓ Install     📄 Log  ✎ Edit
```

* status dot: green running / grey stopped / amber pending / red failed /
  hollow not installed, from `service status --json`;
* the ports come from the already-parsed config — cheap orientation and it
  makes a port clash between two instances obvious at a glance;
* scope selector per row (user/system), disabled while the instance is
  installed (changing scope = uninstall + install; the UI offers that as an
  explicit action rather than doing it implicitly);
* **Install/Uninstall** and **Start/Stop** are the same button with swapped
  label, driven by status — install implies enable+start, matching what
  `install-service.sh` does today;
* **Edit** launches `dicom-gateway-config <file>`, tying the two GUIs together;
* buttons disable while an action is in flight.

### Status polling
A background thread runs `service status --json` for every instance every 2 s
while the window is visible, and every 30 s when only the tray icon is showing;
results go over an `mpsc` channel and `ctx.request_repaint()` wakes the UI. No
elevation is involved, so no prompts. Actions bypass the timer and re-poll
immediately on completion.

### Actions
Every action spawns `dicom-gateway service …` on a worker thread and captures
stdout/stderr. On failure the row shows a red banner with the captured stderr
(e.g. systemd's actual error), plus a "copy command" button — far more useful
than a generic "failed" dialog. A rolling action log is kept in a side panel.

---

## Change 5 — Elevation

| | user scope | system scope |
| --- | --- | --- |
| Linux | direct `systemctl --user` — no prompt | `pkexec <binary> service … --scope system` → one polkit dialog per action (a polkit agent is present under KDE/GNOME) |
| Windows | n/a (no user services) | `ShellExecuteW(hwnd, "runas", binary, "service … --scope system", …)` → one UAC prompt per action |
| macOS (later) | `launchctl bootstrap gui/$UID` — no prompt | out of scope |

Rules:

* status/query paths never elevate;
* elevation is per action, not per session — the tray app itself always runs
  unelevated, so an accidental long-lived root GUI is impossible;
* on Windows, `ShellExecuteW` gives no exit code by default: pass
  `SEE_MASK_NOCLOSEPROCESS` via `ShellExecuteExW`, wait on the process handle
  and read its exit code, and have the elevated child write its result to a
  temp file the parent reads (the child's stdout is not inherited);
* if the user cancels the prompt (`ERROR_CANCELLED` / pkexec exit 126), report
  "cancelled", not "failed";
* optional follow-up: ship a polkit policy file granting the operator group
  `org.ihe-ro.dicom-gateway.manage` so system scope stops prompting on
  purpose-built appliances.

---

## Change 6 — Tray integration

Two implementations behind one small `trait TrayHandle { fn set_status(...);
fn events(&self) -> Receiver<TrayEvent>; }`.

**Linux — `ksni`.** Pure-Rust StatusNotifierItem over D-Bus (zbus): no GTK, no
libappindicator, no `libgtk-3-dev` build dependency, and it is the protocol
KDE Plasma implements natively. It runs on its own task and composes cleanly
with the eframe/winit loop because it never touches the GUI thread.

**Windows — `tray-icon`.** `Shell_NotifyIcon` under the hood; needs a Win32
message pump, which winit already provides. Menu events arrive on
`MenuEvent::receiver()`; forward them into the app's channel and
`request_repaint()`.

Menu (both platforms): `Show window` · separator · one submenu per instance
(`Start` / `Stop` / `Open log`) · separator · `Quit`. The submenu makes the
common case — start an instance, glance at the log — possible without ever
opening the window.

**Window lifecycle.** eframe starts with the window hidden
(`ViewportBuilder::with_visible(false)`) unless `--show` is passed. Closing the
window hides it instead of exiting: intercept `viewport.close_requested()` and
answer with `ViewportCommand::CancelClose` + `ViewportCommand::Visible(false)`.
Only the tray's *Quit* really exits. A first-close toast explains this, since a
window that refuses to close is otherwise alarming.

**Single-instance guard.** A lock file (`.dicom-gateway-tray.lock`, `flock` on
unix / `CreateMutexW` on Windows) in the scanned directory; a second launch
signals the first to show its window and exits.

### Risks
* **GNOME has no tray by default** — needs the AppIndicator/AppIndex extension.
  Detect at startup (no StatusNotifierWatcher on the bus) and fall back to a
  normal window with a note, rather than starting invisibly. Your KDE/Wayland
  session is unaffected.
* eframe + a second event source is the main integration unknown; build a
  ~50-line spike (tray icon toggling a hidden eframe window, both platforms)
  before writing the rest of Change 4.

---

## Change 7 — Log access

* Newest log for a stem: `<config dir>/logs/` filtered by suffix
  `_<stem>.log`, max by filename (the `%Y%m%d_%H%M%S` prefix sorts
  lexicographically, so no `stat` calls needed).
* **Open log** → `opener::open` on that file, with **Open logs folder** as a
  secondary action. On Windows `.log` frequently has no registered handler and
  `ShellExecute` then pops the "how do you want to open this file" chooser —
  so also offer a built-in viewer.
* **Built-in viewer** (recommended over relying on an external editor): a
  modal egui window tailing the last ~256 KB with a follow toggle and a filter
  box. It is the only way to see a live service log without leaving the app,
  and it sidesteps the handler problem entirely.
* If no log file exists, say *why* — `[log] file = false` in that config, or
  the service has never started — instead of a bare "not found".
* Retention: an optional "delete logs older than N days" in the folder menu.
  A new file per start (src/main.rs:623) means this folder grows without bound;
  worth surfacing, since nothing prunes it today.

---

## Optional extras (not required for the first cut)

1. **Autostart-at-boot toggle** per row (`systemctl enable/disable`,
   `ServiceStartType` Auto/Demand) shown separately from running state — the
   two are independent and conflating them causes surprises.
2. **Echo test button** reusing `config_gui/echo.rs` — verify a running
   instance answers C-ECHO/OPTIONS without leaving the app.
3. **Port-conflict detection** across the scanned configs, flagged in the UI
   before install rather than as a start failure afterwards.
4. **Desktop notification** when an instance transitions to failed
   (`notify-rust` / `tray-icon` balloon).
5. **Autostart the tray app itself** at login (XDG `.desktop` in
   `~/.config/autostart`, `HKCU\…\Run` on Windows).
6. **"New config" button** creating `<name>.toml` from a template and opening
   `dicom-gateway-config` on it — completes the folder-management story.
7. **Version display** — the tray app knows its own version; showing the
   binary's `--version` next to the folder catches the "binary lags source"
   trap that already exists in the live deployment.
8. **Observe button** — attach the existing TUI to a running service over IPC,
   in a spawned terminal. Feasible and smaller than it sounds; specified
   separately in [plan 12](plan-12-attach-tui.md).

---

## Sequencing

| Step | Content | Independently shippable |
| --- | --- | --- |
| 1 | Change 1 (path resolution) | yes — fixes real service bugs today |
| 2 | Change 2 (Windows per-instance + logging) | yes |
| 3 | Change 3 (`service` subcommands, both platforms) | yes — usable from the shell alone |
| 4 | Tray/eframe spike | — |
| 5 | Changes 4, 5, 7 (tray app) | yes |
| 6 | Change 6 hardening, extras | — |

Steps 1–3 are worth doing regardless of whether the GUI is ever built: they fix
F1–F4, which are defects in the shipped service integration.

`install-service.sh` and `install-service.ps1` become thin wrappers over
`dicom-gateway service install --scope system` once step 3 lands, and
INSTALL.md / doc/manual/06_operations.md need updating for per-instance
service names.

## Verification

* `cargo test` for the pure functions (path resolution, unit rendering, stem
  sanitisation, log selection, status parsing).
* Manual Linux matrix on `~/app/DICOMGateway` with `gateway.toml` +
  `archive.toml`: install both at user scope, confirm two independent units,
  two log files with the right stems, and that `dicom-archive/` is not
  duplicated; then repeat at system scope through pkexec; then reboot with
  linger on.
* Manual Windows matrix: two services visible in `services.msc` with distinct
  names, each writing `logs\<stamp>_<stem>.log` next to its own `.toml`,
  uninstall leaving no "marked for deletion" remnant.
* Cross-check that an interactive `dicom-gateway --config gateway.toml run`
  still writes exactly where it did before Change 1.


---

## Implementation notes

Built as specified, with these deviations, all forced by things found while
building rather than by choice:

1. **Unix socket path limit (new).** `sockaddr_un.sun_path` is 108 bytes; an
   in-folder socket overran it for any moderately nested deployment, and
   `bind()` failed outright. `instance::observe_socket` now falls back to
   `$XDG_RUNTIME_DIR/dicom-gateway-<digest>-<stem>.sock` above 96 bytes, where
   the digest is over the absolute config path so two folders holding a
   `gateway.toml` do not collide. The rule is a pure function of the config
   path, because the gateway and the tray must derive it independently.

2. **`LogConfig::default` was wrong.** `#[serde(default)]` on the `log` field
   meant an omitted `[log]` section produced the *derived* `Default` — log level
   `""`, ignoring `#[serde(default = "default_log_level")]`. Now hand-written.
   Same trap would have silently disabled the new ring buffer.

3. **The file log was unfiltered under the TUI.** In the `use_tui && log.file`
   branch the file layer carried no filter, so it received everything down to
   TRACE regardless of `[log] level`. `init_logging` was restructured around a
   layer vector; the file now honours the configured level. Output volume
   drops for anyone running the TUI with `level = "info"`.

4. **Shared types moved into the library.** `service_ctl` and `observe`
   originally defined `ServiceStatus`/`RunState`/`Scope` and the snapshot wire
   types in the binary, which the tray cannot link. They now live in
   `dicom_gateway::instance`, `dicom_gateway::snapshot` and
   `dicom_gateway::observe_client`; the gateway keeps only the
   `GatewayState` conversions (`src/tui/wire.rs`) and the server.

5. **`ScopeArg`.** `Scope` lives in the library, which does not depend on clap,
   so the CLI takes a `ValueEnum` wrapper that converts.

6. **egui 0.35 API.** `eframe::App` is `fn ui(&mut self, ui: &mut Ui, …)`, not
   `update(&mut self, ctx, …)`, and `TopBottomPanel` is now `Panel::top(id)`.

7. **The tray icon is drawn in code** (`src/bin/service_gui/icon.rs`), not
   taken from the freedesktop icon theme. Theme names gave the application a
   borrowed, unrecognisable icon — and rendered as a literal question mark
   whenever the folder held no instances. Worse, the `tray-icon` path set no
   icon at all, which on Windows and macOS means an invisible tray entry.
   A 32×32 two-way-arrow glyph is now rasterised per state and supplied as a
   pixmap to both backends.

8. **Discovery filters on content, not extension.** Every field in `Config`
   has a default, so `Cargo.toml` and `rust-toolchain.toml` parsed into
   perfectly valid gateway configurations and appeared as installable
   instances. A file now has to carry at least one gateway-specific top-level
   key. Files that look like configs but fail to load are still shown greyed
   with their error; unrelated files are skipped silently.

9. **Only glyphs egui can actually render.** egui bundles a small subset
   (Ubuntu-Light + NotoEmoji + emoji-icon-font); `⤓` (Install) and `✎` (Edit)
   are in none of them and shipped as tofu boxes. Those two are now plain text
   labels, and the row's status dot is *painted* rather than typed — it is the
   most important signal in the row and should not depend on what an icon font
   maps U+25CF to. `render.rs` carries a test that fails on any string literal
   containing a character outside the verified allow-list.

10. **Observe is gated on reachability, not service state.** The first cut
    enabled it on `is_running()`, which only reflects what systemd/SCM report —
    so an instance started from a shell (the normal way during setup and
    debugging) was greyed out despite being perfectly attachable, while a
    service with `[observe] enabled = false` looked attachable and was not.
    The poller now probes the observe endpoint for every instance regardless of
    service state; the row reports "running (not a service)" for an unmanaged
    instance, flags the contradictory "stopped · but responding" case rather
    than hiding it, and the tray icon and menu count what is actually alive.

11. **On Linux the window is a separate process.** Change 6 assumed the tray
    could hide and re-show one window, as it does on Windows and macOS. That is
    impossible on Wayland: winit's `set_visible` is documented "Not possible on
    Wayland" and does nothing, the initial `visible` attribute is ignored so the
    root viewport cannot start hidden, `set_minimized(false)` is ignored and
    `focus_window` is an empty stub (so minimising would strand the window
    permanently), and `eframe::run_native` cannot be re-entered because winit
    refuses to build a second event loop (`EventLoopError::RecreationAttempt`).
    The only remaining mechanism is create-and-destroy, so `src/bin/service_gui/host.rs`
    runs the tray — ksni needs no GUI event loop — and spawns the window as a
    `--window` child process. The child needs no IPC: everything it shows comes
    from the folder, the service manager and the observe sockets, so it
    discovers and polls them itself. `PR_SET_PDEATHSIG` keeps a window from
    outliving a host that is killed rather than quit.

12. **Extras built beyond the first cut:** restart, an autostart checkbox
   separate from run state, port-conflict detection across the folder, log
   pruning, the built-in tail viewer, and live counters per row (idea 1 from
   Change 6 of plan 12).

### Not implemented

* **macOS/launchd.** The `service_ctl` platform seam is in place, but there is
  no backend and no hardware to test one on.
* **polkit policy file.** System-scope actions prompt per action via `pkexec`,
  as planned; the optional "grant an operator group" policy was not added.
* **Notifications, autostart of the tray itself, "New config" button.**
  Optional extras 4–6, not built.

### Verified on Linux (KDE/Wayland)

Two instances installed side by side at user scope from one folder; independent
units; `logs/` and `dicom-archive/` created next to the configs; distinct
observe sockets at mode 0600; status/start/stop/restart/uninstall; uninstall
leaving no unit file and reporting a clear error on a second attempt; the tray
registering on D-Bus with its live tooltip tracking service state.

### Not verified

**Everything Windows-specific is uncompiled and untested** — there is no
Windows toolchain in this environment. That covers the reworked `src/service.rs`
(per-instance SCM names, reading the config path from argv, `init_logging`,
`status`, `wait_for_stopped`), the named-pipe listener and its SDDL security
descriptor, and the `ShellExecuteExW` elevation path. These need a build and a
manual run on Windows before they can be trusted.
