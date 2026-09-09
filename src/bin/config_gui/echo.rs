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
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use dicom_gateway::backend::tls;
use super::models::{DimseClientEdit, DicomWebBackendEdit};
use super::utils::{normalize_dicomweb_endpoint, compose_dicomweb_base_url};

pub(super) fn dimse_echo_from_edit(dc: &DimseClientEdit) -> std::result::Result<(), String> {
    let host = dc.host.trim();
    if host.is_empty() {
        return Err("DIMSE host is required".to_string());
    }
    let port: u16 = dc
        .port
        .trim()
        .parse()
        .map_err(|_| "Invalid DIMSE port".to_string())?;
    let calling = dc.calling_aet.trim();
    let called = dc.called_aet.trim();
    if calling.is_empty() || called.is_empty() {
        return Err("Calling/Called AE titles are required".to_string());
    }

    let addr = format!("{}:{}", host, port);
    let mut options = dicom_ul::ClientAssociationOptions::new()
        .calling_ae_title(calling)
        .called_ae_title(called)
        .connection_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .with_presentation_context("1.2.840.10008.1.1", vec!["1.2.840.10008.1.2", "1.2.840.10008.1.2.1"]);

    // Present the configured token, so the Echo button can actually verify it
    // against a PACS that requires one.
    if !dc.auth_token.trim().is_empty() {
        options = options.jwt(dc.auth_token.trim());
    }

    if dc.use_tls {
        let tls = build_gui_dimse_tls(dc)?;
        let server_name = if dc.tls_server_name.trim().is_empty() {
            host
        } else {
            dc.tls_server_name.trim()
        };
        options = options
            .tls_config(tls)
            .server_name(server_name);
        let mut assoc = options
            .establish_tls(addr)
            .map_err(|e| format!("Failed to establish DIMSE-TLS association: {e}"))?;
        execute_dimse_cecho(&mut assoc)?;
        assoc
            .release()
            .map_err(|e| format!("Failed to release DIMSE association: {e}"))?;
        return Ok(());
    }

    let mut assoc = options
        .establish(addr)
        .map_err(|e| format!("Failed to establish DIMSE association: {e}"))?;
    execute_dimse_cecho(&mut assoc)?;
    assoc
        .release()
        .map_err(|e| format!("Failed to release DIMSE association: {e}"))?;
    Ok(())
}

fn execute_dimse_cecho<S>(assoc: &mut dicom_ul::ClientAssociation<S>) -> std::result::Result<(), String>
where
    S: std::io::Read + std::io::Write + dicom_ul::association::CloseSocket,
{
    let pc_id = assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == "1.2.840.10008.1.1")
        .map(|pc| pc.id)
        .ok_or_else(|| "No accepted verification presentation context".to_string())?;

    let cmd = build_cecho_rq_command(1);
    assoc
        .send(&dicom_ul::pdu::Pdu::PData {
            data: vec![dicom_ul::pdu::PDataValue {
                presentation_context_id: pc_id,
                value_type: dicom_ul::pdu::PDataValueType::Command,
                is_last: true,
                data: cmd,
            }],
        })
        .map_err(|e| format!("Failed to send C-ECHO-RQ: {e}"))?;

    let mut rsp_cmd = Vec::new();
    loop {
        match assoc
            .receive()
            .map_err(|e| format!("Failed to receive C-ECHO response: {e}"))?
        {
            dicom_ul::pdu::Pdu::PData { data } => {
                for item in data {
                    if item.value_type == dicom_ul::pdu::PDataValueType::Command {
                        rsp_cmd.extend_from_slice(&item.data);
                        if item.is_last {
                            let status = parse_dimse_status(&rsp_cmd)?;
                            if status != 0x0000 {
                                return Err(format!("C-ECHO failed with status 0x{status:04X}"));
                            }
                            return Ok(());
                        }
                    }
                }
            }
            _ => return Err("Unexpected PDU while waiting for C-ECHO-RSP".to_string()),
        }
    }
}

fn build_cecho_rq_command(msg_id: u16) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    tail.extend(encode_ui_elem(0x0000, 0x0002, "1.2.840.10008.1.1"));
    tail.extend(encode_us_elem(0x0000, 0x0100, 0x0030));
    tail.extend(encode_us_elem(0x0000, 0x0110, msg_id));
    tail.extend(encode_us_elem(0x0000, 0x0800, 0x0101));

    let mut buf = encode_ul_elem(0x0000, 0x0000, tail.len() as u32);
    buf.extend(tail);
    buf
}

