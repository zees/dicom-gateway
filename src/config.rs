use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub scp: ScpConfig,
    pub dicomweb: DicomWebConfig,
    #[serde(default)]
    pub log: LogConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScpConfig {
    /// AE title advertised by this broker
    #[serde(default = "default_ae_title")]
    pub ae_title: String,
    /// Bind address
    #[serde(default = "default_host")]
    pub host: String,
    /// DICOM listen port
    #[serde(default = "default_port")]
    pub port: u16,
    /// Maximum PDU length in bytes
    #[serde(default = "default_max_pdu")]
    pub max_pdu_length: u32,
    /// Maximum number of concurrent DICOM associations
    #[serde(default = "default_max_associations")]
    pub max_associations: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DicomWebConfig {
    /// DICOMWeb base URL, e.g. "http://host:8080/dicomweb"
    pub base_url: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct LogConfig {
    /// Minimum log level (trace/debug/info/warn/error)
    #[serde(default = "default_log_level")]
    pub level: String,
    /// Optional log file path; logs to stdout when absent
    pub file: Option<String>,
}

fn default_ae_title() -> String {
    "DICOM-BROKER".to_string()
}
fn default_host() -> String {
    "0.0.0.0".to_string()
}
fn default_port() -> u16 {
    11112
}
fn default_max_pdu() -> u32 {
    65535
}
fn default_max_associations() -> usize {
    10
}
fn default_log_level() -> String {
    "info".to_string()
}

pub fn load(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Cannot read config file: {}", path.display()))?;
    let config: Config = toml::from_str(&text)
        .with_context(|| format!("Cannot parse config file: {}", path.display()))?;
    Ok(config)
}
