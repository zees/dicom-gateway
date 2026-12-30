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
#[cfg(test)]
mod test_support;
mod admin;
mod app_state;
mod archive_browser;
mod audit;
mod auth;
mod cert_watch;
mod config;
mod error;
mod dimse;
mod dicomweb;
mod frontend_tls;
mod limits;
mod archive;
mod backend;
mod fhir;
mod perf;
mod pipeline;
mod render;
mod push;
mod redact;
mod telemetry;
mod tui;
mod observe;
mod service_ctl;
mod shutdown;
#[cfg(windows)]
mod service;

pub use app_state::AppState;
pub(crate) use shutdown::{restart_wanted, shut_down_runtime};

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use std::{path::{Path, PathBuf}, sync::{atomic::{AtomicBool, Ordering}, Arc}};
use tracing::{error, info, warn};
use tracing_subscriber::{fmt, EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};
use x509_parser::{extensions::GeneralName, prelude::parse_x509_certificate};

use backend::Backend;
use config::{BackendMode, FrontendMode};
use tui::{GatewayConfig, GatewayState, state::FrontendTlsCertInfo};

// ── CLI definition ────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "dicom-gateway",
    about = "DICOM gateway — configurable DIMSE/DICOMWeb frontend and backend",
    version
)]
struct Cli {
    /// Path to the configuration file
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,

    /// Disable the terminal UI even when running interactively
    #[arg(long)]
    no_tui: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run in the foreground (useful for testing and debugging)
    Run,

    /// Manage this configuration as a system service
    Service {
        #[command(subcommand)]
        command: service_ctl::ServiceCommand,
    },

    /// Manage administrator accounts for the browser UI
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },

    /// Run a pipeline's script over DICOM files, offline: no network, no
    /// backend. Writes what would be forwarded and what would be generated.
    PipelineTest {
        /// Called AE title of the pipeline, as in [[frontend.scp.pipelines]]
        #[arg(long)]
        ae: String,
        /// Folder for the results (`forwarded/` and `generated/`)
        #[arg(long)]
        out: PathBuf,
        /// Calling AE title the hooks see
        #[arg(long, default_value = "PIPELINE-TEST")]
        calling_aet: String,
        /// DICOM files or folders, sent in this order as one association
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
    },

    /// Attach the TUI to a running instance over its observe socket
    Attach {
        /// Observe socket / pipe to connect to (default: derived from --config)
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Print a single JSON snapshot and exit instead of rendering the TUI
        #[arg(long)]
        json: bool,
    },
}

// ── Entry point ───────────────────────────────────────────────────────────────

