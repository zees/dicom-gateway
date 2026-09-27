# DICOM Gateway — Building & Installation

## Building

Prerequisites: Rust toolchain (stable) — see <https://rustup.rs>.

```bash
cargo build --release
```

Three binaries are produced in `target/release`:

| Binary | Purpose |
| --- | --- |
| `dicom-gateway` | the gateway itself, plus service management and the `attach` observer |
| `dicom-gateway-config` | GUI configuration editor for a single `.toml` |
| `dicom-gateway-tray` | tray application managing every instance in a folder |

On Windows the same names carry a `.exe` suffix.

---

## Deployment layout

A deployment folder holds the binaries and one `.toml` per instance. Everything
an instance owns lives beside its config:

```
DICOMGateway/
├── dicom-gateway
├── dicom-gateway-config
├── dicom-gateway-tray
├── gateway.toml                 ← instance "gateway"
├── archive.toml                 ← instance "archive"
├── logs/
│   ├── 20260731_144504_gateway.log
│   └── 20260731_144501_archive.log
└── dicom-archive/
```

Relative paths in a config — `[log] dir`, `[archive] dir` — resolve against the
**directory holding the config file**, never the process working directory. That
is what lets a service run in place: systemd starts it with a working directory
of `/`, and the Windows SCM with `C:\Windows\System32`, and neither has any
relation to the folder you installed from.

The config file's stem is the **instance name**. It appears in the log file
name, the service name and the observe socket, which is what lets several
instances share one folder.

---

## Running interactively

```bash
dicom-gateway --config gateway.toml run
```

A terminal UI appears when stdout is a TTY; `--no-tui` suppresses it. `Ctrl-C`
stops the gateway.

---

## Installing as a service

All service management goes through one subcommand group, on every platform:

```bash
dicom-gateway --config <file> service install   [--scope user|system] [--user NAME] [--manual]
dicom-gateway --config <file> service uninstall [--scope user|system]
dicom-gateway --config <file> service start     [--scope user|system]
dicom-gateway --config <file> service stop      [--scope user|system]
dicom-gateway --config <file> service restart   [--scope user|system]
dicom-gateway --config <file> service status    [--scope user|system] [--json]
```

`install` also enables autostart and starts the service; `--manual` installs
without autostart. `status` never needs elevation, so it is safe to poll.

### Scope

| | user scope | system scope |
| --- | --- | --- |
| Linux | `~/.config/systemd/user/dicom-gateway-<stem>.service`; no root, no prompts | `/etc/systemd/system/…`; needs root |
| Windows | not available — Windows has no user services | SCM service `DicomGateway$<stem>`; needs Administrator |

**User scope is the default and the recommended one on Linux.** It needs no
elevation at all, and the gateway's default ports (11112, 5136) are above 1024
so no privileged bind is involved. One caveat:

```bash
sudo loginctl enable-linger $USER    # keep user services running after logout
```

Without lingering a user service stops when the session ends. `service install`
warns when lingering is off.

System-scope services on Linux run as the **invoking user** by default, not a
dedicated `dicom-gateway` account — running in place means the service must be
able to write `logs/` and the archive inside your deployment folder. Pass
`--user NAME` to override.

### Linux

```bash
# user scope — no root
dicom-gateway --config gateway.toml service install
dicom-gateway --config archive.toml service install

systemctl --user status dicom-gateway-gateway
journalctl --user -u dicom-gateway-gateway -f

# system scope — starts at boot without login
sudo dicom-gateway --config gateway.toml service install --scope system
```

`install-service.sh` wraps the above and verifies the service came up.

### Windows

From an elevated prompt:

```cmd
dicom-gateway.exe --config C:\DicomGateway\gateway.toml service install --scope system
dicom-gateway.exe --config C:\DicomGateway\gateway.toml service status  --scope system
dicom-gateway.exe --config C:\DicomGateway\gateway.toml service uninstall --scope system
```

`install-service.ps1` wraps the above. Services also appear in `services.msc`
as `DICOM Gateway (<stem>)`.

The bare `install` / `uninstall` / `start` / `stop` subcommands still work as
deprecated aliases for the system-scope verbs.

### macOS

Not implemented. The platform seam is in place (`src/service_ctl/`) for a
launchd backend using user-scope LaunchAgents.

