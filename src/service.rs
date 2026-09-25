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
    time::{Duration, Instant},
};
use tracing::{error, info};
use windows_service::{
    define_windows_service,
    service::{
        ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
        ServiceInfo, ServiceStartType, ServiceState, ServiceStatus as ScmStatus, ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult},
    service_dispatcher,
    service_manager::{ServiceManager, ServiceManagerAccess},
};

use crate::service_ctl::{RunState, Scope, ServiceStatus};

const SERVICE_DESCRIPTION: &str =
    "DICOM gateway — configurable DIMSE/DICOMWeb frontend and backend";

/// SCM service name for an instance.
///
/// `$` separates the product from the instance the way SQL Server names its
/// named instances; it is legal in a service name and cannot appear in a
/// sanitised config stem, so the split back out is unambiguous.
pub fn service_name(instance: &str) -> String {
    let mut name = format!("DicomGateway${instance}");
    name.truncate(255);
    name
}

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
    let stop_tx = std::sync::Arc::new(stop_tx);
    let stop_tx2 = std::sync::Arc::clone(&stop_tx);

    let status_handle = service_control_handler::register(
        service_name(&instance),
        move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                info!("Service stop requested by SCM");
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

    // Without this a service produced no log file at all — the config's
    // `[log] file` setting was simply never acted on.
    crate::init_logging(
        &config.log,
        &config_path,
        false,
        std::sync::Arc::clone(&gateway),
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
    let admin_opts = crate::admin::prepare(&config, &config_path);
    let archive_browser_opts = crate::archive_browser::prepare(&config);

    let rt = tokio::runtime::Runtime::new()?;
    let result = rt.block_on(async move {
        if let Some(endpoint) = observe_endpoint {
            crate::observe::spawn(
                endpoint,
                observe_opts,
                std::sync::Arc::clone(&gateway),
                stop_rx.clone(),
            );
        }
        if let Some(opts) = admin_opts {
            crate::admin::spawn(opts, std::sync::Arc::clone(&gateway), stop_rx.clone());
        }
        if let Some(opts) = archive_browser_opts {
            crate::archive_browser::spawn(
                opts,
                crate::config::instance_name(&config_path),
                std::sync::Arc::clone(&gateway),
                stop_rx.clone(),
            );
        }
        crate::run_frontend(config, crate::config::base_dir(&config_path), stop_rx, gateway).await
    });

    // Flush the archive WAL before the process exits, matching the foreground path.
    if let Some(store) = gateway_for_shutdown.archive_store.get() {
        store.checkpoint();
    }

    let exit_code = match result {
        Ok(()) => ServiceExitCode::Win32(0),
        Err(ref e) => {
            error!(error = %e, "Service exited with error");
            ServiceExitCode::ServiceSpecific(1)
        }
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
    let (service, outcome) = match manager.create_service(&info, ServiceAccess::CHANGE_CONFIG) {
        Ok(service) => (service, Installed::Created),
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_SERVICE_EXISTS) =>
        {
            let service = manager
                .open_service(&name, ServiceAccess::CHANGE_CONFIG)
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

    Ok(outcome)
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
    if let Ok(status) = service.query_status()
        && status.current_state != ServiceState::Stopped
    {
        let _ = service.stop();
        wait_for_stopped(instance, Duration::from_secs(10))?;
    }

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

pub fn wait_for_stopped(instance: &str, timeout: Duration) -> Result<()> {
    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let name = service_name(instance);
    let service = manager
        .open_service(&name, ServiceAccess::QUERY_STATUS)
        .map_err(|e| anyhow!("Cannot open service '{}': {}", name, e))?;

    let deadline = Instant::now() + timeout;
    loop {
        match service.query_status() {
            Ok(s) if s.current_state == ServiceState::Stopped => return Ok(()),
            Ok(_) => {}
            Err(e) => return Err(anyhow!("Cannot query service '{}': {}", name, e)),
        }
        if Instant::now() >= deadline {
            return Err(anyhow!("Service '{}' did not stop within {:?}", name, timeout));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn status(instance: &str, scope: Scope) -> Result<ServiceStatus> {
    let name = service_name(instance);

    let not_installed = ServiceStatus {
        instance: instance.to_string(),
        unit: name.clone(),
        scope,
        state: RunState::NotInstalled,
        enabled: false,
        detail: None,
    };

    let manager = manager(ServiceManagerAccess::CONNECT)?;
    let service = match manager.open_service(
        &name,
        ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG,
    ) {
        Ok(s) => s,
        // The only "error" that is really a state: the service does not exist.
        Err(windows_service::Error::Winapi(e))
            if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) =>
        {
            return Ok(not_installed)
        }
        Err(e) => return Err(anyhow!("Cannot open service '{}': {}", name, e)),
    };

    let scm = service
        .query_status()
        .map_err(|e| anyhow!("Cannot query service '{}': {}", name, e))?;

    let mut detail = None;
    let state = match scm.current_state {
        ServiceState::Running => RunState::Running,
        ServiceState::StartPending => RunState::StartPending,
        ServiceState::StopPending => RunState::StopPending,
        ServiceState::Stopped => match scm.exit_code {
            ServiceExitCode::Win32(0) => RunState::Stopped,
            code => {
                detail = Some(format!("last exit: {code:?}"));
                RunState::Failed
            }
        },
        other => {
            detail = Some(format!("SCM reports {other:?}"));
            RunState::Stopped
        }
    };

    let enabled = service
        .query_config()
        .map(|c| c.start_type == ServiceStartType::AutoStart)
        .unwrap_or(false);

    Ok(ServiceStatus {
        instance: instance.to_string(),
        unit: name,
        scope,
        state,
        enabled,
        detail,
    })
}

const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_SERVICE_EXISTS: i32 = 1073;
