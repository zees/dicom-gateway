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
pub mod echo;
pub mod qido;
mod retry;
pub mod stow;
pub mod wado;

use std::time::Duration;

use anyhow::anyhow;
use reqwest::StatusCode;

use crate::backend::tls::{self, OutboundTlsPaths};
use crate::config::DicomWebConfig;
use crate::error::GatewayError;

/// A request that got no response. A timeout is the server being slow (504 at
/// the frontend); anything else is reported as the server failing.
fn request_failed(what: &str, e: reqwest::Error) -> anyhow::Error {
    if e.is_timeout() {
        GatewayError::BackendTimeout(format!("{what} request: {e}")).into()
    } else {
        anyhow!("{what} request failed: {e}")
    }
}

/// A failed request in one line for the Performance tab: what kind of failure
/// and its cause, without the URL `reqwest` puts in its own message — a QIDO-RS
/// URL can carry a patient's name.
fn describe(e: &reqwest::Error) -> String {
    let what = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "connection failed"
    } else if e.is_body() || e.is_decode() {
        "response body failed"
    } else {
        "request failed"
    };
    match std::error::Error::source(e) {
        Some(cause) => format!("{what}: {cause}"),
        None => what.to_string(),
    }
}

/// Fail on a non-success response. A server still busy once the retries in
/// [`retry`] ran out is reported as busy, so the frontend can pass the back-off
/// on to its own client.
fn check_status(what: &str, resp: &reqwest::Response) -> anyhow::Result<()> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    if status == StatusCode::SERVICE_UNAVAILABLE || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(GatewayError::BackendBusy(format!("{what} {} returned status {status}", resp.url())).into());
    }
    Err(anyhow!("{what} returned status {status}"))
}

/// Longest wait for a TCP + TLS connection to a DICOMweb server.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest a DICOMweb server may stay silent: until it answers a request with
/// its headers, then between any two pieces of the body. A stall limit rather
/// than a deadline, so a large retrieve runs as long as data keeps flowing,
/// while a server that accepted the connection and went quiet no longer holds
/// the operation — and its pool slot — forever. Until the headers are in it
/// also covers sending the request, so a STOW-RS upload has to be through
/// within it (an RT Dose of 100 MB at under 1 MB/s would not be).
const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// Build the HTTP client for a DICOMweb backend.
///
/// Construct this **once** per backend and share it (via `Client::clone`,
/// which shares the inner connection pool) between the QIDO / WADO / STOW
/// clients and the echo check: TCP+TLS connections are then reused across
/// e.g. a QIDO pre-fetch and the WADO GETs that follow it, and HTTP/2 can
/// multiplex parallel instance GETs over one connection.
pub fn build_http_client(cfg: &DicomWebConfig) -> anyhow::Result<reqwest::Client> {
    let mut builder = tls::reqwest_builder(OutboundTlsPaths {
        ca_cert: cfg.tls_ca_cert.as_deref(),
        client_cert: cfg.tls_client_cert.as_deref(),
        client_key: cfg.tls_client_key.as_deref(),
    })?;
    if cfg.tls_client_cert.is_some() {
        builder = builder.redirect(same_host_redirects());
    }
    with_timeouts(builder)
}

/// Redirect policy for a client that carries a client certificate.
///
/// reqwest drops the `Authorization` header when a redirect leaves the host,
/// but the TLS client certificate would still be presented to whatever host
/// the redirect names. Redirects within the backend's host are followed; one
/// that leaves it is not, and its 3xx reaches the caller as a failed request.
fn same_host_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if !redirect_stays_on_host(attempt.previous().last(), attempt.url()) {
            attempt.stop()
        } else if attempt.previous().len() > 10 {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    })
}

/// Whether a redirect to `next` stays on the host of the request it came
/// from. Port and scheme may change; the host may not, not even to a
/// subdomain. Split out because reqwest's `Attempt` cannot be built in a test.
fn redirect_stays_on_host(previous: Option<&reqwest::Url>, next: &reqwest::Url) -> bool {
    previous
        .and_then(|u| u.host_str())
        .zip(next.host_str())
        .is_some_and(|(prev, next)| prev.eq_ignore_ascii_case(next))
}

