# Plan 27 — Restart the Windows service after a config save

> *Status: planned 2026-09-26, nothing built. Every step touches
> `#[cfg(windows)]` code that cannot be compiled on the Linux development
> machine, so the whole plan is carried out and checked on Windows.*

## Problem

Saving the configuration in the admin web UI on an instance that runs as a
Windows service writes `config.toml`, but the instance never restarts. The
page's "Restarting" dialog waits two minutes and then reports *"The instance
has not come back in two minutes"*. The service keeps running with the old
configuration until someone restarts it by hand.

It looks like a rights problem, but it is not. The service runs as
LocalSystem (`account_name: None` in `service::install`), which may control its
own service. The rights prompt operators see comes from
`dicom-gateway service restart` or the tray, run as an ordinary user, and that
is a different path.

## Cause

The admin UI never restarts anything itself. `config_routes::save` only writes
the file. The restart comes from the **config file watcher**:

| Path | Where | Watcher | Restart |
|---|---|---|---|
| Foreground (`run`, Linux service under systemd) | `main.rs`, `Command::Run` | `spawn_config_watcher` | `restart_process()`: `exec()` in place on unix |
| Windows service (started by the SCM) | `service.rs`, `run_service` | **none** | **none** |

So on Windows:

1. `run_service` never calls `spawn_config_watcher`. Nothing notices the new
   file.
2. Calling `restart_process()` would not help either. On Windows it starts a
   copy of the exe and exits. The SCM then sees the service stop, and the copy
   runs outside the SCM, because `try_dispatch` fails when the SCM did not start
   the process. The service would show as stopped while an unmanaged process
   holds its ports.
3. `service::install` sets no recovery (failure) actions, so the SCM does not
   restart the service after any exit. This is the counterpart of
   `Restart=on-failure` / `RestartSec=5` in the systemd unit
   (`service_ctl/unix.rs`), and it is missing.

## Decisions

| Decision | Choice |
|---|---|
| Who restarts the process | **The SCM**, through the service's failure actions. The process stops cleanly, reports `Stopped` with a non-zero exit code, and the SCM starts it again. |
| Why not have the service run `service restart` itself | The helper would have to outlive the service that started it and would race the SCM's stop. It is kept as the fallback in step 6 if the SCM route fails. |
| Exit code for "restart requested" | `ServiceExitCode::ServiceSpecific(RESTART_EXIT_CODE)` with its own constant (e.g. `3`), so the Event Log and the service log can tell it apart from a failure (`1`). |
| Failure actions | Restart after 5 s, 10 s, then 30 s (the last one repeats); reset the failure count after 1 day; **"enable actions for stops with errors"** switched on (`set_failure_actions_on_non_crash_failures(true)`). Without that flag, the SCM only acts on crashes and ignores a clean stop with an exit code. |
| Where the failure actions are set | Both in `service::install` (new and reconfigured services) **and** by the service on itself at startup, as a best effort. That also fixes services that are already installed, without a reinstall. |
| Bad configuration edited by hand | A config that fails to start exits with `ServiceSpecific(1)` and gets restarted every 30 s. This matches systemd `Restart=on-failure` and is accepted. The service log says why. The web UI cannot save such a config anyway (`draft.check`). |
| `[admin] allow_restart` | Out of scope. It is declared but never read. While a hand edit of the file already restarts the instance, it has nothing to control. It should be removed or given a meaning in a separate change. |

`windows-service` 0.8 (already a dependency) provides what this needs on
`Service`: `update_failure_actions(ServiceFailureActions)` and
`set_failure_actions_on_non_crash_failures(bool)`, with `ServiceAction`,
`ServiceActionType::Restart` and `ServiceFailureResetPeriod::After`. Both need
`ServiceAccess::CHANGE_CONFIG`. A restart action also needs `START` on the
handle.

## Steps

### 1. Make the watcher usable from the service

In `main.rs`, make `spawn_config_watcher` `pub(crate)`. `service.rs` is a
module of the same binary crate and already calls `crate::run_frontend`, so
nothing moves. Leave the watcher itself unchanged: it polls the file's
modification time every 2 s and waits 500 ms after a change.

### 2. Start the watcher in `run_service`

In `service.rs`, `run_service`:

- Create `let restart_requested = Arc::new(AtomicBool::new(false));`.
- Inside `rt.block_on(async move { … })`, before `run_frontend`, call
  `crate::spawn_config_watcher(config_path.clone(), Arc::clone(&stop_tx), Arc::clone(&restart_requested))`.
  `config_path` is currently moved into the `archive_browser::spawn` borrow,
  so clone it before the `async move`. `stop_tx` is already an `Arc` (it is
  shared with the control handler as `stop_tx2`).
- An SCM `Stop` / `Shutdown` goes through the control handler and never sets
  `restart_requested`, so a normal stop still exits with 0 and is **not**
  restarted.

### 3. Report a requested restart to the SCM

At the end of `run_service`, where `exit_code` is chosen:

