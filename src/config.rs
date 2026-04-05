use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum BackendMode {
    DicomWeb,
    Archive,
}

impl Default for BackendMode {
    fn default() -> Self {
        BackendMode::Archive
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub scp: ScpConfig,
    #[serde(default)]
    pub backend: BackendConfig,
    pub dicomweb: Option<DicomWebConfig>,
    pub archive: Option<ArchiveConfig>,
    #[serde(default)]
    pub log: LogConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScpConfig {
    #[serde(default = "default_ae_title")]
    pub ae_title: String,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_max_pdu")]
    pub max_pdu_length: u32,
    #[serde(default = "default_max_associations")]
    pub max_associations: usize,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct BackendConfig {
    #[serde(default)]
    pub mode: BackendMode,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DicomWebConfig {
    pub base_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ArchiveConfig {
    pub dir: PathBuf,
    #[serde(default = "default_true")]
    pub accept_any_aet: bool,
    #[serde(default)]
    pub allowed_callers: Vec<AllowedCaller>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AllowedCaller {
    pub ip: Option<String>,
    pub aet: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct LogConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    pub file: Option<String>,
}

/// Configuration for the DIMSE SCU backend (outbound connections to a PACS).
#[derive(Debug, Clone, Deserialize)]
pub struct DimseClientConfig {
    pub host: String,
    pub port: u16,
    pub calling_ae_title: String,
    pub called_ae_title: String,
    #[serde(default = "default_max_associations")]
    pub max_connections: usize,
}

fn default_ae_title() -> String { "DICOM-BROKER".to_string() }
fn default_host() -> String { "0.0.0.0".to_string() }
fn default_port() -> u16 { 11112 }
fn default_max_pdu() -> u32 { 65535 }
fn default_max_associations() -> usize { 10 }
fn default_log_level() -> String { "info".to_string() }
fn default_true() -> bool { true }

pub fn load(path: &Path) -> Result<Config> {
    println!("Path {:?}", &path);
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow!("Cannot read config file {}: {}", path.display(), e))?;
    println!("conifg {}", text);
    let config: Config = toml::from_str(&text)
        .map_err(|e| anyhow!("Cannot parse config file {}: {}", path.display(), e))?;
    validate(&config)?;
    Ok(config)
}

pub fn validate(config: &Config) -> Result<()> {
    match config.backend.mode {
        BackendMode::DicomWeb => {
            if config.dicomweb.is_none() {
                return Err(anyhow!(
                    "mode = \"dicomweb\" requires a [dicomweb] section in the config file"
                ));
            }
        }
        BackendMode::Archive => {
            if config.archive.is_none() {
                return Err(anyhow!(
                    "mode = \"archive\" requires an [archive] section in the config file"
                ));
            }
        }
    }
    Ok(())
}