---

## Logs

With `[log] file = true` the gateway opens a **new** file on every start, and
again whenever the current one reaches `max_file_size`:

```
<config dir>/logs/<YYYYMMDD>_<HHMMSS>_<stem>.log
```

Old files are pruned at startup and after every rotation: first those older
than `retain_days`, then any beyond `max_files`. The file being written is never
deleted. The defaults (`10MB`, 30 days, 100 files) cap an instance at roughly
1 GB; `0` disables the respective limit. See
[Rotation and retention](doc/manual/06_operations.md#rotation-and-retention).

The tray application's per-instance "prune >30d" action applies the same age
rule on demand, e.g. to a stopped instance or one with `retain_days = 0`.

Services log to their own file exactly as an interactive run does — including
Windows services, which previously produced no log file at all.

---

## Observing a running instance

Every instance exposes a local, read-only endpoint carrying its live state:
active associations, per-frontend concurrency counters, recent transfers and
the in-memory log ring.

```bash
dicom-gateway --config gateway.toml attach          # the full TUI, over IPC
dicom-gateway --config gateway.toml attach --json   # one snapshot, for scripting
```

In the attached TUI, **`q` detaches** — it does not stop the service. The title
bar turns blue and says so.

The endpoint is a unix socket at `<config dir>/.dicom-gateway-<stem>.sock`
(mode 0600; deeply nested folders fall back to `$XDG_RUNTIME_DIR` because unix
socket paths are capped at ~108 bytes), or the named pipe
`\\.\pipe\dicom-gateway-<stem>` on Windows.

It carries transfer metadata (study/series/SOP UIDs, peer AE titles), so it is
restricted to the owning user and is **read-only** unless
`[observe] allow_control = true`. Disable it entirely with
`[observe] enabled = false`.

An instance run as a service runs as a different account than the operator
watching it — `root` or the `--user` account under systemd, and always
LocalSystem under the Windows SCM, since the SCM has no user-scope services.
`[observe] group` admits one further principal so that `attach` and the tray,
neither of which elevates, can still reach the endpoint:

```toml
[observe]
group = "dicom-operators"          # unix: a group; the socket becomes 0640
group = 'BRAINLAB\christof.schadt' # windows: an account, a group, or a SID
```

On Windows this **defaults to the owner of the configuration file** — normally
the operator who deployed the instance — so a service installed the usual way is
observable without configuring anything. Anyone owning that file already
dictates what the service does, so the default grants no authority they do not
already hold. The ACE covers reading and writing the endpoint's byte stream and
nothing else: not rewriting the pipe's permissions, and not creating a second
instance of the pipe name to answer clients in the service's place.

Set `group` explicitly when the operator is not the config's owner — a shared
deployment folder, or a config checked out by a build account. A name that does
not resolve is logged as a warning and leaves the endpoint owner-only, so watch
for `Cannot admit this account to the observe endpoint` in the instance log.

---

## The tray application

```bash
dicom-gateway-tray              # scan the working directory, start in the tray
dicom-gateway-tray /path/to/deployment --show
```

One row per `.toml`, with install/uninstall, start/stop/restart, an autostart
toggle, a log viewer, and "Observe" to attach the TUI in a terminal. Running
instances also show live counters read from the observe endpoint.

The tray performs no privileged work itself: every verb runs
`dicom-gateway service <verb>`, elevated per action (polkit / UAC) only when the
scope is system. Status polling never elevates, so it never prompts.

Notes:

* **Linux** uses StatusNotifierItem over D-Bus, which KDE Plasma implements
  natively. On GNOME it needs the AppIndicator extension; without a tray the
  application falls back to an ordinary window rather than starting invisibly.
* Closing the window hides it; click the tray icon to bring it back, and use
  the tray's *Quit* to exit. On Windows that is a left click — the menu is on
  the right click; on macOS either button opens the menu, with *Show window* in
  it. On Linux the window is genuinely a separate process from the tray,
  because Wayland offers no way to hide a window and show it again — closing
  therefore ends that process while the tray lives on.
* `DICOM_GATEWAY_TERMINAL` overrides the terminal used by "Observe"; `{cmd}` is
  replaced by the attach command line.
