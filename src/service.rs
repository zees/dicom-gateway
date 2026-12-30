/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! Windows Service integration.
//!
//! Compiled only on Windows (`#[cfg(windows)]`).
//!
//! Services are per-instance: the config file's stem becomes part of the SCM
//! service name, so one machine can run a `gateway` and an `archive` instance
//! side by side.  The config path travels to the service in the registered
//! image path and is read back out of the process command line at startup.

use anyhow::{anyhow, Result};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tracing::{error, info, warn};
use windows_service::{
    define_windows_service,
    service::{
        Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl,
        ServiceControlAccept, ServiceErrorControl, ServiceExitCode, ServiceFailureActions,
        ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState,
        ServiceStatus as ScmStatus, ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult},
    service_dispatcher,
    service_manager::{ServiceManager, ServiceManagerAccess},
};

use crate::service_ctl::stop;

const SERVICE_DESCRIPTION: &str =
    "DICOM gateway — configurable DIMSE/DICOMWeb frontend and backend";

/// Service-specific exit code for "the configuration changed, start me again".
/// Distinct from `1` (a real failure) so the Event Log and the service log can
/// tell the two apart; the SCM restarts on either through [`configure_recovery`].
const RESTART_EXIT_CODE: u32 = 3;

/// Shared with the tray, which queries the SCM by the same name.
pub use dicom_gateway::scm::service_name;

fn display_name(instance: &str) -> String {
    format!("DICOM Gateway ({instance})")
}

// ── Service entry (called by SCM) ─────────────────────────────────────────────

define_windows_service!(ffi_service_main, service_main);

fn service_main(arguments: Vec<OsString>) {
    if let Err(e) = run_service(arguments) {
        error!(error = %e, "Windows service error");
    }
}

/// Config path this process was registered with.
///
/// The SCM launches the image path recorded at install time, so the
/// `--config <path>` pair `install` baked in arrives as ordinary process
/// arguments.  Falling back to `config.toml` **next to the executable** rather
/// than next to the working directory matters: a service inherits
/// `C:\Windows\System32`.
fn config_path_from_args() -> PathBuf {
    let args: Vec<OsString> = std::env::args_os().collect();
    for pair in args.windows(2) {
        let flag = pair[0].to_string_lossy();
        if flag == "--config" || flag == "-c" {
            return PathBuf::from(&pair[1]);
        }
    }

    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("config.toml")))
        .unwrap_or_else(|| PathBuf::from("config.toml"))
}

