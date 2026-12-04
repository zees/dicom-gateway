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
//! Per-instance state shared between the egui window, the tray menu and the
//! background poll thread.

use std::{path::PathBuf, time::Instant};

use dicom_gateway::instance::{RunState, Scope, ServiceStatus};

/// One `*.toml` in the scanned folder.
#[derive(Clone)]
pub struct Instance {
    /// Config file stem — how the instance is named everywhere.
    pub name: String,
    pub config: PathBuf,
    /// Scope the operator manages this instance in.
    pub scope: Scope,
    pub status: Option<ServiceStatus>,
    /// Live counters from the observe endpoint, when the instance is running.
    pub live: Option<Live>,
    /// What the instance forwards to, for orientation in the row.
    pub summary: Option<String>,
    /// Addresses a client or browser uses to reach this instance, in the form
    /// it would type them — ready to copy into another application.
    pub endpoints: Vec<Endpoint>,
    /// The instance's browser UI, when its configuration asks for one.
    pub admin: Option<AdminLink>,
    /// The configuration as loaded, for the checks that compare instances:
    /// port conflicts, and the New-instance wizard. `None` when it failed.
    pub loaded: Option<std::sync::Arc<dicom_gateway::config::Config>>,
    /// Set when the config does not parse — the row stays visible, greyed, so
    /// a typo is obvious instead of the instance silently disappearing.
    pub config_error: Option<String>,
    /// In-flight verb, if any; buttons stay disabled until it settles.
    pub busy: Option<&'static str>,
    /// Result of the last action, shown inline.
    pub message: Option<Message>,
}

/// Where this instance's browser UI is, and whether it will actually come up.
#[derive(Clone)]
pub struct AdminLink {
    /// URL to open, with a wildcard bind already rewritten to loopback.
    pub url: String,
    /// Why the listener will refuse to start, when it will.
    ///
    /// Carried rather than dropped so the tooltip can say *why* the button is
    /// dead. The refusal is otherwise only visible in that instance's log,
    /// which is precisely where an operator wondering "why is there no web UI"
    /// does not think to look.
    pub refusal: Option<String>,
}

/// One listener of an instance, spelled as a client connects to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// What it is: "DIMSE", "DICOMweb", "Web UI", "Archive".
    pub label: &'static str,
    /// `AET@host:port` for DIMSE, a URL for everything else.
    pub address: String,
    /// A browser page, so the address is offered as a link as well.
    pub browsable: bool,
    /// Something the operator should know about it, e.g. that it uses TLS or
    /// why the listener will refuse to start.
    pub note: Option<String>,
    /// The note is a refusal: the listener will not come up.
    pub refused: bool,
}

#[derive(Clone)]
pub struct Live {
    pub pid: u32,
    pub version: String,
}

#[derive(Clone)]
pub struct Message {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

impl Message {
    pub fn ok(text: impl Into<String>) -> Self {
        Self { text: text.into(), error: false, at: Instant::now() }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self { text: text.into(), error: true, at: Instant::now() }
    }
}

impl Instance {
    pub fn state(&self) -> RunState {
        self.status
            .as_ref()
            .map_or(RunState::NotInstalled, |s| s.state)
    }

    pub fn is_installed(&self) -> bool {
        self.state().is_installed()
    }

    pub fn is_running(&self) -> bool {
        self.state() == RunState::Running
    }

    /// The instance is alive and answering on its observe endpoint.
    ///
    /// Deliberately independent of [`Self::is_running`], which only knows what
    /// the *service manager* thinks. An instance started from a shell is
    /// invisible to systemd but perfectly observable, and gating on service
    /// state alone would disable Observe for it.
    pub fn is_reachable(&self) -> bool {
        self.live.is_some()
    }

    /// Alive, but not managed by any service — someone started it by hand.
    pub fn is_unmanaged(&self) -> bool {
        self.is_reachable() && !self.is_installed()
    }

    /// What the row should say about this instance, preferring what is actually
    /// true over what the service manager reports.
    pub fn state_label(&self) -> String {
        match (self.is_reachable(), self.state()) {
            (true, RunState::NotInstalled) => "running (not a service)".to_string(),
            // systemd says stopped but something is answering: a stale unit, or
            // a hand-started copy alongside it. Worth flagging, not hiding.
            (true, RunState::Stopped | RunState::Failed) => {
                format!("{} · but responding", self.state().label())
            }
            (_, state) => state.label().to_string(),
        }
    }

    /// Colour key for the dot, which follows reality rather than the unit file.
    pub fn effective_state(&self) -> RunState {
        if self.is_reachable() && !self.state().is_installed() {
            RunState::Running
        } else {
            self.state()
        }
    }

    /// Autostart is independent of run state; conflating the two is a classic
    /// source of "it came back after reboot" surprises.
    pub fn is_enabled(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.enabled)
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use dicom_gateway::instance::ServiceStatus;

    fn instance(status: Option<RunState>, reachable: bool) -> Instance {
        Instance {
            name: "gateway".into(),
            config: PathBuf::from("/srv/gw/gateway.toml"),
            scope: Scope::User,
            status: status.map(|state| ServiceStatus {
                instance: "gateway".into(),
                unit: "dicom-gateway-gateway.service".into(),
                scope: Scope::User,
                state,
                enabled: false,
                detail: None,
                config: None,
            }),
            live: reachable.then(|| Live {
                pid: 42,
                version: "0.9.0".into(),
            }),
            summary: None,
            endpoints: Vec::new(),
            admin: None,
            loaded: None,
            config_error: None,
            busy: None,
            message: None,
        }
    }

    #[test]
    fn a_hand_started_instance_is_observable() {
        // The regression: Observe was gated on `is_running`, which only knows
        // what systemd thinks. An instance started from a shell is invisible to
        // the service manager but perfectly attachable.
        let inst = instance(Some(RunState::NotInstalled), true);

        assert!(!inst.is_installed());
        assert!(!inst.is_running());
        assert!(inst.is_reachable(), "Observe must be available");
        assert!(inst.is_unmanaged());
        assert_eq!(inst.state_label(), "running (not a service)");
        assert_eq!(inst.effective_state(), RunState::Running);
    }

    #[test]
    fn a_running_service_with_observe_disabled_is_not_attachable() {
        let inst = instance(Some(RunState::Running), false);

        assert!(inst.is_running());
        assert!(!inst.is_reachable(), "nothing to attach to");
        assert!(!inst.is_unmanaged());
        assert_eq!(inst.state_label(), "running");
    }

    #[test]
    fn a_stopped_service_that_answers_is_flagged_not_hidden() {
        // Something is listening while the unit says stopped — a hand-started
        // copy alongside the service, or a stale unit. Either way the operator
        // should see the contradiction.
        let inst = instance(Some(RunState::Stopped), true);

        assert!(inst.is_reachable());
        assert!(inst.state_label().contains("but responding"));
    }

    #[test]
    fn an_ordinary_running_service_reads_normally() {
        let inst = instance(Some(RunState::Running), true);

        assert!(inst.is_installed());
        assert!(inst.is_running());
        assert!(inst.is_reachable());
        assert!(!inst.is_unmanaged());
        assert_eq!(inst.state_label(), "running");
        assert_eq!(inst.effective_state(), RunState::Running);
    }

    #[test]
    fn nothing_installed_and_nothing_listening_stays_quiet() {
        let inst = instance(None, false);

        assert_eq!(inst.state(), RunState::NotInstalled);
        assert!(!inst.is_reachable());
        assert_eq!(inst.state_label(), "not installed");
    }
}