```rust
let exit_code = match result {
    Ok(()) if restart_requested.load(Ordering::SeqCst) => {
        info!("Configuration changed — stopping so the SCM restarts the service");
        ServiceExitCode::ServiceSpecific(RESTART_EXIT_CODE)
    }
    Ok(()) => ServiceExitCode::Win32(0),
    Err(ref e) => { /* unchanged */ }
};
```

Keep the archive checkpoint before this point, as it is now. The function still
returns `result` (`Ok`), so `service_main` logs no error for a restart.

### 4. Set the failure actions

In `service.rs`, add one helper that both callers use:

```rust
/// Let the SCM bring the service back after it stops with an error — the
/// counterpart of the systemd unit's `Restart=on-failure`. Also how a
/// configuration change restarts the service: `run_service` stops with
/// `RESTART_EXIT_CODE` and the SCM starts it again.
fn configure_recovery(service: &windows_service::service::Service) -> Result<()>
```

- `update_failure_actions` with `reset_period: After(86_400 s)`,
  `reboot_msg: None`, `command: None`, and actions
  `[Restart 5 s, Restart 10 s, Restart 30 s]`.
- `set_failure_actions_on_non_crash_failures(true)`.

Call sites:

- **`install`**: open the handle with
  `ServiceAccess::CHANGE_CONFIG | ServiceAccess::START` (today it is only
  `CHANGE_CONFIG`, on both the `create_service` and `open_service` branches).
  Call `configure_recovery` after create/`change_config`, and fail the install
  if it errors.
- **`run_service`**, right after `Running` is reported: open the manager with
  `CONNECT`, open this service with `CHANGE_CONFIG | START`, and call
  `configure_recovery`. On error, `warn!` and carry on. A service that cannot
  set its own recovery still runs, it just does not come back after a
  config change.

### 5. Documentation

- Manual, service chapter: on Windows, the service is restarted by the SCM
  after a config change and after a failure. List the recovery settings and
  how to inspect them (`sc qfailure`, `sc qfailureflag`).
- Update the save-page note in `config_page.rs` only if the wording claims
  something Windows-specific. It says "the instance restarts itself", which
  stays true.

### 6. Fallback, only if the check in *Verification* fails

If Windows refuses to apply failure actions after a clean stop with an exit
code (it should not, since this is what the non-crash flag is for), use this
instead: when a restart is requested, the service starts a detached
`dicom-gateway --config <path> service restart --scope system`
(`CREATE_NO_WINDOW | DETACHED_PROCESS`) and then reports `Stopped` with exit
code 0. `service_ctl::windows::restart` already waits for `Stopped` before it
starts the service again. It runs as LocalSystem, so no elevation is needed.

## Verification (on Windows)

Build and install from an **elevated** prompt:

```powershell
cargo build --release
.\target\release\dicom-gateway.exe --config C:\path\to\test.toml service install --scope system
sc.exe qfailure 'DicomGateway$test'       # RESTART -- Delay = 5000 / 10000 / 30000, RESET_PERIOD 86400
sc.exe qfailureflag 'DicomGateway$test'   # FAILURE_ACTIONS_ON_NONCRASH_FAILURES: TRUE
```

Use a test config with `[admin] enabled = true` and at least one admin user.

| # | Check | Expected |
|---|---|---|
| 1 | Change a harmless value in the web UI config editor (e.g. `name`) and save | The dialog goes "Waiting for the instance to stop…" → "starting again…" → sign-in page within ~10 s. The new value shows in the page header. |
| 2 | Service log for check 1 | "Config file changed — restarting", "Configuration changed — stopping so the SCM restarts the service", then a fresh "Starting DICOM Gateway as a Windows service". |
| 3 | `Get-Service 'DicomGateway$test'` after check 1 | `Running`. Event Viewer → System shows event 7024 (service-specific error 3) followed by 7036 "entered the running state". |
| 4 | Edit `test.toml` by hand in Notepad and save | Same restart as check 1. |
| 5 | `service stop --scope system` | Stays `Stopped`: **not** restarted after 5 s. |
| 6 | Tray "Restart" button | Still works as before. |
| 7 | Save the config five times in a row | Every save restarts the instance. The later ones take up to 30 s, because the failure count is not reset for a day. The dialog's two-minute limit covers this. |
| 8 | Existing install, no reinstall: stop the service, copy the new exe over, start it, then run `sc.exe qfailure` | The failure actions are now set (applied at startup by step 4). |
| 9 | Break `test.toml` by hand (e.g. an invalid port) | Log says "Refusing to start…", and the SCM retries every 30 s. Fixing the file brings it up at the next retry. |
| 10 | Foreground run on Windows (`dicom-gateway --config test.toml`) and on Linux | Behaviour unchanged. |

If check 1 fails because the service stays `Stopped` with exit code 3, the SCM
is not applying the failure actions. Recheck `sc qfailureflag`, then fall back
to step 6.
