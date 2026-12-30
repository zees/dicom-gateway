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
//! Windows Service Control Manager backend.
//!
//! Windows has no user-scope services, so `--scope user` is rejected rather
//! than silently installing a machine-wide service the operator did not ask
//! for.  The SCM work itself lives in [`crate::service`].

use anyhow::{anyhow, Result};

use super::{InstanceSpec, Scope, ServiceStatus};
use crate::service::Installed;

pub fn unit_name(instance: &str) -> String {
    crate::service::service_name(instance)
}

fn require_system_scope(scope: Scope) -> Result<()> {
    if scope == Scope::User {
        return Err(anyhow!(
            "Windows has no user-scope services — use --scope system (requires Administrator)"
        ));
    }
    Ok(())
}

pub fn install(
    spec: &InstanceSpec,
    scope: Scope,
    user: Option<&str>,
    manual: bool,
) -> Result<Vec<String>> {
    require_system_scope(scope)?;

    let mut notes = Vec::new();
    if user.is_some() {
        notes.push(
            "--user is not supported on Windows; the service runs as LocalSystem".to_string(),
        );
    }
    if !spec.config.is_file() {
        return Err(anyhow!("Config file not found: {}", spec.config.display()));
    }

    match crate::service::install(&spec.instance, &spec.config, manual)? {
        Installed::Created => crate::service::start(&spec.instance)?,
        // A service that was already running still holds the *old* image, so a
        // plain start would report it as already running and quietly leave the
        // previous binary serving.
        Installed::Reconfigured => {
            notes.push(format!(
                "'{}' was already installed; its registration was updated \
                 and the service restarted",
                unit_name(&spec.instance)
            ));
            restart(spec, scope)?;
        }
    }
    Ok(notes)
}

pub fn uninstall(spec: &InstanceSpec, scope: Scope) -> Result<()> {
    require_system_scope(scope)?;
    crate::service::uninstall(&spec.instance)
}

pub fn start(spec: &InstanceSpec, scope: Scope) -> Result<()> {
    require_system_scope(scope)?;
    crate::service::start(&spec.instance)
}

pub fn stop(spec: &InstanceSpec, scope: Scope) -> Result<()> {
    require_system_scope(scope)?;
    crate::service::stop(&spec.instance)
}

pub fn restart(spec: &InstanceSpec, scope: Scope) -> Result<()> {
    require_system_scope(scope)?;
    crate::service::stop_and_wait(&spec.instance)
        .and_then(|()| crate::service::start(&spec.instance))
        .map_err(|e| {
            anyhow!(
                "{e:#}. The service was NOT started again. Once it has stopped, start it with: \
                 dicom-gateway --config \"{}\" service start --scope system",
                spec.config.display()
            )
        })
}

pub fn status(spec: &InstanceSpec, scope: Scope) -> Result<ServiceStatus> {
    require_system_scope(scope)?;
    crate::service::status(&spec.instance, scope)
}
