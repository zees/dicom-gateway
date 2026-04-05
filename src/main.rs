mod config;
mod error;
mod dimse;
mod dicomweb;
mod archive;
mod backend;
#[cfg(windows)]
mod service;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tracing::info;
use tracing_subscriber::{fmt, EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};

// ── CLI definition ────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "dicom-broker",
    about = "DICOM-DIMSE-to-DICOMWeb broker",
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
    // On Windows, if the process was started by the Service Control Manager
    // (i.e. no interactive terminal / no CLI arguments pointing to subcommands),
    // hand control to the service dispatcher.  This blocks until the service
    // stops, then returns true.
    #[cfg(windows)]
    {
        // Only attempt service dispatch when invoked without explicit subcommands
        let has_subcommand = std::env::args().len() > 1
            && !matches!(
                std::env::args().nth(1).as_deref(),
                Some("-c") | Some("--config") | Some("run") | Some("install")
                    | Some("uninstall") | Some("start") | Some("stop")
                    | Some("-h") | Some("--help") | Some("-V") | Some("--version")
            );

        if !has_subcommand {
            if service::try_dispatch() {
                // Was running as a service; SCM dispatch finished.
                return Ok(());
            }
        }
    }

    println!("DICOM Broker - DICOM-DIMSE-to-DICOMWeb bridge");
    println!("=============================================");

    let cli = Cli::parse();
    info!("Loading configuration from: {}", cli.config.display());
    let config = config::load(&cli.config)?;
    info!("Starting logging");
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
                dimse::scp::run(config, stop_rx).await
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


// ── Logging initialisation ────────────────────────────────────────────────────

fn init_logging(log: &config::LogConfig) -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&log.level));

    match &log.file {
        Some(path) => {
            let path = std::path::Path::new(path);
            let dir = path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."));
            let file_name = path.file_name().unwrap_or_else(|| std::ffi::OsStr::new("dicom-broker.log"));
            let appender = tracing_appender::rolling::never(dir, file_name);
            let (non_blocking, guard) = tracing_appender::non_blocking(appender);
            // Leak the guard so the background flusher lives for the whole program.
            std::mem::forget(guard);

            // File layer: respects the configured log level.
            let file_layer = fmt::layer()
                .with_thread_ids(true)
                .with_target(true)
                .with_ansi(false)
                .with_writer(non_blocking)
                .with_filter(filter);

            // Stdout layer: always shows INFO and above so operators see activity.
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
