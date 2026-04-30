use anyhow::{anyhow, Result};

use crate::backend::tls::{self, OutboundTlsPaths};
use crate::config::DicomWebConfig;

pub struct DicomWebEchoResult {
    pub endpoint: String,
    pub status: reqwest::StatusCode,
    pub used_fallback_head: bool,
}

pub async fn echo_dicomweb(cfg: &DicomWebConfig) -> Result<DicomWebEchoResult> {
    let client = tls::build_reqwest_client(OutboundTlsPaths {
        ca_cert: cfg.tls_ca_cert.as_deref(),
        client_cert: cfg.tls_client_cert.as_deref(),
        client_key: cfg.tls_client_key.as_deref(),
    })?;

    let base = cfg.base_url.trim_end_matches('/');
    let health_url = format!("{}/health", base);

    let health_resp = client
        .get(&health_url)
        .send()
        .await
        .map_err(|e| anyhow!("DICOMWeb /health request failed: {}", e))?;

    if health_resp.status().is_success() {
        return Ok(DicomWebEchoResult {
            endpoint: health_url,
            status: health_resp.status(),
            used_fallback_head: false,
        });
    }

    let head_url = base.to_string();
    let head_resp = client
        .head(&head_url)
        .send()
        .await
        .map_err(|e| anyhow!("DICOMWeb HEAD request failed: {}", e))?;

    if !head_resp.status().is_success() {
        return Err(anyhow!(
            "DICOMWeb echo failed: /health returned {}, HEAD returned {}",
            health_resp.status(),
            head_resp.status()
        ));
    }

    Ok(DicomWebEchoResult {
        endpoint: head_url,
        status: head_resp.status(),
        used_fallback_head: true,
    })
}