fn run_service(_arguments: Vec<OsString>) -> Result<()> {
    let config_path = config_path_from_args();
    let instance = crate::service_ctl::sanitize_instance(&crate::config::instance_name(&config_path));

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let stop_tx = Arc::new(stop_tx);
    let stop_tx2 = Arc::clone(&stop_tx);
    // Set only by the config and certificate watchers. An SCM Stop/Shutdown goes through the
    // control handler instead, so a normal stop still exits 0 and stays down.
    let restart_requested = Arc::new(AtomicBool::new(false));
    // Set by an SCM Stop/Shutdown; wins over a restart already draining.
    let stop_requested = Arc::new(AtomicBool::new(false));
    let stop_requested2 = Arc::clone(&stop_requested);

    let status_handle = service_control_handler::register(
        service_name(&instance),
        move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                info!("Service stop requested by SCM");
                stop_requested2.store(true, Ordering::SeqCst);
                stop_tx2.send(true).ok();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        },
    )
    .map_err(|e| anyhow!("Failed to register service control handler: {}", e))?;

    let running = |state: ServiceState, accept: ServiceControlAccept| ScmStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accept,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    };

    status_handle
        .set_service_status(running(
            ServiceState::StartPending,
            ServiceControlAccept::empty(),
        ))
        .map_err(|e| anyhow!("Failed to set service status StartPending: {}", e))?;

    // Parsed, not yet checked: `validate` runs once logging is up, below, so a
    // refusal lands in the instance's log file. The SCM shows a service that
    // would not start; only the log says why.
    let config = crate::config::parse_file(&config_path)?;

    let gateway_cfg = crate::build_gateway_config(&config, &config_path);
    let gateway = crate::tui::GatewayState::new(gateway_cfg);
    let unknown_perf_kinds = gateway.perf.configure(&config.performance.exclude);

    let log_export = crate::telemetry::log_export(&config, &config_path);
    // Without this a service produced no log file at all — the config's
    // `[log] file` setting was simply never acted on.
    crate::init_logging(
        &config.log,
        &config_path,
        false,
        std::sync::Arc::clone(&gateway),
        &log_export,
    )?;
    for id in unknown_perf_kinds {
        tracing::warn!(entry = %id, "Unknown operation kind in [performance] exclude; ignored");
    }

    if let Err(e) = crate::config::validate(&config) {
        tracing::error!(
            config = %config_path.display(),
            error = %format!("{e:#}"),
            "Refusing to start: the configuration is not one the gateway can run"
        );
        if let Ok(Some(logs)) = log_export {
            logs.stop(crate::telemetry::STOP_LIMIT);
        }
        return Err(e);
    }

    info!(
        version = env!("CARGO_PKG_VERSION"),
        instance = %instance,
        config = %config_path.display(),
        "Starting DICOM Gateway as a Windows service"
    );

    status_handle
        .set_service_status(running(ServiceState::Running, ServiceControlAccept::STOP))
        .map_err(|e| anyhow!("Failed to set service status Running: {}", e))?;

    // Best effort: also brings services installed before recovery existed up to
    // date without a reinstall. Without it the service still runs; it just does
    // not come back after a config change.
    if let Err(e) = configure_own_recovery(&instance) {
        warn!(
            error = %format!("{e:#}"),
            "Cannot set the service's recovery actions; a config change will stop it without a restart"
        );
    }

    let gateway_for_shutdown = std::sync::Arc::clone(&gateway);

    let observe_endpoint = config
        .observe
        .enabled
        .then(|| crate::observe::default_socket(&config, &config_path));
    let observe_opts = crate::observe::ObserveOptions {
        instance: instance.clone(),
        allow_control: config.observe.allow_control,
        observer: crate::observe::observer(&config, &config_path),
    };
    // Before the listeners and the admin UI read their certificates.
    let cert_baseline = crate::cert_watch::Baseline::take(&config, &config_path);
    // Before the runtime: its HTTP client is a blocking one.
    let telemetry = crate::telemetry::start(&config, &config_path, &gateway, log_export);
    let admin_opts = crate::admin::prepare(&config, &config_path);
    let archive_browser_opts = crate::archive_browser::prepare(&config);

    let watched_config = config_path.clone();
    let restart_for_watcher = Arc::clone(&restart_requested);
    let stop_for_reporter = Arc::clone(&stop_requested);

    let rt = tokio::runtime::Runtime::new()?;
    let result = rt.block_on(async move {
        report_stop_pending(status_handle, stop_rx.clone(), stop_for_reporter);
        crate::spawn_config_watcher(watched_config, Arc::clone(&stop_tx), Arc::clone(&restart_for_watcher));
        crate::cert_watch::spawn(cert_baseline, stop_tx, restart_for_watcher);
        if let Some(endpoint) = observe_endpoint {
            crate::observe::spawn(
                endpoint,
                observe_opts,
                std::sync::Arc::clone(&gateway),
                gateway.shutdown.pages_stop(),
            );
        }
        if let Some(opts) = admin_opts {
            crate::admin::spawn(opts, std::sync::Arc::clone(&gateway), gateway.shutdown.pages_stop());
        }
        if let Some(opts) = archive_browser_opts {
            crate::archive_browser::spawn(
                opts,
                &config_path,
                std::sync::Arc::clone(&gateway),
                gateway.shutdown.pages_stop(),
            );
        }
        crate::run_frontend(config, crate::config::base_dir(&config_path), stop_rx, gateway).await
    });

    // Flush the archive WAL before the process exits, matching the foreground path.
    if let Some(store) = gateway_for_shutdown.archive_store.get() {
        store.checkpoint();
    }
    // Before reporting Stopped: a handler left running past the shutdown wait
    // limit would otherwise hold the runtime's Drop, and the stop, forever.
    // Telemetry exports from its own thread, so it still stops last, below.
    crate::shut_down_runtime(rt);

    match result {
        Ok(()) if crate::restart_wanted(&restart_requested, &stop_requested) => {
            info!("Configuration or certificate files changed — stopping so the SCM restarts the service");
        }
        Ok(()) => {}
        Err(ref e) => error!(error = %e, "Service exited with error"),
    }
    // Last, so that the lines above are exported too.
    if let Some(telemetry) = telemetry {
        telemetry.stop(crate::telemetry::STOP_LIMIT);
    }

    // Decided last: the SCM still delivers a stop to a restarting service, and
    // one that arrives during the steps above must count.
    let exit_code = match result {
        // A clean stop the SCM should undo: the failure actions (with the
        // non-crash flag) start the service again with the new config.
        Ok(()) if crate::restart_wanted(&restart_requested, &stop_requested) => {
            ServiceExitCode::ServiceSpecific(RESTART_EXIT_CODE)
        }
        Ok(()) => ServiceExitCode::Win32(0),
        Err(_) => ServiceExitCode::ServiceSpecific(1),
    };
    status_handle
        .set_service_status(ScmStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code,
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
        .map_err(|e| anyhow!("Failed to set service status Stopped: {}", e))?;

    result
}

