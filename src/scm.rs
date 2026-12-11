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
//! Read-only Service Control Manager queries.
//!
//! In the library rather than the gateway binary so the tray can poll service
//! state in-process.  It used to run `dicom-gateway service status` once per
//! instance per round, and on Windows a process launch is expensive — on-access
//! scanners and cloud-sync filter drivers inspect the image every time, all of
//! it charged as kernel time to the launching thread.  With a handful of
//! instances that kept the tray at a steady fifth of a core.
//!
//! Querying needs no elevation: `SC_MANAGER_CONNECT` and the service's
//! `QUERY_STATUS | QUERY_CONFIG` are granted to interactive users.

use anyhow::{anyhow, Result};
use windows_service::{
    service::{ServiceAccess, ServiceExitCode, ServiceStartType, ServiceState},
    service_manager::{ServiceManager, ServiceManagerAccess},
};

use crate::instance::{config_arg_from_command_line, CommandLineRules, RunState, Scope, ServiceStatus};

const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;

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

/// Installation and run state of `instance` (a sanitised config stem).
pub fn status(instance: &str, scope: Scope) -> Result<ServiceStatus> {
    let name = service_name(instance);

    let not_installed = ServiceStatus {
        instance: instance.to_string(),
        unit: name.clone(),
        scope,
        state: RunState::NotInstalled,
        enabled: false,
        detail: None,
        config: None,
    };

    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| anyhow!("Cannot open the Service Control Manager: {e}"))?;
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

    let scm_config = service.query_config().ok();
    let enabled = scm_config
        .as_ref()
        .is_some_and(|c| c.start_type == ServiceStartType::AutoStart);
    // Read back, the executable path is the whole registered command line,
    // launch arguments included.
    let config = scm_config.and_then(|c| {
        config_arg_from_command_line(&c.executable_path.to_string_lossy(), CommandLineRules::Windows)
    });

    Ok(ServiceStatus {
        instance: instance.to_string(),
        unit: name,
        scope,
        state,
        enabled,
        detail,
        config,
    })
}