fn main() -> Result<()> {
    #[cfg(windows)]
    {
        // The SCM starts the registered image path, which carries only
        // `--config <path>` — never a subcommand.  Anything the operator typed
        // has a subcommand or asks for help, so the dispatcher is only tried
        // when the arguments look like an SCM launch.  `try_dispatch` itself
        // fails fast when the process was not started by the SCM.
        let looks_like_scm_launch = Cli::try_parse()
            .map(|cli| cli.command.is_none())
            .unwrap_or(false);

        if looks_like_scm_launch && service::try_dispatch() {
            return Ok(());
        }
    }

    let cli = Cli::parse();

    // Anchor the config path before anything derives from it.  `std::path::absolute`
    // only prepends the working directory (no filesystem access, no symlink
    // resolution), so the instance's log directory, archive and observe socket
    // stay put even when the process is later re-executed elsewhere.
    let config_path = std::path::absolute(&cli.config).unwrap_or_else(|_| cli.config.clone());

    // Service management runs before the config is loaded: `service status` must
    // work for an instance whose config no longer parses, and none of the verbs
    // want a log file of their own.
    if let Some(Command::Service { command }) = &cli.command {
        return service_ctl::dispatch(command, &config_path);
    }

    if let Some(Command::Admin { command }) = &cli.command {
        let AdminCommand::Passwd { name } = command;
        return admin::passwd::run(name);
    }

    if let Some(Command::PipelineTest { ae, out, calling_aet, inputs }) = &cli.command {
        tracing_subscriber::fmt().with_writer(std::io::stderr).with_target(false).init();
        let config = config::parse_file(&config_path)?;
        return pipeline::pipeline_test(&config, ae, calling_aet, inputs, out);
    }

    // Parsed, not yet checked: `config::validate` runs below, once logging is
    // up, so a refusal is written where an operator looks for it instead of
    // only to a stderr a service manager throws away.
    let config = config::parse_file(&config_path)?;

    let use_tui = tui::is_tty() && !cli.no_tui;

    // Build GatewayConfig from the loaded configuration.
    let gateway_cfg = build_gateway_config(&config, &config_path);
    let gateway = GatewayState::new(gateway_cfg);
    let unknown_perf_kinds = gateway.perf.configure(&config.performance.exclude);

    // `attach` is not the instance, and must not log in its name.
    let log_export = if matches!(cli.command, None | Some(Command::Run)) {
        telemetry::log_export(&config, &config_path)
    } else {
        Ok(None)
    };
    init_logging(&config.log, &config_path, use_tui, Arc::clone(&gateway), &log_export)?;

    // A typo in what to measure must not keep the gateway from serving.
    for id in unknown_perf_kinds {
        warn!(entry = %id, "Unknown operation kind in [performance] exclude; ignored");
    }

    if let Err(e) = config::validate(&config) {
        error!(
            config = %config_path.display(),
            error = %format!("{e:#}"),
            "Refusing to start: the configuration is not one the gateway can run"
        );
        if let Ok(Some(logs)) = log_export {
            logs.stop(telemetry::STOP_LIMIT);
        }
        return Err(e);
    }

    match cli.command.unwrap_or(Command::Run) {
        Command::Run => {
            if !use_tui {
                println!("DICOM Gateway");
                println!("============");
            }
            info!(version = env!("CARGO_PKG_VERSION"), "Starting DICOM Gateway");

            let restart_requested = Arc::new(AtomicBool::new(false));
            // Set by a stop signal. It wins over a restart a watcher asked for,
            // including one already draining (see `restart_wanted`).
            let stop_requested = Arc::new(AtomicBool::new(false));

            // Before the listeners and the admin UI read their certificates,
            // so a file replaced while they start is seen as a change.
            let cert_baseline = cert_watch::Baseline::take(&config, &config_path);

            // Also before the runtime: its HTTP client is a blocking one.
            let telemetry = telemetry::start(&config, &config_path, &gateway, log_export);

            // Create channels before the runtime so the TUI thread can be
            // joined after block_on returns (guaranteeing terminal cleanup).
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            let stop_tx = Arc::new(stop_tx);

            let tui_handle = if use_tui {
                Some(tui::start_tui(Arc::clone(&gateway), stop_rx.clone(), Arc::clone(&stop_tx)))
            } else {
                None
            };

            // Keep a gateway handle past run_frontend (which consumes its own
            // clone) so we can flush the archive DB after the runtime stops.
            let gateway_for_shutdown = Arc::clone(&gateway);

            // Captured before `config` is moved into run_frontend.
            let observe_endpoint = config
                .observe
                .enabled
                .then(|| observe::default_socket(&config, &config_path));
            let observe_opts = observe::ObserveOptions {
                instance: config::instance_name(&config_path),
                allow_control: config.observe.allow_control,
                observer: observe::observer(&config, &config_path),
            };

            // Resolved here for the same reason as the observe endpoint: the
            // config is moved into run_frontend below.  A refusal is logged by
            // `prepare` and leaves the gateway running.
            let admin_opts = admin::prepare(&config, &config_path);
            let archive_browser_opts = archive_browser::prepare(&config);

            let rt = tokio::runtime::Runtime::new()?;
            let result = rt.block_on(async {
                let restart_requested_for_watcher = Arc::clone(&restart_requested);

                let stop_tx_signal = Arc::clone(&stop_tx);
                let stop_requested_signal = Arc::clone(&stop_requested);
                tokio::spawn(async move {
                    #[cfg(unix)]
                    let mut sigterm = {
                        use tokio::signal::unix::{signal, SignalKind};
                        signal(SignalKind::terminate()).expect("Failed to register SIGTERM handler")
                    };
                    // Shutdown waits for open DIMSE associations, which can take
                    // as long as a transfer does. A second signal is the way out.
                    for signals_seen in 1u32.. {
                        #[cfg(unix)]
                        tokio::select! {
                            _ = tokio::signal::ctrl_c() => {}
                            _ = sigterm.recv() => {}
                        }
                        #[cfg(windows)]
                        tokio::signal::ctrl_c()
                            .await
                            .expect("Failed to register Ctrl-C handler");
                        if signals_seen == 1 {
                            info!("Shutdown signal received; open associations finish first (signal again to stop now)");
                            stop_requested_signal.store(true, Ordering::SeqCst);
                            stop_tx_signal.send(true).ok();
                        } else {
                            warn!("Second shutdown signal; stopping without waiting for open associations");
                            std::process::exit(130);
                        }
                    }
                });

                spawn_config_watcher(
                    config_path.clone(),
                    Arc::clone(&stop_tx),
                    Arc::clone(&restart_requested_for_watcher),
                );
                cert_watch::spawn(cert_baseline, Arc::clone(&stop_tx), restart_requested_for_watcher);

                if let Some(endpoint) = observe_endpoint {
                    observe::spawn(
                        endpoint,
                        observe_opts,
                        Arc::clone(&gateway),
                        gateway.shutdown.pages_stop(),
                    );
                }

                if let Some(opts) = admin_opts {
                    admin::spawn(opts, Arc::clone(&gateway), gateway.shutdown.pages_stop());
                }

                if let Some(opts) = archive_browser_opts {
                    archive_browser::spawn(
                        opts,
                        &config_path,
                        Arc::clone(&gateway),
                        gateway.shutdown.pages_stop(),
                    );
                }

                run_frontend(config, config::base_dir(&config_path), stop_rx, gateway).await
            });

            // Wait for the TUI thread to finish terminal cleanup before exiting.
            if let Some(handle) = tui_handle {
                let _ = handle.join();
            }

            // Frontends have stopped; flush the WAL into the main DB before we
            // potentially exec()/exit() on restart (which skip Drop entirely).
            if let Some(store) = gateway_for_shutdown.archive_store.get() {
                store.checkpoint();
            }

            // A stop that arrived during a restart's drain wins.
            let restart = restart_wanted(&restart_requested, &stop_requested);
            if restart {
                info!("Restarting after graceful shutdown");
            }
            // Last, so that the lines above are exported too.
            if let Some(telemetry) = telemetry {
                telemetry.stop(telemetry::STOP_LIMIT);
            }
            if restart {
                restart_process();
            }

            shut_down_runtime(rt);
            result
        }

        // All handled before the config is loaded.
        Command::Admin { .. }
        | Command::PipelineTest { .. }
        | Command::Service { .. } => unreachable!("dispatched above"),

        Command::Attach { socket, json } => {
            let endpoint = socket.unwrap_or_else(|| observe::default_socket(&config, &config_path));
            if json {
                observe::print_snapshot(&endpoint)
            } else {
                tui::attach(&endpoint)
            }
        }

    }
}