/// How often a stopping service tells the SCM it is still stopping.
const STOP_PENDING_EVERY: Duration = Duration::from_secs(10);
/// The wait hint sent with each report: longer than the interval, so the SCM
/// never judges the stop hung between two reports.
const STOP_PENDING_HINT: Duration = Duration::from_secs(30);

/// Once a stop is requested, report STOP_PENDING to the SCM, with a new
/// checkpoint every [`STOP_PENDING_EVERY`], until the runtime ends. A stop can
/// wait for open associations and pipeline work for up to
/// `shutdown_wait_limit_secs`; without this the service shows RUNNING all
/// that time. `run_service` reports Stopped after `shut_down_runtime`, so a
/// late report from here cannot follow it.
///
/// A restart reports nothing: see [`stop::report_while_stopping`].
fn report_stop_pending(
    status_handle: service_control_handler::ServiceStatusHandle,
    stop_rx: tokio::sync::watch::Receiver<bool>,
    stop_requested: Arc<AtomicBool>,
) {
    tokio::spawn(stop::report_while_stopping(stop_rx, stop_requested, STOP_PENDING_EVERY, move |checkpoint| {
        let pending = ScmStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::StopPending,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(0),
            checkpoint,
            wait_hint: STOP_PENDING_HINT,
            process_id: None,
        };
        if let Err(e) = status_handle.set_service_status(pending) {
            warn!(error = %e, "Cannot report STOP_PENDING to the SCM");
        }
    }));
}

// ── Service dispatcher (try-as-service) ───────────────────────────────────────

/// Try to dispatch as a Windows Service.  Returns `true` if the process was
/// started by the SCM, `false` if it was started from the command line.
///
/// The name is irrelevant for `SERVICE_TYPE_OWN_PROCESS` — the SCM matches on
/// the image path — but it is derived anyway so the logs agree with the SCM.
pub fn try_dispatch() -> bool {
    let instance =
        crate::service_ctl::sanitize_instance(&crate::config::instance_name(&config_path_from_args()));
    service_dispatcher::start(service_name(&instance), ffi_service_main).is_ok()
}

// ── SCM management commands ───────────────────────────────────────────────────

