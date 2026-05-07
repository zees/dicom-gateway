/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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
//! DICOMWeb server (HTTP frontend): axum router and run loop.

pub mod auth;
pub mod http;
pub mod qido;
pub mod send;
pub mod stow;
pub mod wado;

use std::{io::BufReader, net::SocketAddr, sync::{Arc, atomic::{AtomicBool, Ordering}}};

use anyhow::{Context, Result};
use axum::{extract::State, middleware, response::Response, routing::{get, options, post}, Router};
use axum_server::tls_rustls::RustlsConfig;
use tokio::sync::watch;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};

use crate::{app_state::AppState, config::{DicomWebFrontendConfig, FrontendConfig}};

#[derive(Clone)]
struct InFlightHttpRequest {
    inner: Arc<InFlightHttpRequestInner>,
}

struct InFlightHttpRequestInner {
    broker: Arc<crate::tui::BrokerState>,
    finished: AtomicBool,
}

impl Drop for InFlightHttpRequest {
    fn drop(&mut self) {
        if !self.inner.finished.swap(true, Ordering::AcqRel) {
            self.inner.broker.dec_http();
        }
    }
}

async fn track_http_request(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    state.broker.inc_http();
    let mut response = next.run(request).await;
    response.extensions_mut().insert(InFlightHttpRequest {
        inner: Arc::new(InFlightHttpRequestInner {
            broker: Arc::clone(&state.broker),
            finished: AtomicBool::new(false),
        }),
    });
    response
}

fn normalize_mount_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/dicomweb".to_string();
    }

    let mut normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };

    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }

    normalized
}

pub fn build_router(state: Arc<AppState>, mount_path: &str) -> Router {
    let mount_path = normalize_mount_path(mount_path);

    let dicomweb_routes = Router::new()
        // ── Capabilities (PS3.18 §8.9) ───────────────────────────────────────
        .route("/", options(http::handlers::options_service_root))
        // ── QIDO-RS (PS3.18 §6.7) / STOW-RS (PS3.18 §6.6) ──────────────────
        .route("/studies",
            get(qido::handlers::search_studies)
            .post(stow::handlers::store_instances)
            .options(http::handlers::options_studies))
        .route("/studies/{study_uid}/series",
            get(qido::handlers::search_series)
            .options(http::handlers::options_series))
        .route("/studies/{study_uid}/series/{series_uid}/instances",
            get(qido::handlers::search_instances)
            .options(http::handlers::options_instances))
        // ── WADO-RS (PS3.18 §6.5) ────────────────────────────────────────────
        .route("/studies/{study_uid}",
            get(wado::handlers::retrieve_study)
            .options(http::handlers::options_study))
        .route("/studies/{study_uid}/series/{series_uid}",
            get(wado::handlers::retrieve_series)
            .options(http::handlers::options_series_uid))
        .route("/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}",
            get(wado::handlers::retrieve_instance)
            .options(http::handlers::options_instance_uid))
        // ── SEND-RS (Supplement 248) ──────────────────────────────────────────
        .route("/studies/send-requests/{tx_uid}",
            post(send::handlers::send_studies)
            .get(send::handlers::check_send_studies)
            .options(http::handlers::options_send_requests))
        .route("/studies/{study_uid}/series/send-requests/{tx_uid}",
            post(send::handlers::send_series_in_study)
            .get(send::handlers::check_send_series_in_study)
            .options(http::handlers::options_send_requests))
        .route("/studies/{study_uid}/series/{series_uid}/instances/send-requests/{tx_uid}",
            post(send::handlers::send_instances_in_series)
            .get(send::handlers::check_send_instances_in_series)
            .options(http::handlers::options_send_requests))
        // ── Health ────────────────────────────────────────────────────────────
        .route("/health", get(http::handlers::get_health));

    let dicomweb_routes = dicomweb_routes
        .layer(middleware::from_fn_with_state(Arc::clone(&state), auth::require_auth));

    Router::new()
        .route("/health", get(http::handlers::get_health))
        .nest(&mount_path, dicomweb_routes)
        .layer(middleware::from_fn_with_state(Arc::clone(&state), track_http_request))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

pub async fn run(
    fe_cfg: &DicomWebFrontendConfig,
    frontend: &FrontendConfig,
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    AppState::start_cleanup_task(&state);
    let router = build_router(state, &fe_cfg.path);
    let addr: std::net::SocketAddr = fe_cfg.bind_addr.parse()
        .with_context(|| format!("Invalid bind address: {}", fe_cfg.bind_addr))?;

    if frontend.dicomweb_tls_enabled() {
        match (&frontend.tls_cert, &frontend.tls_key) {
            (Some(cert), Some(key)) => {
                let tls = RustlsConfig::from_config(Arc::new(build_https_tls_config(
                    cert,
                    key,
                    frontend.tls_protocol_versions(),
                )?));
                info!(addr = %addr, "DICOMWeb server listening (HTTPS)");
                let handle = axum_server::Handle::new();
                let shutdown_handle = handle.clone();
                tokio::spawn(async move {
                    loop {
                        if shutdown.changed().await.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                    info!("DICOMWeb server shutting down");
                    shutdown_handle.graceful_shutdown(None);
                });
                axum_server::bind_rustls(addr, tls)
                    .handle(handle)
                    .serve(router.into_make_service_with_connect_info::<SocketAddr>())
                    .await?;
            }
            _ => {
                warn!(
                    addr = %addr,
                    "DICOMWeb frontend TLS enabled but frontend.tls_cert/frontend.tls_key are missing; falling back to HTTP"
                );
                info!(addr = %addr, "DICOMWeb server listening (HTTP)");
                let listener = tokio::net::TcpListener::bind(addr).await?;
                axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        loop {
                            if shutdown.changed().await.is_err() || *shutdown.borrow() {
                                break;
                            }
                        }
                        info!("DICOMWeb server shutting down");
                    })
                    .await?;
            }
        }
    } else {
        info!(addr = %addr, "DICOMWeb server listening (HTTP)");
        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                loop {
                    if shutdown.changed().await.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                info!("DICOMWeb server shutting down");
            })
            .await?;
    }

    info!("DICOMWeb server stopped");
    Ok(())
}