#[derive(Subcommand, Clone)]
enum AdminCommand {
    /// Hash a password for an [[admin.users]] entry
    Passwd {
        /// Account name
        name: String,
    },
}

pub async fn run_frontend(
    config: config::Config,
    instance_dir: PathBuf,
    stop_rx: tokio::sync::watch::Receiver<bool>,
    gateway: Arc<GatewayState>,
) -> Result<()> {
    // Started before any listener accepts and stopped after all have closed,
    // so Application Start and Stop bracket everything the instance did, even
    // when a frontend fails on the way up.
    let audit = audit::runtime::AuditRuntime::start(&config)?;
    let mut receiving = None;
    let mut receiver_failed = None;
    if let Some(audit) = &audit {
        let mut ctx = audit::context::AuditContext::new(audit.sink().clone(), audit.identity().application.clone());
        if let Some(log) = audit.log() {
            ctx = ctx.with_log(Arc::clone(log));
        }
        if let Some(forwarder) = audit.forwarder() {
            ctx = ctx.with_forwarder(Arc::clone(forwarder));
        }
        let receiver = audit::repo::receive::ReceiverStatus::for_config(&config)?;
        if let Some(status) = &receiver {
            ctx = ctx.with_receiver(Arc::clone(status));
        }
        let ctx = Arc::new(ctx);
        gateway.set_audit(Arc::clone(&ctx));
        // Other systems' audit messages (plan 44 part B), stored by the same
        // repository the gateway's own events go to.
        if let (Some(status), Some(log)) = (receiver, audit.log()) {
            let started = audit::repo::receive::start(
                &config,
                status,
                Arc::clone(&log.repo),
                audit.forwarder().cloned(),
                ctx,
            )
            .await;
            match started {
                Ok(r) => receiving = Some(r),
                Err(e) => receiver_failed = Some(e),
            }
        }
    }
    if let Some(e) = receiver_failed {
        // Application Stop still brackets the Start already recorded.
        if let Some(audit) = audit {
            audit.stop().await;
        }
        return Err(e);
    }
    let result = serve_frontends(config, instance_dir, stop_rx, gateway).await;
    if let Some(receiving) = receiving {
        receiving.stop().await;
    }
    if let Some(audit) = audit {
        audit.stop().await;
    }
    result
}

