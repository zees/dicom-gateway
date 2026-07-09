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

use anyhow::{anyhow, Result};
use std::{ffi::OsString, time::Duration};
use tracing::{error, info};
use windows_service::{
    define_windows_service,
    service::{
        ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
        ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult},
    service_dispatcher,
    service_manager::{ServiceManager, ServiceManagerAccess},
};

pub const SERVICE_NAME: &str = "DicomGateway";
const SERVICE_DISPLAY_NAME: &str = "DICOM Gateway Service";
const SERVICE_DESCRIPTION: &str = "Gateways DICOM C-FIND requests to DICOMWeb QIDO-RS queries";

// ── Service entry (called by SCM) ─────────────────────────────────────────────

define_windows_service!(ffi_service_main, service_main);

fn service_main(arguments: Vec<OsString>) {
    if let Err(e) = run_service(arguments) {
        error!(error = %e, "Windows service error");
    }
}

fn run_service(_arguments: Vec<OsString>) -> Result<()> {
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let stop_tx = std::sync::Arc::new(stop_tx);
    let stop_tx2 = std::sync::Arc::clone(&stop_tx);

    let status_handle =
        service_control_handler::register(SERVICE_NAME, move |control| match control {
            ServiceControl::Stop => {
                info!("Service stop requested by SCM");
                stop_tx2.send(true).ok();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        })
        .map_err(|e| anyhow!("Failed to register service control handler: {}", e))?;

    status_handle
        .set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Running,
            controls_accepted: ServiceControlAccept::STOP,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
        .map_err(|e| anyhow!("Failed to set service status Running: {}", e))?;

    let config_path = std::path::Path::new("config.toml");
    let config = crate::config::load(config_path)?;

    let gateway_cfg = crate::build_gateway_config(&config, config_path);
    let gateway = crate::tui::GatewayState::new(gateway_cfg);

    let rt = tokio::runtime::Runtime::new()?;
    let result = rt.block_on(async move {
        crate::run_frontend(config, stop_rx, gateway).await
    });

    let exit_code = match result {
        Ok(()) => ServiceExitCode::Win32(0),
        Err(ref e) => {
            error!(error = %e, "Service exited with error");
            ServiceExitCode::ServiceSpecific(1)
        }
    };

    status_handle
        .set_service_status(ServiceStatus {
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

/// Try to dispatch as a Windows Service.  Returns `Ok(true)` if the process
/// was started by SCM, `Ok(false)` if it was started from the command line.
pub fn try_dispatch() -> bool {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main).is_ok()
}

// ── SCM management commands ───────────────────────────────────────────────────

pub fn install(config_path: &str) -> Result<()> {
    let manager =
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CREATE_SERVICE)
            .map_err(|e| anyhow!("Cannot open Service Manager: {}", e))?;

    let binary_path = std::env::current_exe()?;

    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(SERVICE_DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: binary_path,
        // Pass the config file path so the service finds it
        launch_arguments: vec![
            OsString::from("--config"),
            OsString::from(config_path),
        ],
        dependencies: vec![],
        account_name: None,  // LocalSystem
        account_password: None,
    };

    let service = manager
        .create_service(&info, ServiceAccess::CHANGE_CONFIG)
        .map_err(|e| anyhow!("Failed to create service: {}", e))?;

    // Set description
    service
        .set_description(SERVICE_DESCRIPTION)
        .map_err(|e| anyhow!("Failed to set service description: {}", e))?;

    println!("Service '{}' installed successfully.", SERVICE_NAME);
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let manager =
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .map_err(|e| anyhow!("Cannot open Service Manager: {}", e))?;

    let service = manager
        .open_service(SERVICE_NAME, ServiceAccess::DELETE)
        .map_err(|e| anyhow!("Cannot open service '{}': {}", SERVICE_NAME, e))?;

    service
        .delete()
        .map_err(|e| anyhow!("Failed to delete service: {}", e))?;

    println!("Service '{}' uninstalled.", SERVICE_NAME);
    Ok(())
}

pub fn start() -> Result<()> {
    let manager =
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .map_err(|e| anyhow!("Cannot open Service Manager: {}", e))?;

    let service = manager
        .open_service(SERVICE_NAME, ServiceAccess::START)
        .map_err(|e| anyhow!("Cannot open service: {}", e))?;

    service
        .start::<OsString>(&[])
        .map_err(|e| anyhow!("Failed to start service: {}", e))?;

    println!("Service '{}' started.", SERVICE_NAME);
    Ok(())
}

pub fn stop() -> Result<()> {
    let manager =
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
            .map_err(|e| anyhow!("Cannot open Service Manager: {}", e))?;

    let service = manager
        .open_service(SERVICE_NAME, ServiceAccess::STOP)
        .map_err(|e| anyhow!("Cannot open service: {}", e))?;

    service
        .stop()
        .map_err(|e| anyhow!("Failed to stop service: {}", e))?;

    println!("Service '{}' stopped.", SERVICE_NAME);
    Ok(())
}
