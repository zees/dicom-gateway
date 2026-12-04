# Plan 47 — Tray: "New instance" wizard

> *Status: **built 2026-11-12**, uncommitted. See "Implementation notes" at
> the end for deviations and what was and was not verified. Builds optional extra 6 ("New
> config" button) of [plan 11](plan-11-service-tray-gui.md#optional-extras-not-required-for-the-first-cut)
> and closes the gap noted in [plan 29](plan-29-remove-config-gui.md#what-the-desktop-editor-does-that-the-web-ui-does-not):
> first-time setup falls back to a text editor.*

## Context

Detailed configuration happens in each instance's web UI (plan 19, plan 29).
But the web UI is served by the instance itself, so an instance has to exist,
start and have `[admin] enabled = true` before there is anything to configure
it with. Today that first file is written by hand from *Getting started*.

The tray already has most of what a wizard needs:

- It sees every configuration in the folder (`discovery::scan`) and already
  reports port clashes between them (`discovery::port_conflicts`).
- It installs and starts services (`service::run(Verb::Install, …)`, elevated
  per action) and polls them (`Poller`).
- It knows each instance's admin URL (`AdminLink`) and opens it
  (`open_web_ui`).
- It writes configs safely through `ConfigDraft::check`, which runs the same
  `toml::from_str` + `resolve_paths` + `validate` path as startup.

What is missing is a dialog that collects the few values without a usable
default, checks them against the rest of the folder and the machine, writes a
new file, and then chains install → wait for running → open the browser.

## Goal

Choose **New instance…**, answer one short form, press **Create & start**. A
few seconds later the instance's admin UI is open in the browser. Every other
setting is left at its default and is changed from there.

The wizard never writes a file that `config::validate` would reject, and never
proposes a port, service name or archive folder that another instance in the
folder (or, for service names, on the machine) already uses.

## Decisions

1. **Three roles, chosen first.** They decide which fields appear:

   | Role | `frontend.mode` | `backend.mode` | Required input beyond the common fields |
   |---|---|---|---|
   | **Archive** (default) | `both` | `archive` | archive folder |
   | **DIMSE → DICOMweb gateway** | `dimse` | `dicom_web` | backend base URL |
   | **DICOMweb → DIMSE gateway** | `dicom_web` | `dimse` | PACS AE title, host, port |

   Anything else (pipelines, FHIR, ATNA, TLS, clients, move destinations) is
   web-UI work. Three roles cover the use cases in `doc/manual/use_cases/`;
   further roles can be added later without changing the dialog's structure.

2. **The common fields** are instance name (the file stem), display `name`,
   AE title, the frontend port(s) and the admin UI port. Nothing else.

3. **The admin UI is always on, on loopback.** The wizard writes
   `[admin] enabled = true`, `bind_addr = "127.0.0.1:<port>"`. Loopback needs
   neither TLS nor an account (`AdminConfig::listen_refusal`), so the UI comes
   up without any certificate step. Exposing it on the network is a web-UI or
   tray (*Certificate… → Admin UI*) step afterwards. The wizard does not offer
   a non-loopback admin address, because it would then also have to collect a
   certificate and an account.

4. **Optional admin account.** A username/password pair, empty by default. If
   it is filled in, the password is hashed with `admin::auth::hash_password` and
   written as one `[[admin.users]]` entry. That matters on a shared machine:
   without an account, any local user can reach a loopback admin UI with
   `allow_config_write = true`. The page says so next to the field. The
   section starts collapsed and nothing is prefilled, on every platform and
   scope (decided 2026-11-12; revisit once the wizard is in use).

5. **Defaults are proposed, not just validated.** Every port field is
   prefilled with the first free value at or above the built-in default
   (11112, 8080, 8443), skipping ports claimed by another config in the folder
   and ports already bound on this machine. The AE title defaults to the
   upper-cased instance name, truncated to 16 characters. The archive folder
   defaults to `./<name>-archive`, relative to the config, as all relative
   paths are (plan 11, change 1). With these defaults the usual case is: type a
   name, press Create.

6. **Errors block, warnings inform.** Errors disable *Create*. Warnings are
   shown but do not block (see the table in step 2).

7. **The file is written new, never over an existing one.** It is opened with
   `create_new`, so a file that appeared since the check is not overwritten.
   It is not written through `ConfigDraft::write`, which edits an existing
   file. The text comes from a template with comments, so the file the
   operator later opens with **Edit** explains itself.

8. **Create, then install, then open.** One button runs the whole chain. Every
   step's failure stops the chain and leaves a usable state behind:
   - The write fails: nothing exists, and the dialog stays open with the error.
   - Install is cancelled (UAC/polkit) or fails: the file stays. It is a valid
     configuration and now shows as a normal *not installed* row with the
     error message, as any failed install does today.
   - It is installed but not running within 30 s, or the admin UI does not
     answer `/health`: the row shows the failure plus a **Log** link (the start
     error is in there). Nothing is rolled back.

   A separate **Create only** button writes the file and stops, for operators
   who start instances by hand.

9. **A native folder picker for the archive folder.** `rfd` returns to the
   tray's dependencies (plan 29 removed it with the desktop editor), used only
   by the wizard's *Browse…* button. The text field stays, so a path can still
   be typed or pasted. See step 4.

10. **The wizard lives in the library where it can.** Rendering, defaults and
   checks are pure functions in `src/config_edit/new_instance.rs`, tested
   without egui. The tray adds the dialog and the action chain. A later
   `dicom-gateway new` CLI for headless servers, or plan 41's seed, can reuse
   them (not part of this plan).

## Steps

### 1. Library: one source of truth for "what does this config bind"

`config::listeners` (private, [config.rs:2028](../config.rs#L2028)) knows every
socket an instance opens, including the archive browser and the C-MOVE
listener. `discovery::ports` ([discovery.rs:165](../bin/service_gui/discovery.rs#L165))
is a partial copy of it that misses both of those.

- Make it public as `config::claimed_listeners(&Config) -> Vec<Listener>`,
  with `Listener { what, host, port }` and `collides_with` public.
- Rewrite `discovery::ports` / `port_conflicts` on top of it, so the existing
  conflict banner and the wizard agree. The collision rule (wildcard vs. named
  host) then also applies to the banner, which today compares bare port
  numbers.
- Add `config::archive_dir(&Config) -> Option<&Path>` (already resolved
  absolute by `resolve_paths`) for the folder check in step 2.

Tests: the existing `discovery` tests still pass; a new one shows that an
archive browser port clash between two configs is now reported.

### 2. Library: `src/config_edit/new_instance.rs`

```rust
pub enum Role { Archive, DimseToDicomWeb, DicomWebToDimse }

pub struct NewInstance {
    pub role: Role,
    pub stem: String,            // file stem → <folder>/<stem>.toml
    pub display_name: String,
    pub ae_title: String,
    pub dimse_port: Option<u16>, // Archive, DimseToDicomWeb
    pub dicomweb_port: Option<u16>, // Archive, DicomWebToDimse
    pub admin_port: u16,
    pub archive_dir: String,     // Archive; as typed, relative to the folder
    pub backend_url: String,     // DimseToDicomWeb
    pub pacs: Option<PacsForm>,  // DicomWebToDimse: ae_title, host, port
    pub admin_user: Option<(String, String)>, // name, plaintext password
}

/// What the rest of the world already occupies.
pub struct Neighbourhood {
    pub folder: PathBuf,
    pub others: Vec<(String, Config)>, // stem + loaded config, broken ones excluded
    pub bound: fn(&str, u16) -> bool,  // "is this socket taken on this machine"
    pub service_exists: Box<dyn Fn(&str) -> Option<String>>, // stem → where it points
}

pub fn proposal(role: Role, stem: &str, n: &Neighbourhood) -> NewInstance;
pub fn check(form: &NewInstance, n: &Neighbourhood) -> Findings; // per-field errors + warnings
pub fn render(form: &NewInstance) -> Result<String>;             // commented TOML
pub fn create(form: &NewInstance, n: &Neighbourhood) -> Result<PathBuf>;
```

`bound` and `service_exists` are injected so the tests need neither real
sockets nor a service manager.

**Checks** (field → finding):

| Field | Error | Warning |
|---|---|---|
| Instance name | empty; characters outside `[A-Za-z0-9._-]` (the service-name sanitiser of plan 11 would otherwise change it silently); `<stem>.toml` exists; a service with this name is installed and points at a config elsewhere (on Windows `DicomGateway$<stem>` is machine-wide, and on Linux the unit name is per scope) | — |
| AE title | empty, > 16 chars, characters outside the DICOM AE VR | another instance in the folder uses the same AE title |
| Any port | 0, or < 1024 on Linux (an unprivileged service cannot bind it); two of the form's own ports collide; collides with another config's listener (`claimed_listeners` + `collides_with`) | bound on this machine by something not in the folder (it may be a stopped instance elsewhere, or another program) |
| Archive folder | is, contains or lies inside another instance's archive folder (two indexes over one tree corrupt each other); exists, is not empty, is not a gateway archive (no `archive.db`) and holds no `*.dcm` file; cannot be created or written | lies on a different volume than the config (fine, but backups often miss it); less than 1 GiB free; already holds an archive; holds `*.dcm` files but no `archive.db` (pre-filled: the startup reconcile indexes them in place, and the archive manages them from then on; the probe stops at the first `.dcm` or after 10 000 entries, as it runs on every edit) |
| Backend URL | does not parse as http(s); points at this instance's own DICOMweb listener (`check_not_self`) | — |
| PACS | AE/host/port missing or malformed | — |
| Admin account | password given without a name, or the reverse; password shorter than 8 characters | no account (see decision 4) |

The last check is always the real one. `render` → `toml::from_str` →
`resolve_paths(&mut cfg, <target path>)` → `config::validate` is the same path
`ConfigDraft::check` takes. Its error, if any, is shown as a form-level error.
It should never trigger when the field checks pass; when it does, that is a
wizard bug, and a test (below) guards against it.

**Template.** A `const` TOML string with a header comment ("Created by the
tray's New-instance wizard on <date>. Edit further settings in the web UI:
<url>"), one commented section per role, values filled in through `toml_edit`
so quoting is never hand-rolled. Only the keys the role needs are written.
Everything else stays at its default, so the web UI's form shows defaults
rather than a wall of explicit values.

**`create`** re-runs `check` (the folder may have changed since the dialog
opened), then creates the archive folder, writes `<stem>.toml` with
`OpenOptions::create_new`, and returns its path. If the write fails after
the archive folder was created, the empty folder is removed again.

Tests:
- `proposal` for an empty folder gives 11112/8080/8443; with `gateway.toml`
  holding those, it gives 11113/8081/8444; a port reported as bound is skipped.
- Every role's `proposal` → `render` → `validate` passes (the guard mentioned
  above), also with a stem containing `.` and `-`, and an archive path with
  spaces.
- Each error row in the table, one test each, through fakes for `bound` and
  `service_exists`.
- `create` refuses an existing file and leaves it byte-identical.
- An admin account round-trips: the written hash verifies against the
  password, and the plaintext appears nowhere in the file.

### 3. Service status reports the installed config path

The name check of step 2 needs to know *where* an installed service with this
name points. `ServiceStatus` gets `config: Option<PathBuf>`:

- Windows: parse `--config <path>` from the service's `ImagePath`
  (`QueryServiceConfigW`, via `windows-service`'s `query_config`).
- Linux: parse `ExecStart=` from the unit file (`render_unit` writes it, so
  the format is known).

`service status --json` carries it. The tray's existing rows can use it too,
to flag "installed, but for a different file" (a stale unit after a folder
was moved). That is a small extra, not required.

### 4. Tray: the dialog — `src/bin/service_gui/wizard.rs` (new)

An `egui::Window` in the style of the certificate dialog (`cert.rs`): a
`WizardDialog` state struct, `wizard::open(...)` and `wizard::show(ctx, &mut
dialog) -> Option<Outcome>`, driven from `TrayApp::ui` like `show_cert_dialog`.

One page, not a multi-page wizard. With at most eight fields, *Back*/*Next*
adds clicks and hides the findings for fields on other pages:

```
New instance                                              [x]
  Role      (•) Archive  ( ) DIMSE → DICOMweb  ( ) DICOMweb → DIMSE
  Name      [ archive2      ]  → archive2.toml
  Display   [ Archive 2     ]
  AE title  [ ARCHIVE2      ]
  DIMSE     [ 11113 ]   DICOMweb [ 8081 ]   Web UI [ 8444 ]
  Archive   [ ./archive2-archive         ] [Browse…]  → C:\…\archive2-archive
  ▸ Web UI account (optional)
  ⚠ Port 8081 is in use by another program on this machine.
  Scope     [ system ▾ ]           (Linux only; Windows shows no choice)
                          [ Create only ]  [ Create & start ]
```

- Findings re-run on every change (they are cheap: no I/O except `bound`,
  which is a non-blocking bind attempt, and `service_exists`, cached per stem
  for the dialog's lifetime). Each error renders under its field, and
  warnings render above the buttons.
- Changing the name re-derives AE title, display name and archive folder,
  unless the operator has edited them already.
- Changing the role keeps the common fields and swaps the role fields.
- The resolved absolute archive path is shown under the field, because
  "relative to what?" is the obvious question.
- **Browse…** opens `rfd::FileDialog::pick_folder()`, starting in the
  deployment folder. The dialog blocks, so it runs on a worker thread, and the
  result comes back over a channel with `request_repaint()`. While it is open
  the wizard's buttons are disabled. A picked folder inside the deployment
  folder is written back as a relative path (`./…`), so the instance folder
  can still be moved as a whole. A folder outside it stays absolute.
- `Cargo.toml`: `rfd` with `default-features = false` plus the `xdg-portal`
  backend on Linux, so the tray still needs no GTK at build time or runtime
  (same reason `ksni` was chosen in plan 11). Windows uses the native
  `IFileOpenDialog` with no extra features. Without a portal (a bare window
  manager), `pick_folder` returns `None` and the tray shows "no folder picker
  available; type the path". The container image (plan 41) builds only the
  `dicom-gateway` binary and is not affected.
- Scope defaults to the tray's `default_scope`, from the same `SCOPES` list
  the rows use.
- Glyphs: only those in `render.rs`'s verified allow-list (plan 11,
  implementation note 9). The allow-list test is extended to `wizard.rs`.

### 5. Tray: the action chain — `app.rs`

`TrayApp::create_instance(form, then_start: bool)`:

1. `new_instance::create` on a worker thread. On error the dialog stays open
   with the message.
2. Close the dialog and `rescan()`. The new row appears as *not installed*.
3. If `then_start`: `act(&stem, Verb::Install)`, the existing path including
   elevation, cancellation and the row's error message. The tray's
   start-at-login follows, as it does for any install (`drain_actions`).
4. Mark the row `pending_open = Some(deadline = now + 30 s)`. In
   `drain_updates`, when the row's status becomes `Running`, the worker sends
   `GET <admin url>health` (plain HTTP on loopback, 1 s timeout, retried with
   the poll interval). On the first 200 the tray calls `open_web_ui(&stem)` and
   clears the flag. At the deadline it clears the flag and shows *"Started, but
   the web UI did not answer; see the log"* with the Log button.

`/health` is unauthenticated (`admin/server.rs:69`), so the probe needs no
session. It also tells the tray the listener really came up, not just that
the service manager reports it running: an admin refusal is logged and the
gateway keeps running, so *running* alone does not mean the UI is there.

Linux: the window is a child process (`host.rs`). The wizard and the chain
run entirely in that child. The child already polls and acts on its own, so
the host needs nothing new except the menu entry below.

### 6. Tray: entry points

- **Header button** *New instance…* next to *Refresh* (`render.rs:55`).
- **Empty folder.** The "No gateway configurations in …" line (`scan_error`)
  becomes a short explanation plus a prominent *Create the first instance…*
  button, the main case this plan is for.
- **Tray menu** `New instance…` below *Show window*: `TrayCommand::NewInstance`.
  On Windows/macOS it shows the window and opens the dialog. On Linux the host
  spawns the window child with `--new`, which opens the dialog at start.

### 7. Documentation

- `doc/manual/01_getting_started.md`: the wizard becomes the first path ("Run
  the tray in an empty folder → Create the first instance"). The hand-written
  minimal config stays as the headless path.
- `doc/manual/06_operations.md`: the tray section gains *New instance*,
  including what happens when install is cancelled or the UI does not answer.
- `doc/arc42` building-block view: `config_edit::new_instance` next to `draft`
  and `onboard`.
- `doc/stride`: the wizard writes a config with an optional password hash.
  The plaintext never touches disk. Note the shared-machine risk of a loopback
  admin UI without an account (decision 4).

## What stays the same

- Existing configs, rows, actions and the conflict banner. The banner only
  gets more accurate (step 1).
- The web UI is the place for everything beyond the first start. The wizard
  only creates, and never edits an existing instance.
- One returning dependency, `rfd` (decision 9). `toml_edit`, `opener`,
  `windows-service` and egui are already in the tray. The `/health` probe
  uses a blocking `TcpStream` plus one hand-written request line, so the tray
  does not need an HTTP client.

## Verification

1. `cargo test` (step 1 and 2 tests), `cargo clippy --all-targets`.
2. **Empty folder, Linux, user scope.** Start the tray in an empty directory.
   *Create the first instance* → name `archive` → *Create & start*. The browser
   opens on `http://127.0.0.1:8443/`. `archive.toml` and `archive-archive/`
   exist. A C-ECHO on 11112 and a QIDO on 8080 answer.
3. **Second instance.** *New instance…* proposes 11113/8081/8444 and an
   archive folder of its own. Typing the first instance's archive folder or
   port 11112 shows errors and disables Create. Start any program on 8081
   (`python -m http.server 8081`): a warning, not an error.
4. **Gateway roles.** DIMSE → DICOMweb against the first instance's 8080: the
   instance starts, and a C-FIND through it returns the archive's studies.
   Pointing the backend at the new instance's *own* DICOMweb port is refused.
5. **Cancelled elevation.** Linux system scope, cancel the polkit prompt: the
   file stays, and the row shows *not installed* with "cancelled".
6. **UI that does not come up.** Hand-edit a created file to
   `bind_addr = "10.0.0.5:8444"` and Install: the row reports that the web UI
   did not answer, and the log contains the TLS refusal.
7. **Windows.** Same as 2–3 with one UAC prompt per Create & start. A
   `DicomGateway$archive` service installed from another folder blocks the name
   `archive` with a message naming that folder. As with all tray Windows code,
   this has to be run on a real Windows machine.
8. **Folder picker.** *Browse…* on Windows and on KDE/Wayland (portal) picks
   a folder; a folder inside the deployment folder comes back as `./…`.
   Without a portal the message appears and typing still works. `ldd` on the
   Linux tray binary shows no GTK libraries.
9. **Account.** With a username and password set, the browser lands on the
   login page and the credentials work. `grep` finds no plaintext password in
   the file.

## Decided 2026-11-12

1. **Admin account:** optional and collapsed, never prefilled (decision 4).
2. **Folder picker:** yes, `rfd` comes back (decision 9, step 4).
3. **Machine-wide port check:** not now (see *Later*).

## Later (not in this plan)

- **Port check against other deployment folders.** Step 2 checks other
  configs in *this* folder plus sockets bound right now, so a stopped instance
  in another folder is only caught when it runs. Step 3's status could be
  widened into `service list --json` (every installed gateway service with
  its config), so those configs can be loaded and checked as well. Worth it
  once more than one deployment folder per machine is common.
- `dicom-gateway new --role archive --name … [--start]`: the same
  `new_instance` functions for headless servers.
- A *Duplicate…* row action: the wizard prefilled from an existing instance,
  with ports and archive folder re-proposed.

---

## Implementation notes

Built as planned, with these deviations:

1. **The port probe tries three addresses, not one.** The first version
   bound `0.0.0.0:<port>` and counted a failure as "in use". On Windows that
   bind succeeds next to another process's `127.0.0.1:<port>`. In the
   end-to-end run on the development machine, the wizard proposed 8443 while
   an installed service held it on loopback. The new instance's admin UI then
   failed to bind, and the `/health` probe got its `200` from the *other*
   service, so the tray would have opened the wrong web UI. `port_in_use` now
   takes the listener's host and tries that host, the wildcard and loopback.
   Any one in use counts. A test holds a port on loopback only.
2. **The archive folder default is `./<name>-data`**, not `./<name>-archive`,
   because the default name of the Archive role is `archive` and
   `archive-archive` reads badly.
3. **No free-space warning.** The standard library has no disk-space call,
   and a platform call for one warning was not worth it. The
   "another volume" warning is built: on Windows it compares drive prefixes,
   and on Unix it compares `st_dev` of the nearest existing ancestor.
4. **No separate "backend points at itself" field check.** None of the three
   roles puts a DICOMweb frontend in front of a DICOMweb backend, so the case
   cannot arise. `check_not_self` still runs as part of the final `validate`.
5. **"No account" is a note in the dialog, not a warning finding.** With an
   optional, collapsed section, a warning on every default form would only
   be noise. The note sits next to the fields.
6. **No `config::archive_dir` helper.** Reading `cfg.archive.dir` inline was
   simpler.
7. **The folder picker cannot tell "no portal" from "cancelled".** `rfd`
   returns `None` for both, so there is no "no folder picker available"
   message. The button's hover text says typing a path works too.
8. **Linux: the tray menu's *New instance…* while a window is open does
   nothing new.** The host has no channel to an open window child. The
   window offers the same button in its header. With no window open, the
   host spawns one with `--new`.
9. **The conflict banner changed slightly** because it now uses
   `config::claimed_listeners`. An admin UI whose `[admin]` section would be
   refused no longer claims its port, since it never binds one. Two named
   hosts on one port no longer clash.
10. **An HTTPS web UI cannot be asked for `/health`** without a TLS client,
    so for one the probe settles for an accepted connection. The wizard
    itself only ever writes plain HTTP on loopback.
11. **Ports below 1024 are refused on Unix only.** A Windows service runs as
    LocalSystem and can bind them.

### Verified on Windows

- `cargo clippy --all-targets` is clean. The 17 tests in
  `config_edit::new_instance` pass, as do the new tests in `discovery`,
  `instance` (command-line read-back, Windows and systemd quoting),
  `service_ctl::unix` (config read back from a rendered unit) and `wizard`
  (`/health` probe against a canned server).
- **End to end without the dialog.** A file written by `new_instance::create`
  into an empty scratch folder started under the real gateway. Its own
  `/health` returned `200 ok`, the UI page and a QIDO on the proposed
  DICOMweb port returned 200, `archive-data/archive.db` was created, and the
  log carried only the expected "no accounts" warning. This is the second
  run, after fix 1. The first run is what found the bug.
- **SCM read-back.** `service status --json` for the stem `archive` on the
  development machine reported the installed `DicomGateway$archive` with its
  `config` path, which contains spaces. The wizard turns that into the error
  "already installed for …".
- **The tray starts with `--new`** on an empty folder and stays up, writing
  nothing but its lock file.

### Not verified

- **Nobody has looked at the dialog.** Layout, the live findings, Browse…,
  the scope selector and the empty-folder panel have been compiled but not
  seen on screen.
- **Create & start from the dialog**, including the UAC prompt, the wait for
  `/health` and the browser opening, has not been run through end to end.
- **Linux**, entirely: the `--new` path through the host, the polkit flow,
  the xdg-portal folder picker and the `ldd` check (verification step 8).

### Unrelated test failures

Four existing tests fail on Windows on `pki\gw` vs `pki/gw` path separators,
with or without this change: three in `config_edit::onboard` and
`cert::tests::a_frontend_certificate_can_be_issued_from_the_gateway_ca`.
`dimse::scu::move_listener::tests::a_sub_operation_is_served_without_a_poll_interval`
and `admin::patients_routes::tests::a_merge_runs_and_can_be_undone` each
failed once and passed on rerun.