async fn serve_frontends(
    config: config::Config,
    instance_dir: PathBuf,
    stop_rx: tokio::sync::watch::Receiver<bool>,
    gateway: Arc<GatewayState>,
) -> Result<()> {
    log_disabled_services(&config);
    let wait_limit = config.frontend.scp.shutdown_wait_limit();
    let (stop_web, web_stop_rx) = tokio::sync::watch::channel(false);
    let result = match config.frontend.mode {
        FrontendMode::Dimse => {
            let backend = Arc::new(build_scp_backend(&config, &instance_dir, &gateway)?);
            info!("Frontend: DIMSE SCP");
            let scp = dimse::scp::run(config, backend, stop_rx, Arc::clone(&gateway));
            shutdown::serve(&gateway, wait_limit, scp, std::future::ready(Ok(())), stop_web).await
        }
        FrontendMode::DicomWeb => {
            let fe_cfg = config.frontend.dicomweb.as_ref()
                .ok_or_else(|| anyhow!("[frontend.dicomweb] section missing"))?;
            let backend = match config.backend.mode {
                BackendMode::Dimse => {
                    let dimse_cfg = config.dimse_client.clone()
                        .ok_or_else(|| anyhow!("[dimse_client] section missing"))?;
                    info!(host = %dimse_cfg.host, port = dimse_cfg.port,
                          max_connections = dimse_cfg.max_connections,
                          acquire_timeout_secs = dimse_cfg.acquire_timeout_secs,
                          "Backend: DIMSE SCU");
                    let backend = Backend::dimse(dimse_cfg, Some(&instance_dir))?
                        .recording_assocs(gateway.outbound_assocs());
                    share_with_admin(&backend, &gateway);
                    backend
                }
                BackendMode::Archive => {
                    let arc_cfg = config.archive.as_ref()
                        .ok_or_else(|| anyhow!("[archive] section missing"))?;
                    info!(dir = %arc_cfg.dir.display(), "Backend: local archive");
                    let dir = arc_cfg.dir.clone();
                    let store = Arc::new(tokio::task::block_in_place(|| {
                        crate::archive::ArchiveStore::open(dir)
                    })?);
                    gateway.set_archive_store(Arc::clone(&store));
                    spawn_archive_reconcile(&store);
                    Backend::LocalArchive(store)
                }
                BackendMode::DicomWeb => {
                    let dw = config.dicomweb.as_ref()
                        .ok_or_else(|| anyhow!("[dicomweb] section missing"))?;
                    log_encoding_translation(fe_cfg.encoding, dw.encoding);
                    // Only a frontend offering JSON may need the retrieve cache.
                    build_dicomweb_backend(&config, fe_cfg.encoding.json().then_some(&instance_dir), &gateway)?
                }
            };
            info!(addr = %fe_cfg.bind_addr, "Frontend: DICOMWeb HTTP server");
            let ttl = fe_cfg.send_request_ttl_secs;
            let fhir_dicomweb_endpoint = config.fhir.as_ref()
                .filter(|f| f.mode == config::FhirMode::Local)
                .and_then(|f| f.dicomweb_endpoint_url.clone());
            let fhir_mount = config.fhir.as_ref()
                .filter(|f| f.mode == config::FhirMode::Local)
                .map(|f| f.path.clone());
            let (sub_tx, sub_rx) = tokio::sync::broadcast::channel::<tui::state::SubscriptionEvent>(256);
            let changes_rx = sub_tx.subscribe();
            gateway.subscription_tx.set(sub_tx).ok();
            let is_archive = config.backend.mode == BackendMode::Archive;
            let allow_delete = is_archive
                && config.archive.as_ref().is_some_and(|a| a.allow_delete);
            let changes_enabled = is_archive
                && config.archive.as_ref().is_some_and(|a| a.changes);
            let state = Arc::new(
                AppState::new(backend, Arc::clone(&gateway), config.auth.clone(), ttl)
                    .with_disabled_services(fe_cfg.disabled_services.clone())
                    .with_fhir_endpoint(fhir_dicomweb_endpoint)
                    .with_allow_delete(allow_delete)
                    .with_changes(changes_enabled)
                    .with_public_url(fe_cfg.public_url.clone())
                    .with_cors_allowed_origins(fe_cfg.cors_allowed_origins.clone())
                    .with_encoding(fe_cfg.encoding)
                    .with_enforce_auth(is_archive),
            );
            // Independent of [fhir]: the change feed is the pull complement for
            // clients that cannot accept a webhook, and must run whether or not
            // FHIR Subscriptions are configured.
            if changes_enabled {
                start_change_recorder(&config, &gateway, changes_rx);
            }
            if let Some(fhir_cfg) = &config.fhir {
                match fhir_cfg.mode {
                    config::FhirMode::Remote =>
                        fhir::backend_push::start_fhir_backend_push_task(fhir_cfg.clone(), Arc::clone(&state), sub_rx),
                    config::FhirMode::Local =>
                        fhir::subscription::start_subscription_delivery_task(Arc::clone(&state), sub_rx),
                }
            }
            let web = dicomweb::server::run(fe_cfg, &config.frontend, fhir_mount.as_deref(), state, web_stop_rx);
            shutdown::serve(&gateway, wait_limit, shutdown::no_scp(stop_rx), web, stop_web).await
        }
        FrontendMode::Both => {
            // Open one ArchiveStore and share it between both frontends.
            let arc_cfg = config.archive.as_ref()
                .ok_or_else(|| anyhow!("[archive] section missing"))?;
            let store = Arc::new(tokio::task::block_in_place(|| {
                crate::archive::ArchiveStore::open(arc_cfg.dir.clone())
            })?);
            gateway.set_archive_store(Arc::clone(&store));
            spawn_archive_reconcile(&store);
            info!(dir = %arc_cfg.dir.display(), "Backend: local archive (shared)");

            let fe_cfg = config.frontend.dicomweb.clone()
                .ok_or_else(|| anyhow!("[frontend.dicomweb] section missing"))?;

            let scp_backend = Arc::new(Backend::LocalArchive(Arc::clone(&store)));
            let fhir_dicomweb_endpoint = config.fhir.as_ref()
                .filter(|f| f.mode == config::FhirMode::Local)
                .and_then(|f| f.dicomweb_endpoint_url.clone());
            let fhir_mount = config.fhir.as_ref()
                .filter(|f| f.mode == config::FhirMode::Local)
                .map(|f| f.path.clone());
            let (sub_tx, sub_rx) = tokio::sync::broadcast::channel::<tui::state::SubscriptionEvent>(256);
            let changes_rx = sub_tx.subscribe();
            gateway.subscription_tx.set(sub_tx).ok();
            let http_state = Arc::new(
                AppState::new(
                    Backend::LocalArchive(Arc::clone(&store)),
                    Arc::clone(&gateway),
                    config.auth.clone(),
                    fe_cfg.send_request_ttl_secs,
                )
                .with_disabled_services(fe_cfg.disabled_services.clone())
                .with_fhir_endpoint(fhir_dicomweb_endpoint)
                .with_allow_delete(arc_cfg.allow_delete)
                .with_changes(arc_cfg.changes)
                .with_public_url(fe_cfg.public_url.clone())
                .with_cors_allowed_origins(fe_cfg.cors_allowed_origins.clone())
                    .with_encoding(fe_cfg.encoding)
                .with_enforce_auth(true),
            );
            if arc_cfg.changes {
                start_change_recorder(&config, &gateway, changes_rx);
            }
            if let Some(fhir_cfg) = &config.fhir {
                match fhir_cfg.mode {
                    config::FhirMode::Remote =>
                        fhir::backend_push::start_fhir_backend_push_task(fhir_cfg.clone(), Arc::clone(&http_state), sub_rx),
                    config::FhirMode::Local =>
                        fhir::subscription::start_subscription_delivery_task(Arc::clone(&http_state), sub_rx),
                }
            }
            let frontend_cfg = config.frontend.clone();

            info!(
                scp = format!("{}:{}", config.frontend.scp.host, config.frontend.scp.port),
                http = %fe_cfg.bind_addr,
                "Frontend: DIMSE SCP + DICOMWeb HTTP"
            );

            let scp = dimse::scp::run(config, scp_backend, stop_rx, Arc::clone(&gateway));
            let web = dicomweb::server::run(&fe_cfg, &frontend_cfg, fhir_mount.as_deref(), http_state, web_stop_rx);
            shutdown::serve(&gateway, wait_limit, scp, web, stop_web).await
        }
    };

    // Said out loud here rather than left to whatever the caller does with the
    // error: a frontend that fails on the way up (a port already taken, an
    // address that will not parse) otherwise ends the process with the log
    // file's last line being "starting", which reads like a silent death.
    if let Err(e) = &result {
        error!(error = %format!("{e:#}"), "Frontend stopped with an error");
    }

    // Frontends have stopped; flush the archive WAL into the main DB so the
    // database is left clean on every entry point — including the Windows
    // service, which does not pass through main()'s shutdown handling.
    if let Some(store) = gateway.archive_store.get() {
        tokio::task::block_in_place(|| store.checkpoint());
    }
    result
}