fn build_https_tls_config(
    cert_path: &std::path::Path,
    key_path: &std::path::Path,
    protocol_versions: &'static [&'static rustls::SupportedProtocolVersion],
) -> Result<rustls::ServerConfig> {
    let cert_pem = std::fs::read(cert_path)
        .with_context(|| format!("Cannot read TLS certificate {}", cert_path.display()))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut BufReader::new(cert_pem.as_slice()))
        .collect::<std::result::Result<_, _>>()
        .with_context(|| "Invalid TLS certificate")?;

    let key_pem = std::fs::read(key_path)
        .with_context(|| format!("Cannot read TLS private key {}", key_path.display()))?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_pem.as_slice()))
        .context("Cannot parse TLS private key")?
        .ok_or_else(|| anyhow::anyhow!("No private key found in {}", key_path.display()))?;

    rustls::ServerConfig::builder_with_protocol_versions(protocol_versions)
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("Invalid TLS certificate or key")
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use dicom_object::InMemDicomObject;
    use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;

    use crate::app_state::AppState;
    use crate::backend::{Backend, InstanceData};
    use crate::tui::state::{BrokerConfig, BrokerState};

    use super::build_router;

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";
    const IMPLICIT_VR_LE: &str = "1.2.840.10008.1.2";

    async fn start_test_server(
        echo_ok: bool,
        find_result: Vec<InMemDicomObject>,
        retrieve_result: Vec<InstanceData>,
    ) -> (String, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<InstanceData>>>) {
        let store_calls: Arc<Mutex<Vec<InstanceData>>> = Arc::new(Mutex::new(Vec::new()));
        let backend = Backend::Test {
            echo_ok,
            find_result: Arc::new(Mutex::new(find_result)),
            find_fail: false,
            retrieve_result: Arc::new(Mutex::new(retrieve_result)),
            store_calls: Arc::clone(&store_calls),
        };
        let broker = BrokerState::new(BrokerConfig {
            config_name: "test".to_string(),
            dimse_scp: None,
            dicomweb_frontend: None,
            dicomweb_frontend_path: None,
            dimse_tls: false,
            dicomweb_tls: false,
            frontend_tls_cert: None,
            dimse_scu: None,
            dicomweb_backend: None,
            archive: None,
            auth_enabled: false,
        });
        let state = Arc::new(AppState::new(backend, broker, None, 3600));
        let router = build_router(state, "/dicomweb");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let handle = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        (base_url, handle, store_calls)
    }

    fn client() -> reqwest::Client {
        reqwest::Client::new()
    }

    fn empty_dataset_bytes() -> Vec<u8> {
        let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
        let mut bytes = Vec::new();
        InMemDicomObject::new_empty()
            .write_dataset_with_ts(&mut bytes, &ts)
            .unwrap();
        bytes
    }

    // ── Health ───────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn health_ok_when_backend_healthy() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client().get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        handle.abort();
    }

    #[tokio::test]
    async fn health_service_unavailable_when_backend_failing() {
        let (base, handle, _) = start_test_server(false, vec![], vec![]).await;
        let resp = client().get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 503);
        handle.abort();
    }

    // ── QIDO ─────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn qido_studies_returns_json_array_with_results() {
        let (base, handle, _) = start_test_server(
            true,
            vec![InMemDicomObject::new_empty(), InMemDicomObject::new_empty()],
            vec![],
        )
        .await;
        let resp = client()
            .get(format!("{base}/dicomweb/studies"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body.as_array().unwrap().len(), 2);
        handle.abort();
    }

    #[tokio::test]
    async fn qido_studies_empty_backend_returns_empty_array() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .get(format!("{base}/dicomweb/studies"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert!(body.as_array().unwrap().is_empty());
        handle.abort();
    }

    #[tokio::test]
    async fn qido_series_endpoint_returns_results() {
        let (base, handle, _) =
            start_test_server(true, vec![InMemDicomObject::new_empty()], vec![]).await;
        let resp = client()
            .get(format!("{base}/dicomweb/studies/1.2.3/series"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body.as_array().unwrap().len(), 1);
        handle.abort();
    }

    #[tokio::test]
    async fn qido_instances_endpoint_returns_results() {
        let (base, handle, _) =
            start_test_server(true, vec![InMemDicomObject::new_empty()], vec![]).await;
        let resp = client()
            .get(format!("{base}/dicomweb/studies/1.2.3/series/1.2.3.4/instances"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body.as_array().unwrap().len(), 1);
        handle.abort();
    }

    // ── WADO ─────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn wado_retrieve_study_empty_returns_no_content() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .get(format!("{base}/dicomweb/studies/1.2.3"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 204);
        handle.abort();
    }

    #[tokio::test]
    async fn wado_retrieve_instance_returns_multipart_response() {
        let instances = vec![InstanceData {
            sop_class_uid: CT_STORAGE.to_string(),
            sop_instance_uid: "1.2.3.4.5".to_string(),
            transfer_syntax: IMPLICIT_VR_LE.to_string(),
            bytes: empty_dataset_bytes(),
        }];
        let (base, handle, _) = start_test_server(true, vec![], instances).await;
        let resp = client()
            .get(format!(
                "{base}/dicomweb/studies/1.2.3/series/1.2.3.4/instances/1.2.3.4.5"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let ct = resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(ct.contains("multipart/related"), "expected multipart/related, got: {ct}");
        handle.abort();
    }

    // ── OPTIONS / Capabilities ────────────────────────────────────────────────────

    #[tokio::test]
    async fn options_service_root_returns_200_with_allow_header() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .request(reqwest::Method::OPTIONS, format!("{base}/dicomweb"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let allow = resp.headers().get("allow").and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(allow.contains("GET") && allow.contains("OPTIONS"), "bad Allow: {allow}");
        handle.abort();
    }

    #[tokio::test]
    async fn options_service_root_with_accept_returns_capabilities_body() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .request(reqwest::Method::OPTIONS, format!("{base}/dicomweb"))
            .header("Accept", "application/dicom+json")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert!(body.get("studies").is_some(), "Capabilities body must have 'studies' key");
        handle.abort();
    }

    #[tokio::test]
    async fn options_studies_allows_get_post_options() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .request(reqwest::Method::OPTIONS, format!("{base}/dicomweb/studies"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let allow = resp.headers().get("allow").and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(
            allow.contains("GET") && allow.contains("POST") && allow.contains("OPTIONS"),
            "bad Allow: {allow}"
        );
        handle.abort();
    }

    #[tokio::test]
    async fn options_study_uid_allows_get_options_only() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .request(reqwest::Method::OPTIONS, format!("{base}/dicomweb/studies/1.2.3"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let allow = resp.headers().get("allow").and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(allow.contains("GET") && allow.contains("OPTIONS"), "bad Allow: {allow}");
        assert!(!allow.contains("POST"), "POST must not appear for /{{uid}}: {allow}");
        handle.abort();
    }

    #[tokio::test]
    async fn options_send_requests_returns_get_post_options() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        for url in [
            format!("{base}/dicomweb/studies/send-requests/1.2.3.tx.0"),
            format!("{base}/dicomweb/studies/1.2.3/series/send-requests/1.2.3.tx.0"),
            format!("{base}/dicomweb/studies/1.2.3/series/1.2.4/instances/send-requests/1.2.3.tx.0"),
        ] {
            let resp = client()
                .request(reqwest::Method::OPTIONS, &url)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 200, "url={url}");
            let allow = resp.headers().get("allow").and_then(|v| v.to_str().ok()).unwrap_or("");
            assert!(
                allow.contains("GET") && allow.contains("POST") && allow.contains("OPTIONS"),
                "bad Allow for {url}: {allow}"
            );
        }
        handle.abort();
    }

    #[tokio::test]
    async fn options_send_requests_with_accept_returns_capabilities_body() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .request(
                reqwest::Method::OPTIONS,
                format!("{base}/dicomweb/studies/send-requests/1.2.3.tx.0"),
            )
            .header("Accept", "application/dicom+json")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        let send_rs = body
            .get("studies")
            .and_then(|s| s.get("SEND-RS"));
        assert!(send_rs.is_some(), "SEND-RS missing from capabilities body: {body}");
        handle.abort();
    }

    // ── SEND-RS ──────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn send_post_missing_destination_returns_400() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .post(format!("{base}/dicomweb/studies/send-requests/1.2.3.tx.1"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400);
        handle.abort();
    }

    #[tokio::test]
    async fn send_post_with_destination_returns_202() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let dest = "http%3A%2F%2Fnowhere.example.org%2Fstow";
        let resp = client()
            .post(format!("{base}/dicomweb/studies/send-requests/1.2.3.tx.2?destination={dest}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 202);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["00000900"]["Value"][0], 0xFF00, "initial status must be Pending");
        handle.abort();
    }

    #[tokio::test]
    async fn send_get_unknown_tx_uid_returns_404() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .get(format!("{base}/dicomweb/studies/send-requests/no.such.uid"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 404);
        handle.abort();
    }

    #[tokio::test]
    async fn send_post_duplicate_tx_uid_returns_409() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let dest = "http%3A%2F%2Fnowhere.example.org%2Fstow";
        let url = format!("{base}/dicomweb/studies/send-requests/1.2.3.tx.3?destination={dest}");
        let r1 = client().post(&url).send().await.unwrap();
        assert_eq!(r1.status().as_u16(), 202);
        let r2 = client().post(&url).send().await.unwrap();
        assert_eq!(r2.status().as_u16(), 409);
        handle.abort();
    }

    #[tokio::test]
    async fn send_get_after_task_completes_returns_200_with_terminal_status() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let dest = "http%3A%2F%2Fnowhere.example.org%2Fstow";
        client()
            .post(format!("{base}/dicomweb/studies/send-requests/1.2.3.tx.4?destination={dest}"))
            .send()
            .await
            .unwrap();
        // Background task with empty find completes almost immediately.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let resp = client()
            .get(format!("{base}/dicomweb/studies/send-requests/1.2.3.tx.4"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        // Empty find → no instances delivered → Failure (0xA702)
        assert_eq!(body["00000900"]["Value"][0], 0xA702, "empty find must yield Failure status");
        handle.abort();
    }

    #[tokio::test]
    async fn send_post_series_scope_returns_202() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let dest = "http%3A%2F%2Fnowhere.example.org%2Fstow";
        let resp = client()
            .post(format!(
                "{base}/dicomweb/studies/1.2.3/series/send-requests/1.2.3.tx.5?destination={dest}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 202);
        handle.abort();
    }

    #[tokio::test]
    async fn send_post_instances_scope_returns_202() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let dest = "http%3A%2F%2Fnowhere.example.org%2Fstow";
        let resp = client()
            .post(format!(
                "{base}/dicomweb/studies/1.2.3/series/1.2.4/instances/send-requests/1.2.3.tx.6?destination={dest}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 202);
        handle.abort();
    }

    // ── STOW ─────────────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn stow_missing_content_type_returns_400() {
        let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .post(format!("{base}/dicomweb/studies"))
            .body("data")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400);
        handle.abort();
    }

    #[tokio::test]
    async fn stow_valid_dicom_instance_stored_successfully() {
        use dicom_object::meta::FileMetaTableBuilder;

        let file_obj = InMemDicomObject::new_empty()
            .with_meta(
                FileMetaTableBuilder::new()
                    .media_storage_sop_class_uid(CT_STORAGE)
                    .media_storage_sop_instance_uid("1.2.3.4.5")
                    .transfer_syntax(IMPLICIT_VR_LE),
            )
            .unwrap();
        let mut dicom_bytes = Vec::new();
        file_obj.write_all(&mut dicom_bytes).unwrap();

        let boundary = "DICOMTestBoundary";
        let mut body = Vec::new();
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(&dicom_bytes);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let ct = format!(
            "multipart/related; type=\"application/dicom\"; boundary=\"{boundary}\""
        );

        let (base, handle, store_calls) = start_test_server(true, vec![], vec![]).await;
        let resp = client()
            .post(format!("{base}/dicomweb/studies"))
            .header("Content-Type", ct)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);

        let calls = store_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].sop_instance_uid, "1.2.3.4.5");
        handle.abort();
    }
}