fn parse_dimse_status(data: &[u8]) -> std::result::Result<u16, String> {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let group = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let element = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        let len = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]) as usize;
        pos += 8;
        if pos + len > data.len() {
            return Err("Malformed DIMSE command response".to_string());
        }
        if group == 0x0000 && element == 0x0900 && len >= 2 {
            return Ok(u16::from_le_bytes([data[pos], data[pos + 1]]));
        }
        pos += len;
    }
    Err("C-ECHO response did not contain Status (0000,0900)".to_string())
}

fn encode_us_elem(group: u16, element: u16, value: u16) -> Vec<u8> {
    let mut buf = Vec::with_capacity(10);
    buf.extend_from_slice(&group.to_le_bytes());
    buf.extend_from_slice(&element.to_le_bytes());
    buf.extend_from_slice(&2u32.to_le_bytes());
    buf.extend_from_slice(&value.to_le_bytes());
    buf
}

fn encode_ul_elem(group: u16, element: u16, value: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(12);
    buf.extend_from_slice(&group.to_le_bytes());
    buf.extend_from_slice(&element.to_le_bytes());
    buf.extend_from_slice(&4u32.to_le_bytes());
    buf.extend_from_slice(&value.to_le_bytes());
    buf
}

fn encode_ui_elem(group: u16, element: u16, value: &str) -> Vec<u8> {
    let mut bytes = value.as_bytes().to_vec();
    if !bytes.len().is_multiple_of(2) {
        bytes.push(0);
    }
    let mut buf = Vec::with_capacity(8 + bytes.len());
    buf.extend_from_slice(&group.to_le_bytes());
    buf.extend_from_slice(&element.to_le_bytes());
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(&bytes);
    buf
}

fn build_gui_dimse_tls(dc: &DimseClientEdit) -> std::result::Result<Arc<rustls::ClientConfig>, String> {
    // Match the runtime DIMSE-TLS path: pinning verifier, TLS 1.3 only.
    let ca = dc.tls_ca_cert.trim();
    let client_cert = dc.tls_client_cert.trim();
    let client_key = dc.tls_client_key.trim();

    let buf: [&Path; 1];
    let ca_certs: &[&Path] = if ca.is_empty() {
        &[]
    } else {
        buf = [Path::new(ca)];
        &buf
    };
    let client_cert_path = (!client_cert.is_empty()).then(|| Path::new(client_cert));
    let client_key_path = (!client_key.is_empty()).then(|| Path::new(client_key));

    let config = tls::build_pinned_rustls_client_config(
        ca_certs,
        client_cert_path,
        client_key_path,
        &[&rustls::version::TLS13],
    )
    .map_err(|e| format!("Failed to build DIMSE-TLS config: {e}"))?;

    Ok(Arc::new(config))
}

pub(super) fn dicomweb_echo_from_edit(
    dw: &DicomWebBackendEdit,
) -> std::result::Result<(String, String, &'static str), String> {
    let endpoint = normalize_dicomweb_endpoint(dw)?;
    if endpoint.is_empty() {
        return Err("DICOMWeb endpoint is required".to_string());
    }
    let base = compose_dicomweb_base_url(&endpoint, &dw.path);

    let client = build_gui_dicomweb_client(dw)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Cannot create async runtime: {e}"))?;

    // Present the configured token, so the Echo button can actually verify it
    // against a backend that requires one.
    let token = dw.auth_token.trim().to_string();
    let bearer = move |req: reqwest::RequestBuilder| {
        if token.is_empty() {
            req
        } else {
            req.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        }
    };

    rt.block_on(async {
        // OPTIONS on the base URL: the DICOMweb capabilities probe (PS3.18 §8.9).
        // Some archives implement this but expose neither /health nor HEAD.
        let options_status = match bearer(
            client
                .request(reqwest::Method::OPTIONS, &base)
                .header("Accept", "application/dicom+json"),
        )
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                return Ok((base.clone(), resp.status().to_string(), "OPTIONS"));
            }
            Ok(resp) => resp.status().to_string(),
            Err(e) => format!("request failed ({e})"),
        };

        let health_url = format!("{}/health", endpoint);
        let health_resp = bearer(client.get(&health_url))
            .send()
            .await
            .map_err(|e| format!("DICOMWeb /health request failed: {e}"))?;

        if health_resp.status().is_success() {
            return Ok((health_url, health_resp.status().to_string(), "GET /health"));
        }

        let head_resp = bearer(client.head(&base))
            .send()
            .await
            .map_err(|e| format!("DICOMWeb HEAD request failed: {e}"))?;

        if !head_resp.status().is_success() {
            return Err(format!(
                "DICOMWeb echo failed: OPTIONS status={}, /health status={}, HEAD status={}",
                options_status,
                health_resp.status(),
                head_resp.status()
            ));
        }

        Ok((base.to_string(), head_resp.status().to_string(), "HEAD"))
    })
}