// ── Config file watcher ───────────────────────────────────────────────────────

pub(crate) fn spawn_config_watcher(
    path: PathBuf,
    stop_tx: Arc<tokio::sync::watch::Sender<bool>>,
    restart_requested: Arc<AtomicBool>,
) {
    let initial_mtime = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok();

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            interval.tick().await;

            // Stop watching once shutdown is already in progress.
            if *stop_tx.borrow() {
                break;
            }

            let current_mtime = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok();

            if current_mtime != initial_mtime {
                info!(path = %path.display(), "Config file changed — restarting");
                // Brief pause so editors that write in two steps finish.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                restart_requested.store(true, Ordering::SeqCst);
                stop_tx.send(true).ok();
                break;
            }
        }
    });
}

fn restart_process() -> ! {
    let exe = std::env::current_exe().expect("Cannot resolve current executable");
    let args: Vec<_> = std::env::args_os().skip(1).collect();

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(&exe).args(&args).exec();
        panic!("exec failed: {err}");
    }

    #[cfg(not(unix))]
    {
        let _ = std::process::Command::new(&exe).args(&args).spawn();
        std::process::exit(0);
    }
}

/// Spawn a background task that reconciles the archive DB against the `.dcm`
/// files on disk, self-healing a lost, empty, or stale index at startup. Runs
/// off the frontends' critical path, so servers begin accepting requests
/// immediately while the scan proceeds concurrently.
fn spawn_archive_reconcile(store: &Arc<archive::ArchiveStore>) {
    let store = Arc::clone(store);
    tokio::spawn(async move {
        match tokio::task::spawn_blocking(move || store.reconcile_with_filesystem()).await {
            Ok(Ok(stats)) => info!(added = stats.added, pruned = stats.pruned,
                                   errors = stats.errors, "Archive reconcile complete"),
            Ok(Err(e)) => warn!(error = %e, "Archive reconcile failed"),
            Err(e)     => warn!(error = %e, "Archive reconcile task panicked"),
        }
    });
}

/// Turn on the change log and start the recorder draining `SubscriptionEvent`s
/// into it.
///
/// The store flag is what makes `delete_scope` record removals, so it must be
/// set even though the recorder itself only sees arrivals.
fn start_change_recorder(
    config: &config::Config,
    gateway: &Arc<GatewayState>,
    rx: tokio::sync::broadcast::Receiver<tui::state::SubscriptionEvent>,
) {
    let Some(store) = gateway.archive_store.get() else {
        warn!("Change feed enabled but no archive store is open; feed not started");
        return;
    };
    let retain = config.archive.as_ref().map_or(0, |a| a.changes_retain);
    store.set_changes_enabled(true);
    archive::start_change_recorder_task(Arc::clone(store), rx, retain);
}