fn manager(access: ServiceManagerAccess) -> Result<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, access).map_err(|e| {
        anyhow!("Cannot open the Service Control Manager (Administrator required): {}", e)
    })
}

/// What [`install`] had to do, so the caller can tell a fresh registration from
/// one that replaced an existing service and therefore needs restarting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installed {
    Created,
    Reconfigured,
}

pub fn install(instance: &str, config_path: &Path, manual: bool) -> Result<Installed> {
    let manager =
        manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let name = service_name(instance);

    let info = ServiceInfo {
        name: OsString::from(&name),
        display_name: OsString::from(display_name(instance)),
        service_type: ServiceType::OWN_PROCESS,
        start_type: if manual {
            ServiceStartType::OnDemand
        } else {
            ServiceStartType::AutoStart
        },
        error_control: ServiceErrorControl::Normal,
        executable_path: std::env::current_exe()?,
        // Baked into the registered image path, and read back by
        // `config_path_from_args` when the SCM starts the process.
        launch_arguments: vec![
            OsString::from("--config"),
            OsString::from(config_path.as_os_str()),
        ],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };

    // Installing over an existing service is how an operator moves an instance
    // to a new binary or flips its start type, and on unix it is simply a unit
    // file being overwritten.  Failing here instead would leave the operator to
    // uninstall by hand — and uninstalling a *running* service is exactly what
    // strands a name "marked for deletion" until the next reboot.
    // START as well: the SCM requires it on the handle that sets a restart action.
    let access = ServiceAccess::CHANGE_CONFIG | ServiceAccess::START;
    let (service, outcome) = match manager.create_service(&info, access) {
        Ok(service) => (service, Installed::Created),
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_SERVICE_EXISTS) =>
        {
            let service = manager
                .open_service(&name, access)
                .map_err(|e| {
                    anyhow!("Service '{}' exists but cannot be opened to update it: {}", name, e)
                })?;
            service.change_config(&info).map_err(|e| {
                anyhow!("Failed to update the existing service '{}': {}", name, e)
            })?;
            (service, Installed::Reconfigured)
        }
        Err(e) => return Err(anyhow!("Failed to create service '{}': {}", name, e)),
    };

    service
        .set_description(SERVICE_DESCRIPTION)
        .map_err(|e| anyhow!("Failed to set service description: {}", e))?;

    configure_recovery(&service)
        .map_err(|e| anyhow!("Failed to set recovery actions for '{}': {:#}", name, e))?;

    Ok(outcome)
}

/// Let the SCM bring the service back after it stops with an error — the
/// counterpart of the systemd unit's `Restart=on-failure`. Also how a
/// configuration change restarts the service: `run_service` stops with
/// `RESTART_EXIT_CODE` and the SCM starts it again.
///
/// The handle needs `CHANGE_CONFIG | START`.
fn configure_recovery(service: &Service) -> Result<()> {
    let restart = |secs| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(secs),
    };
    service
        .update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86_400)),
            reboot_msg: None,
            command: None,
            // The last action repeats for every further failure.
            actions: Some(vec![restart(5), restart(10), restart(30)]),
        })
        .map_err(|e| anyhow!("Failed to set failure actions: {}", e))?;
    // Without this the SCM acts only on crashes and ignores a clean stop that
    // reports an exit code — which is exactly how a config change stops.
    service
        .set_failure_actions_on_non_crash_failures(true)
        .map_err(|e| anyhow!("Failed to enable failure actions for non-crash stops: {}", e))?;
    Ok(())
}

/// [`configure_recovery`] applied by the running service to itself.
fn configure_own_recovery(instance: &str) -> Result<()> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let name = service_name(instance);
    let service = manager
        .open_service(&name, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START)
        .map_err(|e| anyhow!("Cannot open service '{}': {}", name, e))?;
    configure_recovery(&service)
}

