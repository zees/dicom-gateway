mod app_state;
mod config;
mod error;
mod dimse;
mod dicomweb;
mod archive;
mod backend;
#[cfg(windows)]
mod service;

pub use app_state::AppState;

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use std::{path::PathBuf, sync::Arc};
use tracing::info;
use tracing_subscriber::{fmt, EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};

use backend::Backend;
use config::{BackendMode, FrontendMode};
use dicomweb::client::{qido::QidoClient, stow::StowClient, wado::WadoClient};

// ── CLI definition ────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "dicom-broker",
    about = "DICOM broker — configurable DIMSE/DICOMWeb frontend and backend",
    version
)]
struct Cli {
    /// Path to the configuration file
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run in the foreground (useful for testing and debugging)
    Run,

    /// Install as a Windows service
    #[cfg(windows)]
    Install,

    /// Remove the Windows service
    #[cfg(windows)]
    Uninstall,

    /// Start the Windows service via SCM
    #[cfg(windows)]
    Start,

    /// Stop the Windows service via SCM
    #[cfg(windows)]
    Stop,
}

// ── Entry point ───────────────────────────────────────────────────────────────

fn main() -> Result<()> {
    #[cfg(windows)]
    {
        let has_subcommand = std::env::args().len() > 1
            && !matches!(
                std::env::args().nth(1).as_deref(),
                Some("-c") | Some("--config") | Some("run") | Some("install")
                    | Some("uninstall") | Some("start") | Some("stop")
                    | Some("-h") | Some("--help") | Some("-V") | Some("--version")
            );

        if !has_subcommand {
            if service::try_dispatch() {
                return Ok(());
            }
        }
    }

    println!("DICOM Broker");
    println!("============");

    let cli = Cli::parse();
    let config = config::load(&cli.config)?;
    init_logging(&config.log)?;

    match cli.command.unwrap_or(Command::Run) {
        Command::Run => {
            info!(version = env!("CARGO_PKG_VERSION"), "Starting DICOM Broker");
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async {
                let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
                tokio::spawn(async move {
                    #[cfg(unix)]
                    {
                        use tokio::signal::unix::{signal, SignalKind};
                        let mut sigterm = signal(SignalKind::terminate())
                            .expect("Failed to register SIGTERM handler");
                        tokio::select! {
                            _ = tokio::signal::ctrl_c() => {}
                            _ = sigterm.recv() => {}
                        }
                    }
                    #[cfg(windows)]
                    tokio::signal::ctrl_c()
                        .await
                        .expect("Failed to register Ctrl-C handler");
                    info!("Shutdown signal received");
                    stop_tx.send(true).ok();
                });
                run_frontend(config, stop_rx).await
            })
        }

        #[cfg(windows)]
        Command::Install => service::install(cli.config.to_str().unwrap_or("config.toml")),
        #[cfg(windows)]
        Command::Uninstall => service::uninstall(),
        #[cfg(windows)]
        Command::Start => service::start(),
        #[cfg(windows)]
        Command::Stop => service::stop(),
    }
}