/// Name the services switched off on the interfaces this instance runs, so a
/// log read later shows which scenario it was running.
fn log_disabled_services(config: &config::Config) {
    use config::{disabled_labels, DicomWebService, DimseService};

    let dimse = |s: &[DimseService]| disabled_labels(s, DimseService::label);
    let dicomweb = |s: &[DicomWebService]| disabled_labels(s, DicomWebService::label);
    let interfaces = [
        (
            "DIMSE frontend",
            (config.frontend.mode != FrontendMode::DicomWeb)
                .then(|| dimse(&config.frontend.scp.disabled_services))
                .flatten(),
        ),
        (
            "DICOMweb frontend",
            config.frontend.dicomweb.as_ref()
                .filter(|_| config.frontend.mode != FrontendMode::Dimse)
                .and_then(|fe| dicomweb(&fe.disabled_services)),
        ),
        (
            "DIMSE backend",
            config.dimse_client.as_ref()
                .filter(|_| config.backend.mode == BackendMode::Dimse)
                .and_then(|dc| dimse(&dc.disabled_services)),
        ),
        (
            "DICOMweb backend",
            config.dicomweb.as_ref()
                .filter(|_| config.backend.mode == BackendMode::DicomWeb)
                .and_then(|dw| dicomweb(&dw.disabled_services)),
        ),
    ];
    for (interface, disabled) in interfaces {
        if let Some(disabled) = disabled {
            warn!(interface, disabled = %disabled, "Services disabled by configuration");
        }
    }
    if !config.render.enabled {
        warn!("Image rendering disabled by configuration ([render] enabled = false)");
    }
    if let Some(dc) = config.dimse_client.as_ref().filter(|_| config.backend.mode == BackendMode::Dimse) {
        match dc.effective_retrieve_method() {
            None => warn!("DIMSE backend: C-GET and C-MOVE are both disabled; retrieves will fail"),
            Some(method) if method != dc.retrieve_method => warn!(
                configured = ?dc.retrieve_method, used = ?method,
                "DIMSE backend: retrieve_method is disabled; retrieving with the other"
            ),
            Some(_) => {}
        }
    }
}

/// Hand the admin UI what it shows or changes of a relaying backend: a DIMSE
/// backend's learned SOP classes, when it retrieves by C-GET — the only
/// retrieve that learns them — and the fallback token the admin API replaces.
fn share_with_admin(backend: &Backend, gateway: &GatewayState) {
    if let Backend::Dimse { config, learned, .. } = backend
        && matches!(config.effective_retrieve_method(), Some(config::RetrieveMethod::CGet))
    {
        gateway.set_learned_sop_classes(Arc::clone(learned));
    }
    if let Some(token) = backend.fallback_token() {
        gateway.set_fallback_token(Arc::clone(token));
    }
}

/// Build the DICOMweb backend; `instance_dir` is where a retrieve cache may be
/// kept (see [`Backend::dicomweb`]).
fn build_dicomweb_backend(
    config: &config::Config,
    instance_dir: Option<&Path>,
    gateway: &Arc<GatewayState>,
) -> Result<Backend> {
    let dw = config.dicomweb.as_ref()
        .ok_or_else(|| anyhow!("[dicomweb] section missing"))?;
    let backend = Backend::dicomweb(dw.clone(), instance_dir)?
        .recording_assocs(gateway.outbound_assocs());
    share_with_admin(&backend, gateway);
    info!(max_parallel_connections = dw.max_parallel_connections,
          acquire_timeout_secs = dw.acquire_timeout_secs,
          encoding = dw.encoding.id(),
          retrieve_cache = backend.retrieve_cache_stats().is_some(),
          "Backend: DICOMWeb — {}", dw.base_url);
    Ok(backend)
}

/// Name the encoding pair of a DICOMweb → DICOMweb gateway, and what it
/// translates (plan 30, Decision 1).
fn log_encoding_translation(frontend: config::FrontendEncoding, backend: config::BackendEncoding) {
    use config::BackendEncoding;
    let translated = match backend {
        BackendEncoding::Json if frontend.binary() => Some("binary clients are translated to JSON"),
        BackendEncoding::Binary if frontend.json() => Some("JSON clients are translated to Part-10"),
        _ => None,
    };
    match translated {
        Some(what) => info!(frontend = frontend.id(), backend = backend.id(),
                            "DICOMweb → DICOMweb: {what}"),
        None => info!(frontend = frontend.id(), backend = backend.id(),
                      "DICOMweb → DICOMweb without translation: a proxy"),
    }
}