pub fn uninstall(instance: &str) -> Result<()> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let name = service_name(instance);

    let service = manager
        .open_service(
            &name,
            ServiceAccess::STOP | ServiceAccess::QUERY_STATUS | ServiceAccess::DELETE,
        )
        .map_err(|e| anyhow!("Cannot open service '{}': {}", name, e))?;

    // Deleting a running service leaves it "marked for deletion" until the next
    // reboot, and a reinstall under the same name then fails.
    stop::stop_and_wait(&name, &mut ScmTarget { service: &service, name: &name }).map_err(|e| {
        anyhow!("{e:#}. The service was NOT removed. Once it has stopped, run the uninstall again.")
    })?;

    service
        .delete()
        .map_err(|e| anyhow!("Failed to delete service '{}': {}", name, e))?;
    Ok(())
}

pub fn start(instance: &str) -> Result<()> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let name = service_name(instance);
    let service = manager
        .open_service(&name, ServiceAccess::START)
        .map_err(|e| anyhow!("Cannot open service '{}': {}", name, e))?;
    service
        .start::<OsString>(&[])
        .map_err(|e| anyhow!("Failed to start service '{}': {}", name, e))?;
    Ok(())
}

pub fn stop(instance: &str) -> Result<()> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let name = service_name(instance);
    let service = manager
        .open_service(&name, ServiceAccess::STOP)
        .map_err(|e| anyhow!("Cannot open service '{}': {}", name, e))?;
    service
        .stop()
        .map_err(|e| anyhow!("Failed to stop service '{}': {}", name, e))?;
    Ok(())
}

/// Stop the service and wait until it has stopped, however long it needs.
pub fn stop_and_wait(instance: &str) -> Result<()> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let name = service_name(instance);
    let service = manager
        .open_service(&name, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS)
        .map_err(|e| anyhow!("Cannot open service '{}': {}", name, e))?;
    stop::stop_and_wait(&name, &mut ScmTarget { service: &service, name: &name })
}

struct ScmTarget<'a> {
    service: &'a Service,
    name: &'a str,
}

impl stop::Target for ScmTarget<'_> {
    fn query(&mut self) -> Result<stop::Observed> {
        let status = self
            .service
            .query_status()
            .map_err(|e| anyhow!("Cannot query service '{}': {}", self.name, e))?;
        Ok(stop::Observed {
            state: match status.current_state {
                ServiceState::Stopped => stop::State::Stopped,
                ServiceState::StartPending => stop::State::StartPending,
                ServiceState::StopPending => stop::State::StopPending,
                _ => stop::State::Running,
            },
            checkpoint: status.checkpoint,
            wait_hint: status.wait_hint,
        })
    }

    fn send_stop(&mut self) -> Result<bool> {
        match self.service.stop() {
            Ok(_) => Ok(true),
            Err(windows_service::Error::Winapi(e)) => match e.raw_os_error() {
                // Its state changed since the query; the next query shows how.
                Some(ERROR_SERVICE_CANNOT_ACCEPT_CTRL | ERROR_SERVICE_NOT_ACTIVE) => Ok(false),
                // Delivered, but the service was slow to answer.
                Some(ERROR_SERVICE_REQUEST_TIMEOUT) => Ok(true),
                _ => Err(anyhow!("Failed to stop service '{}': {}", self.name, e)),
            },
            Err(e) => Err(anyhow!("Failed to stop service '{}': {}", self.name, e)),
        }
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn pause(&mut self) {
        std::thread::sleep(Duration::from_millis(250));
    }

    fn say(&mut self, line: &str) {
        println!("{line}");
    }
}

/// Lives in the library, which the tray polls in-process.
pub use dicom_gateway::scm::status;
const ERROR_SERVICE_REQUEST_TIMEOUT: i32 = 1053;
const ERROR_SERVICE_CANNOT_ACCEPT_CTRL: i32 = 1061;
const ERROR_SERVICE_NOT_ACTIVE: i32 = 1062;
const ERROR_SERVICE_EXISTS: i32 = 1073;