/// Finish a DICOMweb client with [`CONNECT_TIMEOUT`] and [`READ_TIMEOUT`].
fn with_timeouts(builder: reqwest::ClientBuilder) -> anyhow::Result<reqwest::Client> {
    with_read_timeout(builder, READ_TIMEOUT)
}

fn with_read_timeout(builder: reqwest::ClientBuilder, read: Duration) -> anyhow::Result<reqwest::Client> {
    builder
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(read)
        .build()
        .map_err(|e| anyhow!("Failed to build DICOMweb HTTP client: {e}"))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    use super::*;
    use crate::dicomweb::client::{qido::QidoClient, wado::WadoClient};

    /// A server that takes the request and then never answers.
    async fn silent_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        format!("http://{addr}")
    }

    fn cfg(base_url: String) -> DicomWebConfig {
        DicomWebConfig {
            base_url,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 4,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
        }
    }

    fn short_client() -> reqwest::Client {
        let builder = tls::reqwest_builder(OutboundTlsPaths { ca_cert: None, client_cert: None, client_key: None }).unwrap();
        with_read_timeout(builder, Duration::from_millis(300)).unwrap()
    }

    #[test]
    fn redirects_stay_on_the_host() {
        let url = |s: &str| s.parse::<reqwest::Url>().unwrap();
        let from = url("https://pacs.example.org/dicom-web/studies");
        for same in ["https://pacs.example.org/other", "http://pacs.example.org:8443/x", "https://PACS.example.org/x"] {
            assert!(redirect_stays_on_host(Some(&from), &url(same)), "{same}");
        }
        for other in ["https://elsewhere.example.net/x", "https://evil.pacs.example.org/x"] {
            assert!(!redirect_stays_on_host(Some(&from), &url(other)), "{other}");
        }
        assert!(!redirect_stays_on_host(None, &from));
    }

    /// The policy end to end: a redirect to another host comes back as the
    /// 3xx, one on the same host is followed.
    #[tokio::test]
    async fn a_redirect_off_the_host_is_not_followed() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let target = MockServer::start().await;
        Mock::given(path("/landed")).respond_with(ResponseTemplate::new(200)).mount(&target).await;
        let port = target.address().port();
        let server = MockServer::start().await;
        // 127.0.0.1 and localhost are different hosts to the policy.
        Mock::given(path("/away"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("http://localhost:{port}/landed")))
            .mount(&server)
            .await;
        Mock::given(path("/near"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("http://127.0.0.1:{port}/landed")))
            .mount(&server)
            .await;

        let client = reqwest::Client::builder().redirect(same_host_redirects()).build().unwrap();
        let away = client.get(format!("{}/away", server.uri())).send().await.unwrap();
        assert_eq!(away.status(), 302);
        let near = client.get(format!("{}/near", server.uri())).send().await.unwrap();
        assert_eq!(near.status(), 200);
    }

    /// A silent server fails the query as a backend timeout instead of holding
    /// it forever.
    #[tokio::test]
    async fn a_silent_server_times_the_query_out() {
        let cfg = cfg(silent_server().await);
        let qido = QidoClient::with_client(&cfg, short_client());
        let err = tokio::time::timeout(Duration::from_secs(5), qido.query_studies(&[], &[], None))
            .await
            .expect("the query must give up on its own")
            .unwrap_err();
        assert!(
            matches!(err.downcast_ref::<GatewayError>(), Some(GatewayError::BackendTimeout(_))),
            "{err:#}"
        );
    }

    /// A body that stops halfway fails the retrieve the same way.
    #[tokio::test]
    async fn a_body_that_stalls_times_the_retrieve_out() {
        use tokio::io::AsyncWriteExt;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\n\
                      Content-Type: multipart/related; type=\"application/dicom\"; boundary=B\r\n\
                      Content-Length: 100000\r\n\r\n--B\r\nContent-Type: application/dicom\r\n\r\nDI",
                )
                .await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let cfg = cfg(format!("http://{addr}"));
        let wado = WadoClient::with_client(&cfg, short_client());
        let mut rx = wado.retrieve_series("S1", "SE1", None).await.unwrap();
        let item = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the retrieve must give up on its own")
            .expect("the failure is reported");
        assert!(item.is_err());
    }
}