/// Build the backend for the DIMSE SCP frontend from config.
fn build_scp_backend(
    config: &config::Config,
    instance_dir: &Path,
    gateway: &Arc<GatewayState>,
) -> Result<Backend> {
    match config.backend.mode {
        BackendMode::DicomWeb => build_dicomweb_backend(config, None, gateway),
        BackendMode::Dimse => {
            let dmc = config.dimse_client.as_ref()
                .ok_or_else(|| anyhow!("[dimse_client] section missing for DIMSE backend"))?;
            info!(host = %dmc.host, port = dmc.port, ae = %dmc.called_ae_title,
                  max_connections = dmc.max_connections,
                  acquire_timeout_secs = dmc.acquire_timeout_secs,
                  "Backend: DIMSE SCU");
            let backend = Backend::dimse(dmc.clone(), Some(instance_dir))?
                .recording_assocs(gateway.outbound_assocs());
            share_with_admin(&backend, gateway);
            Ok(backend)
        }
        BackendMode::Archive => {
            let arc_cfg = config.archive.as_ref()
                .ok_or_else(|| anyhow!("[archive] section missing"))?;
            info!(dir = %arc_cfg.dir.display(), "Backend: local archive");
            let store = Arc::new(tokio::task::block_in_place(|| {
                crate::archive::ArchiveStore::open(arc_cfg.dir.clone())
            })?);
            gateway.set_archive_store(Arc::clone(&store));
            spawn_archive_reconcile(&store);
            Ok(Backend::LocalArchive(store))
        }
    }
}

// ── GatewayConfig builder ──────────────────────────────────────────────────────

fn build_gateway_config(config: &config::Config, config_path: &Path) -> GatewayConfig {
    let config_name = config::config_file_name(config_path);
    let dimse_scp = match config.frontend.mode {
        FrontendMode::Dimse | FrontendMode::Both => Some(format!(
            "{}@localhost:{}",
            config.frontend.scp.ae_title, config.frontend.scp.port,
        )),
        _ => None,
    };

    let dicomweb_frontend = match config.frontend.mode {
        FrontendMode::DicomWeb | FrontendMode::Both => config
            .frontend.dicomweb.as_ref()
            .map(|c| c.bind_addr.clone()),
        _ => None,
    };

    let dicomweb_frontend_path = match config.frontend.mode {
        FrontendMode::DicomWeb | FrontendMode::Both => config
            .frontend.dicomweb.as_ref()
            .map(|c| c.path.clone()),
        _ => None,
    };

    let fhir_frontend_path = config.fhir.as_ref()
        .filter(|f| f.mode == config::FhirMode::Local)
        .map(|f| f.path.clone());
    let fhir_remote_endpoint = config.fhir.as_ref()
        .filter(|f| f.mode == config::FhirMode::Remote)
        .and_then(|f| f.endpoint.clone());

    let dimse_scu = match config.backend.mode {
        BackendMode::Dimse => config.dimse_client.as_ref().map(|c| {
            format!("{}:{} / {} / max {}", c.host, c.port, c.called_ae_title, c.max_connections)
        }),
        _ => None,
    };

    let dicomweb_backend = match config.backend.mode {
        BackendMode::DicomWeb => config.dicomweb.as_ref().map(|c| c.base_url.clone()),
        _ => None,
    };

    let archive = match config.backend.mode {
        BackendMode::Archive => config.archive.as_ref().map(|c| c.dir.display().to_string()),
        _ => None,
    };

    let has_tls_material = matches!((&config.frontend.tls_cert, &config.frontend.tls_key), (Some(_), Some(_)));
    let dimse_tls = has_tls_material && config.frontend.dimse_tls_enabled();
    let dicomweb_tls = has_tls_material && config.frontend.dicomweb_tls_enabled();
    let frontend_tls_cert = build_frontend_tls_cert_info(config);

    let sop_classes_negotiation = dimse_scp.is_some();

    GatewayConfig {
        config_name,
        dimse_scp,
        dicomweb_frontend,
        dicomweb_frontend_path,
        fhir_frontend_path,
        fhir_remote_endpoint,
        dimse_tls,
        dicomweb_tls,
        frontend_tls_cert,
        dimse_scu,
        dicomweb_backend,
        archive,
        auth_enabled: config.auth.is_some() && config.backend.mode == BackendMode::Archive,
        sop_classes_learned: config.backend.mode == BackendMode::Dimse
            && config.dimse_client.as_ref()
                .is_some_and(|c| matches!(c.effective_retrieve_method(), Some(config::RetrieveMethod::CGet))),
        sop_classes_negotiation,
    }
}