pub async fn run_frontend(
    config: config::Config,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    match config.frontend.mode {
        FrontendMode::Dimse => {
            let backend = Arc::new(build_scp_backend(&config)?);
            info!("Frontend: DIMSE SCP");
            dimse::scp::run(config, backend, stop_rx).await
        }
        FrontendMode::DicomWeb => {
            let fe_cfg = config.frontend.dicomweb.as_ref()
                .ok_or_else(|| anyhow!("[frontend.dicomweb] section missing"))?;
            let backend = match config.backend.mode {
                BackendMode::Dimse => {
                    let dimse_cfg = config.dimse_client.clone()
                        .ok_or_else(|| anyhow!("[dimse_client] section missing"))?;
                    let max_conn = dimse_cfg.max_connections;
                    info!(host = %dimse_cfg.host, port = dimse_cfg.port, "Backend: DIMSE SCU");
                    Backend::Dimse {
                        config: Arc::new(dimse_cfg),
                        semaphore: Arc::new(tokio::sync::Semaphore::new(max_conn)),
                    }
                }
                BackendMode::Archive => {
                    let arc_cfg = config.archive.as_ref()
                        .ok_or_else(|| anyhow!("[archive] section missing"))?;
                    info!(dir = %arc_cfg.dir.display(), "Backend: local archive");
                    let dir = arc_cfg.dir.clone();
                    let store = tokio::task::block_in_place(|| {
                        crate::archive::store::ArchiveStore::open(dir)
                    })?;
                    Backend::LocalArchive(Arc::new(store))
                }
                BackendMode::DicomWeb => {
                    return Err(anyhow!("backend.mode = \"dicomweb\" is not supported with the DICOMWeb HTTP frontend"));
                }
            };
            info!(addr = %fe_cfg.bind_addr, "Frontend: DICOMWeb HTTP server");
            let state = Arc::new(AppState::new(backend));
            dicomweb::server::run(fe_cfg, &config.frontend, state, stop_rx).await
        }
        FrontendMode::Both => {
            // Open one ArchiveStore and share it between both frontends.
            let arc_cfg = config.archive.as_ref()
                .ok_or_else(|| anyhow!("[archive] section missing"))?;
            let store = Arc::new(tokio::task::block_in_place(|| {
                crate::archive::store::ArchiveStore::open(arc_cfg.dir.clone())
            })?);
            info!(dir = %arc_cfg.dir.display(), "Backend: local archive (shared)");

            let scp_backend = Arc::new(Backend::LocalArchive(Arc::clone(&store)));
            let http_state = Arc::new(AppState::new(Backend::LocalArchive(Arc::clone(&store))));

            let fe_cfg = config.frontend.dicomweb.clone()
                .ok_or_else(|| anyhow!("[frontend.dicomweb] section missing"))?;
            let frontend_cfg = config.frontend.clone();

            info!(
                scp = format!("{}:{}", config.scp.host, config.scp.port),
                http = %fe_cfg.bind_addr,
                "Frontend: DIMSE SCP + DICOMWeb HTTP"
            );

            tokio::try_join!(
                dimse::scp::run(config, scp_backend, stop_rx.clone()),
                dicomweb::server::run(&fe_cfg, &frontend_cfg, http_state, stop_rx),
            ).map(|_| ())
        }
    }
}

/// Build the backend for the DIMSE SCP frontend from config.
fn build_scp_backend(config: &config::Config) -> Result<Backend> {
    match config.backend.mode {
        BackendMode::DicomWeb => {
            let dw = config.dicomweb.as_ref()
                .ok_or_else(|| anyhow!("[dicomweb] section missing"))?;
            info!("Backend: DICOMWeb — {}", dw.base_url);
            Ok(Backend::DicomWeb {
                qido: Arc::new(QidoClient::new(dw)),
                wado: Arc::new(WadoClient::new(dw)),
                stow: Arc::new(StowClient::new(dw)),
            })
        }
        BackendMode::Dimse => {
            Err(anyhow!("backend.mode = \"dimse\" is not supported with the DIMSE SCP frontend"))
        }
        BackendMode::Archive => {
            let arc_cfg = config.archive.as_ref()
                .ok_or_else(|| anyhow!("[archive] section missing"))?;
            info!(dir = %arc_cfg.dir.display(), "Backend: local archive");
            let store = tokio::task::block_in_place(|| {
                crate::archive::store::ArchiveStore::open(arc_cfg.dir.clone())
            })?;
            Ok(Backend::LocalArchive(Arc::new(store)))
        }
    }
}

// ── Logging initialisation ────────────────────────────────────────────────────

fn init_logging(log: &config::LogConfig) -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&log.level));

    match &log.file {
        Some(path) => {
            let path = std::path::Path::new(path);
            let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
            let file_name = path.file_name().unwrap_or_else(|| std::ffi::OsStr::new("dicom-broker.log"));
            let appender = tracing_appender::rolling::never(dir, file_name);
            let (non_blocking, guard) = tracing_appender::non_blocking(appender);
            std::mem::forget(guard);

            let file_layer = fmt::layer()
                .with_thread_ids(true)
                .with_target(true)
                .with_ansi(false)
                .with_writer(non_blocking)
                .with_filter(filter);

            let stdout_layer = fmt::layer()
                .with_thread_ids(true)
                .with_target(true)
                .with_filter(EnvFilter::new("info"));

            tracing_subscriber::registry()
                .with(file_layer)
                .with(stdout_layer)
                .init();
        }
        None => {
            fmt()
                .with_env_filter(filter)
                .with_thread_ids(true)
                .with_target(true)
                .init();
        }
    }

    Ok(())
}