fn build_gui_dicomweb_client(dw: &DicomWebBackendEdit) -> std::result::Result<reqwest::Client, String> {
    let mut builder = reqwest::ClientBuilder::new()
        .timeout(Duration::from_secs(15));

    if dw.use_tls {
        builder = builder.https_only(true);

        let ca = dw.tls_ca_cert.trim();
        let client_cert = dw.tls_client_cert.trim();
        let client_key = dw.tls_client_key.trim();

        let buf: [&Path; 1];
        let ca_certs: &[&Path] = if ca.is_empty() {
            &[]
        } else {
            buf = [Path::new(ca)];
            &buf
        };
        let client_cert_path = (!client_cert.is_empty()).then(|| Path::new(client_cert));
        let client_key_path = (!client_key.is_empty()).then(|| Path::new(client_key));

        let tls_config = tls::build_pinned_rustls_client_config(
            ca_certs,
            client_cert_path,
            client_key_path,
            &[&rustls::version::TLS13, &rustls::version::TLS12],
        )
        .map_err(|e| format!("Failed to build DICOMWeb TLS config: {e}"))?;
        builder = builder.use_preconfigured_tls(tls_config);
    }

    if dw.use_tls && !dw.tls_server_name.trim().is_empty() {
        // reqwest does not currently expose explicit SNI override in ClientBuilder.
    }

    builder
        .build()
        .map_err(|e| format!("Failed to build DICOMWeb client: {e}"))
}

pub(super) fn fhir_echo_from_url(
    base_url: &str,
    ca_cert: &str,
) -> std::result::Result<(), String> {
    let base_url = base_url.trim().trim_end_matches('/');
    if base_url.is_empty() {
        return Err("FHIR endpoint is required".to_string());
    }

    let client = build_gui_fhir_client(ca_cert)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Cannot create async runtime: {e}"))?;

    rt.block_on(async {
        let metadata_url = format!("{base_url}/metadata");
        match client.get(&metadata_url).send().await {
            Ok(r) if r.status().is_success() || r.status().as_u16() == 401 => return Ok(()),
            Ok(_) | Err(_) => {}
        }

        let head_resp = client
            .head(base_url)
            .send()
            .await
            .map_err(|e| format!("FHIR HEAD request failed: {e}"))?;

        if head_resp.status().is_success() || head_resp.status().as_u16() == 401 {
            Ok(())
        } else {
            Err(format!("FHIR endpoint returned {}", head_resp.status()))
        }
    })
}

pub(super) fn fhir_oauth_echo_from_url(
    token_endpoint: &str,
    ca_cert: &str,
) -> std::result::Result<(), String> {
    let url = token_endpoint.trim();
    if url.is_empty() {
        return Err("OAuth token endpoint is required".to_string());
    }

    let client = build_gui_fhir_client(ca_cert)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Cannot create async runtime: {e}"))?;

    rt.block_on(async {
        let resp = client
            .head(url)
            .send()
            .await
            .map_err(|e| format!("OAuth endpoint HEAD request failed: {e}"))?;
        if resp.status().is_success()
            || resp.status().as_u16() == 400
            || resp.status().as_u16() == 401
            || resp.status().as_u16() == 405
        {
            Ok(())
        } else {
            Err(format!("OAuth endpoint returned {}", resp.status()))
        }
    })
}

fn build_gui_fhir_client(ca_cert: &str) -> std::result::Result<reqwest::Client, String> {
    let ca = ca_cert.trim();
    let buf: [&Path; 1];
    let ca_certs: &[&Path] = if ca.is_empty() {
        &[]
    } else {
        buf = [Path::new(ca)];
        &buf
    };
    let tls_config = tls::build_pinned_rustls_client_config(
        ca_certs,
        None,
        None,
        &[&rustls::version::TLS13, &rustls::version::TLS12],
    )
    .map_err(|e| format!("Failed to build FHIR TLS config: {e}"))?;
    reqwest::ClientBuilder::new()
        .timeout(Duration::from_secs(15))
        .use_preconfigured_tls(tls_config)
        .build()
        .map_err(|e| format!("Failed to build FHIR client: {e}"))
}