fn build_frontend_tls_cert_info(config: &config::Config) -> Option<FrontendTlsCertInfo> {
    let should_show_tls_cert = match config.frontend.mode {
        FrontendMode::Dimse => config.frontend.dimse_tls_enabled(),
        FrontendMode::DicomWeb => config.frontend.dicomweb_tls_enabled(),
        FrontendMode::Both => {
            config.frontend.dimse_tls_enabled() || config.frontend.dicomweb_tls_enabled()
        }
    };
    if !should_show_tls_cert {
        return None;
    }

    let (cert_path, key_path) = match (&config.frontend.tls_cert, &config.frontend.tls_key) {
        (Some(cert), Some(key)) => (cert, key),
        _ => return None,
    };

    let mut info = FrontendTlsCertInfo {
        cert_path: cert_path.display().to_string(),
        key_path: key_path.display().to_string(),
        subject: None,
        issuer: None,
        serial: None,
        not_before: None,
        not_after: None,
        sans: Vec::new(),
        parse_error: None,
    };

    let cert_pem = match std::fs::read(cert_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            info.parse_error = Some(format!("Cannot read certificate file: {e}"));
            return Some(info);
        }
    };

    let certs = match rustls_pemfile::certs(&mut std::io::BufReader::new(cert_pem.as_slice()))
        .collect::<std::result::Result<Vec<_>, _>>()
    {
        Ok(certs) if !certs.is_empty() => certs,
        Ok(_) => {
            info.parse_error = Some("No certificate found in PEM file".to_string());
            return Some(info);
        }
        Err(e) => {
            info.parse_error = Some(format!("Invalid certificate PEM: {e}"));
            return Some(info);
        }
    };

    let cert_der = certs[0].as_ref();
    let parsed = parse_x509_certificate(cert_der);
    let (_, cert) = match parsed {
        Ok(v) => v,
        Err(e) => {
            info.parse_error = Some(format!("Failed to parse X.509 certificate: {e}"));
            return Some(info);
        }
    };

    info.subject = Some(cert.subject().to_string());
    info.issuer = Some(cert.issuer().to_string());
    info.serial = Some(cert.raw_serial_as_string());
    info.not_before = Some(cert.validity().not_before.to_string());
    info.not_after = Some(cert.validity().not_after.to_string());

    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for name in &san.value.general_names {
            match name {
                GeneralName::DNSName(dns) => info.sans.push(format!("DNS:{dns}")),
                GeneralName::IPAddress(ip) => {
                    if ip.len() == 4 {
                        info.sans.push(format!("IP:{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]));
                    } else if ip.len() == 16 {
                        let mut groups = Vec::new();
                        for chunk in ip.chunks(2) {
                            if chunk.len() == 2 {
                                groups.push(format!("{:02x}{:02x}", chunk[0], chunk[1]));
                            }
                        }
                        info.sans.push(format!("IP:{}", groups.join(":")));
                    }
                }
                _ => {}
            }
        }
    }

    Some(info)
}

// ── Logging initialisation ────────────────────────────────────────────────────

/// Directory this run's log files are written to.
///
/// The directory comes from `[log] dir` after `config::resolve_paths` has
/// anchored it at the config file's own directory, so it is independent of the
/// process working directory.  The file names themselves carry the config
/// stem, which is what lets several instances share one `logs/` folder;
/// minting them is `log_file`'s job, since it has to do it again on every
/// rotation.
pub(crate) fn make_log_dir(log: &config::LogConfig, config_path: &Path) -> std::path::PathBuf {
    log.dir
        .clone()
        .unwrap_or_else(|| config::base_dir(config_path).join("logs"))
}

pub(crate) fn init_logging(
    log: &config::LogConfig,
    config_path: &Path,
    use_tui: bool,
    gateway: Arc<GatewayState>,
    export: &Result<Option<telemetry::LogExport>>,
) -> Result<()> {
    use tracing_subscriber::{fmt::time::ChronoLocal, Registry};

    let filter = || {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&log.level))
    };
    let timer = || ChronoLocal::new("%Y-%m-%dT%H:%M:%S%.6f%:z".to_string());

    let mut layers: Vec<Box<dyn Layer<Registry> + Send + Sync>> = Vec::new();

    // Ring buffer feeding the TUI and the `attach` observer.  Installed even
    // when no TUI is rendering: a service is exactly the case where the live
    // state is worth observing, and it is bounded at 1000 lines.
    if use_tui || log.ring_buffer {
        layers.push(
            tui::log_layer::TuiLogLayer::new(Arc::clone(&gateway))
                .with_filter(filter())
                .boxed(),
        );
    }

    if log.file {
        let dir = make_log_dir(log, config_path);
        // Opens the first file, and prunes what earlier runs left behind —
        // a service that is never restarted long enough to roll still has to
        // shed its old files.
        let appender = dicom_gateway::log_file::RotatingLogFile::new(
            &dir,
            &config::instance_name(config_path),
            log.max_file_size,
            log.retain_days,
            log.max_files,
        )
        .map_err(|e| anyhow!("Cannot open log file in {}: {}", dir.display(), e))?;
        let (non_blocking, guard) = tracing_appender::non_blocking(appender);
        std::mem::forget(guard);
        layers.push(
            fmt::layer()
                .with_timer(timer())
                .with_thread_ids(true)
                .with_target(true)
                .with_ansi(false)
                .with_writer(non_blocking)
                .with_filter(filter())
                .boxed(),
        );
    }

    // The TUI owns the terminal; writing to stdout underneath it corrupts the
    // alternate screen.
    if !use_tui {
        // With a log file present stdout is a summary view, so it stays at
        // info regardless of the configured file level.
        let stdout_filter = if log.file { EnvFilter::new("info") } else { filter() };
        layers.push(
            fmt::layer()
                .with_timer(timer())
                .with_thread_ids(true)
                .with_target(true)
                .with_filter(stdout_filter)
                .boxed(),
        );
    }

    // A failure is reported by `telemetry::start`.
    if let Ok(Some(export)) = export {
        layers.push(export.layer()?);
    }

    tracing_subscriber::registry().with(layers).init();

    Ok(())
}
