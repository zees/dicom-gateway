use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use dicom_object::InMemDicomObject;

use crate::app_state::AppState;
use crate::backend::{Backend, InstanceData};
use crate::config::DicomWebService;
use crate::tui::state::{GatewayConfig, GatewayState};

use super::{build_router, RequestLimits};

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
        retrieve_stream: Arc::new(Mutex::new(None)),
        retrieve_options: Default::default(),
        inventory: None,
    };
    let (base_url, handle) = start_server_with(backend).await;
    (base_url, handle, store_calls)
}

/// A test backend whose find fails and whose first retrieve yields `first`.
fn failing_backend(first: Option<anyhow::Result<InstanceData>>) -> Backend {
    let stream = first.map(|item| {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(item).unwrap();
        rx
    });
    Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(vec![])),
        find_fail: true,
        retrieve_result: Arc::new(Mutex::new(vec![])),
        store_calls: Arc::new(Mutex::new(vec![])),
        retrieve_stream: Arc::new(Mutex::new(stream)),
        retrieve_options: Default::default(),
        inventory: None,
    }
}

async fn start_server_with(backend: Backend) -> (String, tokio::task::JoinHandle<()>) {
    start_server_disabling(backend, vec![]).await
}

/// A server with `disabled` switched off, as `[frontend.dicomweb] disabled_services` would.
async fn start_server_disabling(
    backend: Backend,
    disabled: Vec<DicomWebService>,
) -> (String, tokio::task::JoinHandle<()>) {
    start_server_for(test_gateway(), backend, disabled).await
}

fn test_gateway() -> Arc<GatewayState> {
    GatewayState::new(GatewayConfig {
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
        fhir_frontend_path: None,
        fhir_remote_endpoint: None,
        sop_classes_learned: false,
        sop_classes_negotiation: false,
    })
}

async fn start_server_for(
    gateway: Arc<GatewayState>,
    backend: Backend,
    disabled: Vec<DicomWebService>,
) -> (String, tokio::task::JoinHandle<()>) {
    let state = Arc::new(AppState::new(backend, gateway, None, 3600).with_disabled_services(disabled));
    let router = build_router(state, "/dicomweb", None, None);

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

    (base_url, handle)
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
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
async fn qido_relay_backend_failure_is_a_bad_gateway() {
    let (base, handle) = start_server_with(failing_backend(None)).await;
    let resp = client().get(format!("{base}/dicomweb/studies")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 502);
    assert!(!resp.text().await.unwrap().contains("Configuration error"));
    handle.abort();
}

#[tokio::test]
async fn wado_busy_backend_is_service_unavailable_with_retry_after() {
    let busy = Err(crate::error::GatewayError::BackendBusy("all 10 in use".into()).into());
    let (base, handle) = start_server_with(failing_backend(Some(busy))).await;
    let resp = client()
        .get(format!("{base}/dicomweb/studies/1.2.3/series/1.2.3.4/instances/1.2.3.4.5"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 503);
    assert_eq!(resp.headers().get("retry-after").unwrap(), "1");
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

/// A file-backed payload (a large instance from the archive) is streamed into
/// the response from its file, byte for byte.
#[tokio::test]
async fn wado_streams_a_file_backed_payload() {
    use std::io::Write;

    let dataset: Vec<u8> = (0..(3 << 20) + 7).map(|i| (i % 251) as u8).collect();
    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(b"PART10-HEADER-STANDIN").unwrap();
    tmp.write_all(&dataset).unwrap();
    let file = std::fs::File::open(tmp.path()).unwrap();
    let payload = crate::backend::Payload::File(crate::backend::FileSlice::new(file, 21, dataset.len() as u64));
    let instances = vec![InstanceData {
        sop_class_uid: CT_STORAGE.to_string(),
        sop_instance_uid: "1.2.3.4.5".to_string(),
        transfer_syntax: IMPLICIT_VR_LE.to_string(),
        payload,
    }];
    let (base, handle, _) = start_test_server(true, vec![], instances).await;
    let resp = client()
        .get(format!("{base}/dicomweb/studies/1.2.3/series/1.2.3.4/instances/1.2.3.4.5"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body = resp.bytes().await.unwrap();
    assert!(body.ends_with(b"--\r\n"), "response must be complete");
    assert!(memchr::memmem::find(&body, &dataset).is_some(), "dataset must be in the body verbatim");
    handle.abort();
}

#[tokio::test]
async fn wado_retrieve_instance_returns_multipart_response() {
    let dataset: &[u8] = b"raw_dataset_bytes_marker";
    let instances = vec![InstanceData {
        sop_class_uid: CT_STORAGE.to_string(),
        sop_instance_uid: "1.2.3.4.5".to_string(),
        transfer_syntax: IMPLICIT_VR_LE.to_string(),
        payload: dataset.to_vec().into(),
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

    // The part is a Part-10 file: the meta group reports the stored transfer
    // syntax and the dataset bytes are forwarded verbatim (no re-encode).
    let body = resp.bytes().await.unwrap();
    let header_end = body
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("part headers")
        + 4;
    let part_end = body.len() - "\r\n--DICOMwebGatewayBoundary--\r\n".len();
    let part = &body[header_end..part_end];
    assert_eq!(&part[128..132], b"DICM");
    let mut cursor = std::io::Cursor::new(&part[128..]);
    let meta = dicom_object::FileMetaTable::from_reader(&mut cursor).unwrap();
    assert_eq!(meta.transfer_syntax(), IMPLICIT_VR_LE);
    assert_eq!(&part[128 + cursor.position() as usize..], dataset);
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

/// A DICOM part of `sop_uid`, as a STOW-RS body carries it.
fn dicom_part(sop_uid: &str, with_study_uid: bool) -> Vec<u8> {
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_object::meta::FileMetaTableBuilder;

    let mut obj = InMemDicomObject::new_empty();
    obj.put(DataElement::new(Tag(0x0008, 0x0016), VR::UI, PrimitiveValue::from(CT_STORAGE)));
    obj.put(DataElement::new(Tag(0x0008, 0x0018), VR::UI, PrimitiveValue::from(sop_uid)));
    obj.put(DataElement::new(Tag(0x0020, 0x000E), VR::UI, PrimitiveValue::from("1.2.3.4")));
    if with_study_uid {
        obj.put(DataElement::new(Tag(0x0020, 0x000D), VR::UI, PrimitiveValue::from("1.2.3")));
    }
    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .media_storage_sop_class_uid(CT_STORAGE)
                .media_storage_sop_instance_uid(sop_uid)
                .transfer_syntax(IMPLICIT_VR_LE),
        )
        .unwrap();
    let mut bytes = Vec::new();
    file_obj.write_all(&mut bytes).unwrap();
    bytes
}

/// The multipart framing around one part.
fn multipart_part(boundary: &str, dicom: &[u8]) -> Vec<u8> {
    let mut out = format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").into_bytes();
    out.extend_from_slice(dicom);
    out.extend_from_slice(b"\r\n");
    out
}

#[tokio::test]
async fn stow_request_is_audited_once_per_study() {
    use crate::audit::{context::AuditContext, Actor, AuditSink, EventKind, Outcome, Requestor};

    let gateway = test_gateway();
    let (sink, mut rx) = AuditSink::channel(16);
    gateway.set_audit(Arc::new(AuditContext { sink, gateway: Actor::dicom_node("GATEWAY", None, None) }));
    let store_calls: Arc<Mutex<Vec<InstanceData>>> = Arc::new(Mutex::new(Vec::new()));
    let backend = Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(vec![])),
        find_fail: false,
        retrieve_result: Arc::new(Mutex::new(vec![])),
        store_calls,
        retrieve_stream: Arc::new(Mutex::new(None)),
        retrieve_options: Default::default(),
        inventory: None,
    };
    let (base, handle) = start_server_for(gateway, backend, vec![]).await;

    let boundary = "AuditBoundary";
    let mut body = multipart_part(boundary, &dicom_part("1.2.3.4.5", true));
    body.extend(multipart_part(boundary, &dicom_part("1.2.3.4.6", true)));
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let resp = client()
        .post(format!("{base}/dicomweb/studies"))
        .header("Content-Type", format!("multipart/related; type=\"application/dicom\"; boundary=\"{boundary}\""))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
    let EventKind::InstancesTransferred { leg, outcome, studies, .. } = event.kind else {
        panic!("unexpected {:?}", event.kind)
    };
    assert_eq!(outcome, Outcome::Success);
    assert_eq!(leg.source.address.as_deref(), Some("127.0.0.1"));
    assert_eq!(leg.source.user_name, None, "nothing about the caller was verified");
    assert_eq!(leg.requestor, Requestor::Source);
    assert_eq!(studies[0].study_uid, "1.2.3");
    assert_eq!(studies[0].sop_classes[CT_STORAGE], 2);
    assert!(rx.try_recv().is_err());
    handle.abort();
}

/// An instance is stored while the client is still uploading the next one: the
/// body is no longer buffered whole before the first C-STORE leaves.
#[tokio::test]
async fn stow_stores_an_instance_while_the_body_is_still_arriving() {
    use std::time::Duration;

    let boundary = "DICOMStreamBoundary";
    let (base, handle, store_calls) = start_test_server(true, vec![], vec![]).await;

    // The first chunk carries the whole first part and the start of the second,
    // so the multipart reader can see where the first one ends.
    let mut first = multipart_part(boundary, &dicom_part("1.2.3.4.1", true));
    first.extend_from_slice(
        format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").as_bytes(),
    );
    let (chunks, body) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(1);
    chunks.send(Ok(first)).await.unwrap();

    let ct = format!("multipart/related; type=\"application/dicom\"; boundary=\"{boundary}\"");
    let request = tokio::spawn(
        client()
            .post(format!("{base}/dicomweb/studies"))
            .header("Content-Type", ct)
            .body(reqwest::Body::wrap_stream(futures_util::stream::unfold(
                body,
                |mut chunks| async move { chunks.recv().await.map(|chunk| (chunk, chunks)) },
            )))
            .send(),
    );

    // The first instance must reach the backend before the rest of the body is
    // even sent. Before streaming, the handler waited for the closing boundary.
    let stored_first = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if !store_calls.lock().unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(stored_first.is_ok(), "the first instance was not stored until the body ended");

    let mut rest = dicom_part("1.2.3.4.2", true);
    rest.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    chunks.send(Ok(rest)).await.unwrap();
    drop(chunks);

    let resp = request.await.unwrap().unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.headers()["content-type"], "application/dicom+json");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(sop_uids(&body["00081199"]), ["1.2.3.4.1", "1.2.3.4.2"]);
    assert!(body.get("00081198").is_none(), "no Failed SOP Sequence");
    handle.abort();
}

/// The SOP Instance UIDs of a Referenced or Failed SOP Sequence, sorted.
fn sop_uids(sequence: &serde_json::Value) -> Vec<String> {
    let mut uids: Vec<String> = sequence["Value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["00081155"]["Value"][0].as_str().unwrap().to_string())
        .collect();
    uids.sort();
    uids
}

/// One instance the backend cannot store fails alone: the others are stored and
/// the response names both lists, as it did before the store was streamed.
#[tokio::test]
async fn stow_reports_a_failing_instance_alone() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        tokio::task::spawn_blocking({
            let dir = dir.path().to_path_buf();
            move || crate::archive::ArchiveStore::open(dir)
        })
        .await
        .unwrap()
        .unwrap(),
    );

    let boundary = "DICOMPartialBoundary";
    let mut body = multipart_part(boundary, &dicom_part("1.2.3.4.1", true));
    // No StudyInstanceUID: the archive refuses this one and only this one.
    body.extend_from_slice(&multipart_part(boundary, &dicom_part("1.2.3.4.2", false)));
    body.extend_from_slice(&multipart_part(boundary, &dicom_part("1.2.3.4.3", true)));
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let (base, handle) = start_server_with(Backend::LocalArchive(store)).await;
    let resp = client()
        .post(format!("{base}/dicomweb/studies"))
        .header(
            "Content-Type",
            format!("multipart/related; type=\"application/dicom\"; boundary=\"{boundary}\""),
        )
        .body(body)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status().as_u16(), 202, "some stored, some not");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(sop_uids(&body["00081199"]), ["1.2.3.4.1", "1.2.3.4.3"]);
    assert_eq!(sop_uids(&body["00081198"]), ["1.2.3.4.2"]);
    assert_eq!(body["00081198"]["Value"][0]["00081197"]["Value"][0], 0x0110, "a processing failure");
    let retrieve = body["00081199"]["Value"][0]["00081190"]["Value"][0].as_str().unwrap();
    assert!(retrieve.starts_with(&format!("{base}/dicomweb/studies/")), "{retrieve}");
    handle.abort();
}

/// Regression guard for the removed forced transcode: an Implicit-VR part
/// must reach the backend with its **original** transfer syntax and
/// byte-identical dataset (the old ingest re-encoded everything to
/// Explicit VR LE).
#[tokio::test]
async fn stow_preserves_original_transfer_syntax_and_bytes() {
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_object::meta::FileMetaTableBuilder;

    let mut obj = InMemDicomObject::new_empty();
    obj.put(DataElement::new(
        Tag(0x0008, 0x0018),
        VR::UI,
        PrimitiveValue::Str("1.2.3.4.6".to_string()),
    ));
    obj.put(DataElement::new(
        Tag(0x0020, 0x000D),
        VR::UI,
        PrimitiveValue::Str("1.2.3".to_string()),
    ));
    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .media_storage_sop_class_uid(CT_STORAGE)
                .media_storage_sop_instance_uid("1.2.3.4.6")
                .transfer_syntax(IMPLICIT_VR_LE),
        )
        .unwrap();
    let mut expected_dataset = Vec::new();
    file_obj.write_dataset(&mut expected_dataset).unwrap();
    let mut dicom_bytes = Vec::new();
    file_obj.write_all(&mut dicom_bytes).unwrap();

    let boundary = "DICOMTestBoundary2";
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
    assert_eq!(calls[0].transfer_syntax, IMPLICIT_VR_LE, "original TS must be preserved");
    assert_eq!(calls[0].payload.bytes().unwrap(), expected_dataset, "dataset must pass through verbatim");
    handle.abort();
}

/// Pins the streamed response body: the first multipart part must be
/// readable from the HTTP response while the backend stream is still open.
/// The feeder releases the second instance only after the client has read
/// the first part — the old collect-then-respond implementation deadlocks
/// here and trips the timeout.
#[tokio::test]
async fn wado_streams_first_part_before_backend_completes() {
    use std::time::Duration;

    let (tx, rx) = tokio::sync::mpsc::channel::<anyhow::Result<InstanceData>>(1);
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();

    let instance = |uid: &str, payload: &'static [u8]| InstanceData {
        sop_class_uid: CT_STORAGE.to_string(),
        sop_instance_uid: uid.to_string(),
        transfer_syntax: IMPLICIT_VR_LE.to_string(),
        payload: bytes::Bytes::from_static(payload).into(),
    };

    tokio::spawn(async move {
        tx.send(Ok(instance("1.2.3.1", b"FIRST_INSTANCE_PAYLOAD"))).await.unwrap();
        let _ = gate_rx.await; // released after the client has read part 1
        tx.send(Ok(instance("1.2.3.2", b"SECOND_INSTANCE_PAYLOAD"))).await.unwrap();
        // tx drops → backend stream ends → body closes with the delimiter
    });

    // Hand-built server: the backend needs the gated retrieve stream armed.
    let store_calls: Arc<Mutex<Vec<InstanceData>>> = Arc::new(Mutex::new(Vec::new()));
    let backend = Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(vec![])),
        find_fail: false,
        retrieve_result: Arc::new(Mutex::new(vec![])),
        store_calls,
        retrieve_stream: Arc::new(Mutex::new(Some(rx))),
        retrieve_options: Default::default(),
        inventory: None,
    };
    let gateway = GatewayState::new(GatewayConfig {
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
        fhir_frontend_path: None,
        fhir_remote_endpoint: None,
        sop_classes_learned: false,
        sop_classes_negotiation: false,
    });
    let state = Arc::new(AppState::new(backend, gateway, None, 3600));
    let router = build_router(state, "/dicomweb", None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let handle = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });

    // Read chunks until the first part's payload is visible — must happen
    // while the gate is still closed (backend stream open).
    let mut resp = tokio::time::timeout(Duration::from_secs(5), async {
        let mut resp = client()
            .get(format!("{base}/dicomweb/studies/1.2.3"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let mut seen = Vec::new();
        while !seen.windows(22).any(|w| w == b"FIRST_INSTANCE_PAYLOAD") {
            let chunk = resp.chunk().await.unwrap().expect("body ended early");
            seen.extend_from_slice(&chunk);
        }
        resp
    })
    .await
    .expect("first part must be readable while the backend stream is still open");

    gate_tx.send(()).unwrap();
    let mut rest = Vec::new();
    while let Some(chunk) = resp.chunk().await.unwrap() {
        rest.extend_from_slice(&chunk);
    }
    assert!(
        rest.windows(23).any(|w| w == b"SECOND_INSTANCE_PAYLOAD"),
        "second part missing"
    );
    assert!(
        rest.ends_with(b"--DICOMwebGatewayBoundary--\r\n"),
        "closing delimiter missing"
    );
    handle.abort();
}

// ── DELETE (non-standard extension) ──────────────────────────────────────────

/// Start the full router with a real temp-dir archive backend, so DELETE
/// exercises the whole stack down to files and index rows.
async fn start_archive_test_server(
    allow_delete: bool,
) -> (String, tokio::task::JoinHandle<()>, tempfile::TempDir) {
    let (base, handle, dir, _) = start_archive_server(allow_delete, false).await;
    (base, handle, dir)
}

/// As above, with `changes` deciding whether the change feed is enabled — the
/// store flag, the recorder task, the route and the advertisement all come from
/// this one switch, exactly as `main.rs` wires them. Returns the store as well,
/// so a test can prune the log behind the server's back.
async fn start_archive_server(
    allow_delete: bool,
    changes: bool,
) -> (
    String,
    tokio::task::JoinHandle<()>,
    tempfile::TempDir,
    Arc<crate::archive::ArchiveStore>,
) {
    start_archive_server_for(test_gateway(), allow_delete, changes).await
}

async fn start_archive_server_for(
    gateway: Arc<GatewayState>,
    allow_delete: bool,
    changes: bool,
) -> (
    String,
    tokio::task::JoinHandle<()>,
    tempfile::TempDir,
    Arc<crate::archive::ArchiveStore>,
) {
    let dir = tempfile::TempDir::new().unwrap();
    let store = Arc::new(crate::archive::ArchiveStore::open(dir.path().to_path_buf()).unwrap());
    store.set_changes_enabled(changes);
    let backend = Backend::LocalArchive(Arc::clone(&store));
    if changes {
        let (tx, rx) = tokio::sync::broadcast::channel(256);
        gateway.subscription_tx.set(tx).ok();
        crate::archive::start_change_recorder_task(Arc::clone(&store), rx, 0);
    }
    let state = Arc::new(
        AppState::new(backend, gateway, None, 3600)
            .with_allow_delete(allow_delete)
            .with_changes(changes),
    );
    let router = build_router(state, "/dicomweb", None, None);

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

    (base_url, handle, dir, store)
}

/// STOW one CT instance (study 1.2.3 / series 1.2.3.4 / sop 1.2.3.4.5) and
/// assert it was accepted.
async fn stow_test_instance(base: &str) {
    stow_instance(base, "1.2.3", "1.2.3.4", "1.2.3.4.5", None).await;
}

/// STOW one CT instance with caller-chosen coordinates, so a test can produce
/// several patients and studies.
async fn stow_instance(
    base: &str,
    study_uid: &str,
    series_uid: &str,
    sop_uid: &str,
    patient_id: Option<&str>,
) {
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_object::meta::FileMetaTableBuilder;

    let mut obj = InMemDicomObject::new_empty();
    for (tag, val) in [
        (Tag(0x0008, 0x0016), CT_STORAGE),
        (Tag(0x0008, 0x0018), sop_uid),
        (Tag(0x0020, 0x000D), study_uid),
        (Tag(0x0020, 0x000E), series_uid),
    ] {
        obj.put(DataElement::new(tag, VR::UI, PrimitiveValue::Str(val.to_string())));
    }
    if let Some(pid) = patient_id {
        obj.put(DataElement::new(
            Tag(0x0010, 0x0020),
            VR::LO,
            PrimitiveValue::Str(pid.to_string()),
        ));
    }
    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .media_storage_sop_class_uid(CT_STORAGE)
                .media_storage_sop_instance_uid(sop_uid)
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
    let ct = format!("multipart/related; type=\"application/dicom\"; boundary=\"{boundary}\"");

    let resp = client()
        .post(format!("{base}/dicomweb/studies"))
        .header("Content-Type", ct)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "STOW failed");
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_is_audited_with_the_patient_it_removed() {
    use crate::audit::{DataAction, EventKind, Outcome};
    let gateway = test_gateway();
    let mut rx = audited(&gateway);
    let (base, handle, _dir, _store) = start_archive_server_for(gateway, true, false).await;
    stow_instance(&base, "1.2.3", "1.2.3.4", "1.2.3.4.5", Some("P9")).await;
    while rx.try_recv().is_ok() {} // the STOW-RS's own records

    let resp = client().delete(format!("{base}/dicomweb/studies/1.2.3")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let event = rx.try_recv().expect("one Instances Accessed record");
    let EventKind::InstancesAccessed { action, outcome, actor, studies } = event.kind else { panic!("{:?}", event.kind) };
    assert_eq!((action, outcome), (DataAction::Delete, Outcome::Success));
    assert_eq!(actor.address.as_deref(), Some("127.0.0.1"));
    assert_eq!(studies[0].study_uid, "1.2.3");
    assert_eq!(studies[0].patient.as_ref().map(|p| p.id.as_str()), Some("P9"), "named before it was deleted");

    // Nothing left to delete: nothing recorded.
    client().delete(format!("{base}/dicomweb/studies/1.2.3")).send().await.unwrap();
    assert!(rx.try_recv().is_err());
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_study_returns_200_with_deleted_count() {
    let (base, handle, _dir) = start_archive_test_server(true).await;
    stow_test_instance(&base).await;

    let resp = client().delete(format!("{base}/dicomweb/studies/1.2.3")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body, serde_json::json!({ "deleted": 1 }));

    // The study is gone: WADO now answers 204 No Content.
    let resp = client().get(format!("{base}/dicomweb/studies/1.2.3")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 204);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_unknown_study_returns_404() {
    let (base, handle, _dir) = start_archive_test_server(true).await;
    let resp = client().delete(format!("{base}/dicomweb/studies/9.9.9")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 404);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_instance_and_series_levels_work() {
    let (base, handle, _dir) = start_archive_test_server(true).await;

    stow_test_instance(&base).await;
    let resp = client()
        .delete(format!("{base}/dicomweb/studies/1.2.3/series/1.2.3.4/instances/1.2.3.4.5"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["deleted"], 1);

    stow_test_instance(&base).await;
    let resp = client()
        .delete(format!("{base}/dicomweb/studies/1.2.3/series/1.2.3.4"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["deleted"], 1);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_with_allow_delete_disabled_returns_405() {
    let (base, handle, _dir) = start_archive_test_server(false).await;
    stow_test_instance(&base).await;

    let resp = client().delete(format!("{base}/dicomweb/studies/1.2.3")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 405);
    assert!(resp.headers().contains_key("allow"), "405 must carry an Allow header");
    // Nothing was deleted.
    let resp = client().get(format!("{base}/dicomweb/studies/1.2.3")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    handle.abort();
}

#[tokio::test]
async fn delete_on_non_archive_backend_returns_405() {
    let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
    let resp = client().delete(format!("{base}/dicomweb/studies/1.2.3")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 405);
    assert!(resp.headers().contains_key("allow"), "405 must carry an Allow header");
    handle.abort();
}

// ── FHIR frontend (mounted sub-router) ───────────────────────────────────────

/// Start the full router with an archive backend and the FHIR frontend
/// mounted at `fhir_mount`, so requests exercise nesting, OriginalUri and
/// Host-header handling exactly as in production.
async fn start_fhir_test_server(
    fhir_mount: &str,
) -> (String, tokio::task::JoinHandle<()>, tempfile::TempDir) {
    start_fhir_test_server_for(fhir_gateway(fhir_mount), fhir_mount).await
}

fn fhir_gateway(fhir_mount: &str) -> Arc<GatewayState> {
    GatewayState::new(GatewayConfig {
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
        fhir_frontend_path: Some(fhir_mount.to_string()),
        fhir_remote_endpoint: None,
        sop_classes_learned: false,
        sop_classes_negotiation: false,
    })
}

async fn start_fhir_test_server_for(
    gateway: Arc<GatewayState>,
    fhir_mount: &str,
) -> (String, tokio::task::JoinHandle<()>, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().unwrap();
    let store = crate::archive::ArchiveStore::open(dir.path().to_path_buf()).unwrap();
    let backend = Backend::LocalArchive(Arc::new(store));
    let state = Arc::new(AppState::new(backend, gateway, None, 3600));
    let router = build_router(state, "/dicomweb", Some(fhir_mount), None);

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

    (base_url, handle, dir)
}

/// A gateway state recording into `rx`, as with `[atna.repository]` on.
fn audited(gateway: &Arc<GatewayState>) -> tokio::sync::mpsc::Receiver<crate::audit::AuditEvent> {
    use crate::audit::{context::AuditContext, Actor, AuditSink};
    let (sink, rx) = AuditSink::channel(16);
    gateway.set_audit(Arc::new(AuditContext { sink, gateway: Actor::dicom_node("GATEWAY", None, None) }));
    rx
}

fn query_of(event: crate::audit::AuditEvent) -> (crate::audit::Leg, crate::audit::Outcome, String, Option<crate::audit::PatientRef>) {
    match event.kind {
        crate::audit::EventKind::Query { leg, outcome, query, patient, .. } => {
            (leg, outcome, String::from_utf8(query.bytes).unwrap(), patient)
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn qido_search_is_audited_with_its_query_and_patient() {
    let gateway = test_gateway();
    let mut rx = audited(&gateway);
    let backend = Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(vec![InMemDicomObject::new_empty()])),
        find_fail: false,
        retrieve_result: Arc::new(Mutex::new(vec![])),
        store_calls: Arc::new(Mutex::new(vec![])),
        retrieve_stream: Arc::new(Mutex::new(None)),
        retrieve_options: Default::default(),
        inventory: None,
    };
    let (base, handle) = start_server_for(gateway, backend, vec![]).await;
    let resp = client().get(format!("{base}/dicomweb/studies?PatientID=P1")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let (leg, outcome, query, patient) = query_of(rx.try_recv().expect("one Query record"));
    assert_eq!(outcome, crate::audit::Outcome::Success);
    assert_eq!(query, "/dicomweb/studies?PatientID=P1");
    assert_eq!(patient.map(|p| p.id), Some("P1".to_string()));
    assert_eq!(leg.source.address.as_deref(), Some("127.0.0.1"));
    assert!(rx.try_recv().is_err());
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn wado_retrieve_is_audited_as_a_transfer_to_the_caller() {
    use crate::audit::{DataAction, EventKind, Outcome, Requestor};
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};

    let mut header = InMemDicomObject::new_empty();
    header.put(DataElement::new(Tag(0x0010, 0x0020), VR::LO, PrimitiveValue::from("P1")));
    header.put(DataElement::new(Tag(0x0020, 0x000D), VR::UI, PrimitiveValue::from("1.2.3")));
    let dataset = crate::dimse::scp::pdu::encode_dataset(&header, IMPLICIT_VR_LE).unwrap();
    let instances = ["1.2.3.4.5", "1.2.3.4.6"]
        .map(|sop| InstanceData {
            sop_class_uid: CT_STORAGE.to_string(),
            sop_instance_uid: sop.to_string(),
            transfer_syntax: IMPLICIT_VR_LE.to_string(),
            payload: bytes::Bytes::from(dataset.clone()).into(),
        })
        .to_vec();
    let gateway = test_gateway();
    let mut rx = audited(&gateway);
    let backend = Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(vec![])),
        find_fail: false,
        retrieve_result: Arc::new(Mutex::new(instances)),
        store_calls: Arc::new(Mutex::new(vec![])),
        retrieve_stream: Arc::new(Mutex::new(None)),
        retrieve_options: Default::default(),
        inventory: None,
    };
    let (base, handle) = start_server_for(gateway, backend, vec![]).await;
    let resp = client().get(format!("{base}/dicomweb/studies/1.2.3")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    resp.bytes().await.unwrap(); // the records complete with the body

    let begin = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
    assert!(matches!(begin.kind, EventKind::BeginTransferring { .. }), "{:?}", begin.kind);
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
    let EventKind::InstancesTransferred { leg, action, outcome, studies } = done.kind else { panic!("{:?}", done.kind) };
    assert_eq!((action, outcome), (DataAction::Read, Outcome::Success));
    assert_eq!(leg.requestor, Requestor::Destination);
    assert_eq!(leg.destination.address.as_deref(), Some("127.0.0.1"));
    assert_eq!(studies[0].patient.as_ref().map(|p| p.id.as_str()), Some("P1"));
    assert_eq!(studies[0].sop_classes[CT_STORAGE], 2);
    handle.abort();
}

#[tokio::test]
async fn failed_wado_metadata_is_audited_against_the_requested_study() {
    use crate::audit::{EventKind, Outcome};
    let gateway = test_gateway();
    let mut rx = audited(&gateway);
    let (base, handle) = start_server_for(gateway, failing_backend(None), vec![]).await;
    let resp = client()
        .get(format!("{base}/dicomweb/studies/1.2.3/metadata"))
        .header("Accept", "application/dicom+json")
        .send()
        .await
        .unwrap();
    assert!(!resp.status().is_success());
    let event = rx.try_recv().expect("a failure record");
    let EventKind::InstancesTransferred { outcome, studies, .. } = event.kind else { panic!("{:?}", event.kind) };
    assert_eq!(outcome, Outcome::SeriousFailure);
    assert_eq!(studies[0].study_uid, "1.2.3");
    assert!(studies[0].sop_classes.is_empty(), "the class is not known");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn fhir_reads_are_audited_and_other_routes_are_not() {
    let gateway = fhir_gateway("/fhir");
    let mut rx = audited(&gateway);
    let (base, handle, _dir) = start_fhir_test_server_for(gateway, "/fhir").await;
    for path in ["/fhir/metadata", "/fhir/Subscription", "/fhir/ImagingStudy?patient=P1"] {
        let resp = client().get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "{path}");
    }
    let (leg, outcome, query, _) = query_of(rx.try_recv().expect("one Query record"));
    assert_eq!(outcome, crate::audit::Outcome::Success);
    assert_eq!(query, "/fhir/ImagingStudy?patient=P1");
    assert_eq!(leg.requestor, crate::audit::Requestor::Source);
    assert!(rx.try_recv().is_err(), "metadata and subscriptions are not patient data");
    handle.abort();
}

fn subscription_json(payload: bool) -> serde_json::Value {
    let mut channel = serde_json::json!({
        "type": "rest-hook",
        "endpoint": "http://127.0.0.1:9/hook",
    });
    if payload {
        channel["payload"] = "application/fhir+json".into();
    }
    serde_json::json!({
        "resourceType": "Subscription",
        "status": "requested",
        "reason": "test",
        "criteria": "ImagingStudy?",
        "channel": channel,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn fhir_create_returns_absolute_location_with_mount_path() {
    // Regression: Location used to be hardcoded to "/fhir/Subscription/{id}".
    // Clients that concatenate base + Location ended up at /fhir/fhir/… (404).
    // It must now be an absolute URL built from Host and the real mount path.
    let (base, handle, _dir) = start_fhir_test_server("/custom-fhir").await;
    let resp = client()
        .post(format!("{base}/custom-fhir/Subscription"))
        .header("Content-Type", "application/fhir+json")
        .json(&subscription_json(true))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 201);
    let location = resp
        .headers()
        .get("Location")
        .expect("Location header must be present")
        .to_str()
        .unwrap()
        .to_string();
    let body: serde_json::Value = resp.json().await.unwrap();
    let id = body["id"].as_str().expect("created id");
    assert_eq!(location, format!("{base}/custom-fhir/Subscription/{id}"));

    // The Location must be directly fetchable.
    let read = client().get(&location).send().await.unwrap();
    assert_eq!(read.status().as_u16(), 200);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn fhir_create_without_payload_is_accepted() {
    // channel.payload is 0..1 in FHIR R4; omitting it must not be a 422.
    let (base, handle, _dir) = start_fhir_test_server("/fhir").await;
    let resp = client()
        .post(format!("{base}/fhir/Subscription"))
        .header("Content-Type", "application/fhir+json")
        .json(&subscription_json(false))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 201);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(
        body["channel"].get("payload").is_none(),
        "absent payload must round-trip as absent, got: {body}"
    );
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn fhir_create_malformed_body_returns_operation_outcome() {
    // Body-deserialization failures must yield a FHIR OperationOutcome,
    // not axum's plain-text rejection.
    let (base, handle, _dir) = start_fhir_test_server("/fhir").await;
    let resp = client()
        .post(format!("{base}/fhir/Subscription"))
        .header("Content-Type", "application/fhir+json")
        .body("{\"resourceType\":\"Subscription\",\"status\":\"requested\"}")
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_client_error(), "got {}", resp.status());
    assert_eq!(
        resp.headers().get("Content-Type").unwrap(),
        "application/fhir+json"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["resourceType"], "OperationOutcome");
    assert!(!body["issue"][0]["diagnostics"].as_str().unwrap_or("").is_empty());
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn fhir_conditional_create_dedupes_and_412s_on_multiple() {
    let (base, handle, _dir) = start_fhir_test_server("/fhir").await;
    let sub_url = format!("{base}/fhir/Subscription");
    // criteria contains ?=/ and must be percent-encoded in If-None-Exist
    let inx = "criteria=ImagingStudy%3F&url=http%3A%2F%2F127.0.0.1%3A9%2Fhook";

    // 1) no match yet → creates (201)
    let first = client()
        .post(&sub_url)
        .header("If-None-Exist", inx)
        .json(&subscription_json(true))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status().as_u16(), 201);
    let first_id = first.json::<serde_json::Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 2) retry with the same If-None-Exist → 200 with the EXISTING resource
    let retry = client()
        .post(&sub_url)
        .header("If-None-Exist", inx)
        .json(&subscription_json(true))
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status().as_u16(), 200);
    let location = retry.headers().get("Location").unwrap().to_str().unwrap().to_string();
    let body: serde_json::Value = retry.json().await.unwrap();
    assert_eq!(body["id"].as_str().unwrap(), first_id, "must return the existing subscription");
    assert!(location.ends_with(&format!("/fhir/Subscription/{first_id}")));

    // still exactly one subscription
    let list: serde_json::Value = client().get(&sub_url).send().await.unwrap().json().await.unwrap();
    assert_eq!(list["total"], 1);

    // 3) create an unconditional duplicate, then the same conditional → 412
    let dup = client().post(&sub_url).json(&subscription_json(true)).send().await.unwrap();
    assert_eq!(dup.status().as_u16(), 201);
    let multi = client()
        .post(&sub_url)
        .header("If-None-Exist", inx)
        .json(&subscription_json(true))
        .send()
        .await
        .unwrap();
    assert_eq!(multi.status().as_u16(), 412);
    let body: serde_json::Value = multi.json().await.unwrap();
    assert_eq!(body["resourceType"], "OperationOutcome");

    // 4) unsupported search param → 400 OperationOutcome
    let bad = client()
        .post(&sub_url)
        .header("If-None-Exist", "owner=me")
        .json(&subscription_json(true))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status().as_u16(), 400);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn fhir_subscription_search_filters_by_params() {
    let (base, handle, _dir) = start_fhir_test_server("/fhir").await;
    let sub_url = format!("{base}/fhir/Subscription");
    let mut patient_sub = subscription_json(true);
    patient_sub["criteria"] = "Patient?".into();
    client().post(&sub_url).json(&patient_sub).send().await.unwrap();
    client().post(&sub_url).json(&subscription_json(true)).send().await.unwrap();

    // filter on criteria — only the Patient? subscription matches
    let filtered: serde_json::Value = client()
        .get(format!("{sub_url}?criteria=Patient%3F"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(filtered["total"], 1);
    assert_eq!(filtered["entry"][0]["resource"]["criteria"], "Patient?");

    // no query → unfiltered list, as before
    let all: serde_json::Value =
        client().get(&sub_url).send().await.unwrap().json().await.unwrap();
    assert_eq!(all["total"], 2);

    // unsupported param → 400 OperationOutcome
    let bad = client().get(format!("{sub_url}?owner=me")).send().await.unwrap();
    assert_eq!(bad.status().as_u16(), 400);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn fhir_subscription_list_supports_count_and_fullurl() {
    let (base, handle, _dir) = start_fhir_test_server("/fhir").await;
    let sub_url = format!("{base}/fhir/Subscription");
    for _ in 0..3 {
        let resp = client().post(&sub_url).json(&subscription_json(true)).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 201);
    }

    // _count truncates the page but total stays the full match count
    let page: serde_json::Value = client()
        .get(format!("{sub_url}?_count=2"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["total"], 3);
    assert_eq!(page["entry"].as_array().unwrap().len(), 2);

    // every entry carries an absolute, fetchable fullUrl
    let full_url = page["entry"][0]["fullUrl"].as_str().expect("fullUrl present");
    let id = page["entry"][0]["resource"]["id"].as_str().unwrap();
    assert_eq!(full_url, &format!("{base}/fhir/Subscription/{id}"));
    let read = client().get(full_url).send().await.unwrap();
    assert_eq!(read.status().as_u16(), 200);
    handle.abort();
}


// ── Load shedding ─────────────────────────────────────────────────────────────

/// Start a server whose only distinguishing feature is its request caps.
async fn start_limited_server(
    limits: Arc<RequestLimits>,
) -> (String, tokio::task::JoinHandle<()>) {
    let backend = Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(Vec::new())),
        find_fail: false,
        retrieve_result: Arc::new(Mutex::new(Vec::new())),
        store_calls: Arc::new(Mutex::new(Vec::new())),
        retrieve_stream: Arc::new(Mutex::new(None)),
        retrieve_options: Default::default(),
        inventory: None,
    };
    let gateway = GatewayState::new(GatewayConfig {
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
        fhir_frontend_path: None,
        fhir_remote_endpoint: None,
        sop_classes_learned: false,
        sop_classes_negotiation: false,
    });
    let state = Arc::new(AppState::new(backend, gateway, None, 3600));
    let router = build_router(state, "/dicomweb", None, Some(limits));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://127.0.0.1:{}", addr.port());
    let handle = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    (base_url, handle)
}

#[tokio::test]
async fn global_limit_sheds_with_503_and_retry_after() {
    let limits = Arc::new(RequestLimits {
        global: Arc::new(tokio::sync::Semaphore::new(1)),
        per_client: None,
    });
    // Occupy the only slot, standing in for a request already in flight.
    let held = Arc::clone(&limits.global).try_acquire_owned().unwrap();

    let (base, handle) = start_limited_server(Arc::clone(&limits)).await;
    let resp = client().get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 503, "request over the cap must be shed");
    assert_eq!(
        resp.headers().get("retry-after").and_then(|v| v.to_str().ok()),
        Some("1"),
        "a shed request must tell the client when to retry"
    );

    // Freeing the slot restores service — the cap sheds, it does not latch.
    drop(held);
    let resp = client().get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    handle.abort();
}

#[tokio::test]
async fn per_client_limit_sheds_independently_of_the_global_cap() {
    let limits = Arc::new(RequestLimits {
        // Global cap wide open, so only the per-client cap can reject.
        global: Arc::new(tokio::sync::Semaphore::new(64)),
        per_client: Some(crate::limits::PeerLimiter::new(crate::config::PeerCap::Fixed(1))),
    });
    let held = limits
        .per_client
        .as_ref()
        .unwrap()
        .try_admit("127.0.0.1".parse().unwrap())
        .unwrap();

    let (base, handle) = start_limited_server(Arc::clone(&limits)).await;
    let resp = client().get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 503, "this client is already at its cap");

    drop(held);
    let resp = client().get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    handle.abort();
}

#[tokio::test]
async fn requests_below_the_cap_are_untouched() {
    let limits = RequestLimits::from_config(&crate::config::DicomWebFrontendConfig {
        bind_addr: "127.0.0.1:0".to_string(),
        path: "/dicomweb".to_string(),
        send_request_ttl_secs: 3600,
        max_concurrent_requests: 8,
        max_concurrent_requests_per_client: None,
        disabled_services: Vec::new(),
        public_url: None,
        cors_allowed_origins: Vec::new(),
        encoding: Default::default(),
    })
    .expect("a positive cap yields limits");

    let (base, handle) = start_limited_server(limits).await;
    for _ in 0..4 {
        let resp = client().get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
    }
    handle.abort();
}

// ── /changes feed (non-standard extension, plan 16) ──────────────────────────

async fn get_json(url: String) -> (u16, serde_json::Value) {
    let resp = client().get(url).send().await.unwrap();
    let status = resp.status().as_u16();
    let body = resp.json().await.unwrap_or(serde_json::Value::Null);
    (status, body)
}

/// Poll `{base}/dicomweb/changes?<query>` until it reports `expected` entries.
///
/// The recorder batches for 200 ms before it commits, so a test that read once
/// would race it. Polling to a deadline keeps the assertion about *what* lands
/// in the log, not about how fast.
async fn changes_when_settled(base: &str, query: &str, expected: usize) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let key = if query.contains("level=patient") {
        "patients"
    } else if query.contains("level=series") {
        "series"
    } else {
        "changes"
    };
    loop {
        let (status, body) = get_json(format!("{base}/dicomweb/changes?{query}")).await;
        assert_eq!(status, 200, "change feed must answer 200: {body}");
        if body[key].as_array().map(|a| a.len()) == Some(expected) {
            return body;
        }
        assert!(std::time::Instant::now() < deadline, "feed never settled at {expected}: {body}");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_records_stored_instances_with_their_patient() {
    let (base, handle, _dir, _store) = start_archive_server(true, true).await;
    stow_instance(&base, "1.2.3", "1.2.3.4", "1.2.3.4.5", Some("P4711")).await;
    stow_instance(&base, "1.2.9", "1.2.9.4", "1.2.9.4.5", Some("P0815")).await;

    let body = changes_when_settled(&base, "since=0", 2).await;
    let entries = body["changes"].as_array().unwrap();
    assert!(entries[0]["seq"].as_i64() < entries[1]["seq"].as_i64(), "seq must increase");
    assert_eq!(entries[0]["type"], "NewInstance");
    assert_eq!(entries[0]["patient_id"], "P4711");
    assert_eq!(entries[0]["study_instance_uid"], "1.2.3");
    assert_eq!(entries[0]["sop_instance_uid"], "1.2.3.4.5");
    assert!(entries[0]["time"].as_str().unwrap().ends_with('Z'), "time must be RFC 3339 UTC");
    assert_eq!(entries[1]["patient_id"], "P0815");
    assert_eq!(body["last"], entries[1]["seq"]);
    assert_eq!(body["done"], true);
    assert_eq!(body["truncated"], false);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_without_since_establishes_a_cursor_without_replaying_history() {
    let (base, handle, _dir, _store) = start_archive_server(true, true).await;
    stow_instance(&base, "1.2.3", "1.2.3.4", "1.2.3.4.5", Some("P1")).await;
    changes_when_settled(&base, "since=0", 1).await;

    let (status, body) = get_json(format!("{base}/dicomweb/changes")).await;
    assert_eq!(status, 200);
    assert!(body["changes"].as_array().unwrap().is_empty(), "no history is replayed");
    assert_eq!(body["last"], 1, "but the cursor is the current head");
    assert_eq!(body["done"], true);

    // Polling with that cursor sees the next arrival and nothing before it.
    stow_instance(&base, "1.2.9", "1.2.9.4", "1.2.9.4.5", Some("P2")).await;
    let body = changes_when_settled(&base, "since=1", 1).await;
    assert_eq!(body["changes"][0]["patient_id"], "P2");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_limit_truncates_and_reports_not_done() {
    let (base, handle, _dir, _store) = start_archive_server(true, true).await;
    for i in 0..3 {
        stow_instance(&base, "1.2.3", "1.2.3.4", &format!("1.2.3.4.{i}"), Some("P1")).await;
    }
    changes_when_settled(&base, "since=0", 3).await;

    let body = changes_when_settled(&base, "since=0&limit=2", 2).await;
    assert_eq!(body["done"], false, "more entries are already waiting");
    assert_eq!(body["last"], 2, "last is the final row returned, not the head");

    // Following `last` picks up exactly the remainder.
    let body = changes_when_settled(&base, "since=2&limit=2", 1).await;
    assert_eq!(body["done"], true);
    assert_eq!(body["last"], 3);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_patient_filter_returns_only_that_patient_but_the_global_head() {
    let (base, handle, _dir, _store) = start_archive_server(true, true).await;
    stow_instance(&base, "1.2.3", "1.2.3.4", "1.2.3.4.5", Some("P1")).await;
    stow_instance(&base, "1.2.9", "1.2.9.4", "1.2.9.4.5", Some("P2")).await;
    changes_when_settled(&base, "since=0", 2).await;

    let body = changes_when_settled(&base, "since=0&patient=P1", 1).await;
    assert_eq!(body["changes"][0]["patient_id"], "P1");
    // The head is global: a filtered client must not re-read P2's entry on
    // every poll for the rest of the session.
    assert_eq!(body["last"], 2);
    assert_eq!(body["done"], true);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_level_patient_collapses_a_study_into_one_name() {
    let (base, handle, _dir, _store) = start_archive_server(true, true).await;
    for i in 0..5 {
        stow_instance(&base, "1.2.3", "1.2.3.4", &format!("1.2.3.4.{i}"), Some("P1")).await;
    }
    stow_instance(&base, "1.2.9", "1.2.9.4", "1.2.9.4.5", Some("P2")).await;

    let body = changes_when_settled(&base, "since=0&level=patient", 2).await;
    let mut patients: Vec<&str> =
        body["patients"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    patients.sort();
    assert_eq!(patients, vec!["P1", "P2"], "six instances collapse to two patients");
    assert_eq!(body["last"], 6);
    assert_eq!(body["done"], true);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_series_level_collapses_to_distinct_series() {
    // The level a tree-shaped client wants: five instances in one series and one
    // in another must name two places to mark, not six.
    let (base, handle, _dir, _store) = start_archive_server(true, true).await;
    for i in 0..5 {
        stow_instance(&base, "1.2.3", "1.2.3.4", &format!("1.2.3.4.{i}"), Some("P1")).await;
    }
    stow_instance(&base, "1.2.3", "1.2.3.9", "1.2.3.9.1", Some("P1")).await;

    let body = changes_when_settled(&base, "since=0&level=series", 2).await;
    let mut series: Vec<&str> = body["series"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["series_instance_uid"].as_str().unwrap())
        .collect();
    series.sort();
    assert_eq!(series, vec!["1.2.3.4", "1.2.3.9"]);
    // Every entry carries its ancestors, so a client can mark the chain without
    // a second lookup.
    for entry in body["series"].as_array().unwrap() {
        assert_eq!(entry["patient_id"], "P1");
        assert_eq!(entry["study_instance_uid"], "1.2.3");
    }
    assert_eq!(body["last"], 6);
    assert_eq!(body["done"], true);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_series_level_without_since_establishes_a_cursor() {
    let (base, handle, _dir, _store) = start_archive_server(true, true).await;
    stow_instance(&base, "1.2.3", "1.2.3.4", "1.2.3.4.5", Some("P1")).await;
    changes_when_settled(&base, "since=0&level=series", 1).await;

    let (status, body) = get_json(format!("{base}/dicomweb/changes?level=series")).await;
    assert_eq!(status, 200);
    assert!(body["series"].as_array().unwrap().is_empty(), "no history is replayed");
    assert_eq!(body["last"], 1, "the cursor is still handed out");
    handle.abort();
}


#[tokio::test(flavor = "multi_thread")]
async fn changes_reports_a_delete() {
    let (base, handle, _dir, _store) = start_archive_server(true, true).await;
    stow_instance(&base, "1.2.3", "1.2.3.4", "1.2.3.4.5", Some("P4711")).await;
    changes_when_settled(&base, "since=0", 1).await;

    let resp = client().delete(format!("{base}/dicomweb/studies/1.2.3")).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let body = changes_when_settled(&base, "since=1", 1).await;
    let entry = &body["changes"][0];
    assert_eq!(entry["type"], "Deleted");
    assert_eq!(entry["patient_id"], "P4711");
    assert_eq!(entry["study_instance_uid"], "1.2.3");
    assert!(entry["series_instance_uid"].is_null(), "a study scope names no series");
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_rejects_unparseable_parameters() {
    let (base, handle, _dir, _store) = start_archive_server(true, true).await;
    // `level=series` was invalid when only two levels existed; `study` stands in
    // as a level that is still not a level.
    for query in ["since=abc", "since=-1", "limit=0", "limit=x", "level=study"] {
        let resp = client()
            .get(format!("{base}/dicomweb/changes?{query}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 400, "'{query}' must be rejected");
    }
    handle.abort();
}

// ── Advertisement tracks reality ─────────────────────────────────────────────

async fn capabilities(base: &str) -> serde_json::Value {
    let resp = client()
        .request(reqwest::Method::OPTIONS, format!("{base}/dicomweb"))
        .header("Accept", "application/dicom+json")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    resp.json().await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_is_advertised_exactly_when_it_is_served() {
    // Advertising a route that is not registered — or registering one that is
    // not advertised — is the failure a refactor reintroduces, so both halves
    // are asserted together.
    let (base, handle, _dir, _store) = start_archive_server(true, true).await;
    let caps = capabilities(&base).await;
    let params = caps["changes"]["CHANGES-RS"]["queryParameters"].as_array().unwrap();
    assert!(params.iter().any(|p| p == "level"), "queryParameters must be self-describing");
    // Every advertised level must actually be accepted: a client feature-tests
    // against this list, so a name here that the handler rejects is a 400 the
    // client cannot predict.
    let levels = caps["changes"]["CHANGES-RS"]["levels"].as_array().unwrap();
    assert!(levels.iter().any(|l| l == "series"), "levels must advertise 'series'");
    for level in levels {
        let level = level.as_str().unwrap();
        let (status, body) =
            get_json(format!("{base}/dicomweb/changes?since=0&level={level}")).await;
        assert_eq!(status, 200, "advertised level '{level}' was rejected: {body}");
    }
    let (status, _) = get_json(format!("{base}/dicomweb/changes")).await;
    assert_eq!(status, 200, "an advertised feed must answer");
    handle.abort();

    let (base, handle, _dir, _store) = start_archive_server(true, false).await;
    let caps = capabilities(&base).await;
    assert!(caps.get("changes").is_none(), "a disabled feed must not be advertised");
    assert!(caps.get("studies").is_some(), "the rest of the document is unchanged");
    let (status, _) = get_json(format!("{base}/dicomweb/changes")).await;
    assert_eq!(status, 404, "an unadvertised feed must 404");
    handle.abort();
}

#[tokio::test]
async fn changes_is_absent_and_404s_on_a_non_archive_backend() {
    let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
    let caps = capabilities(&base).await;
    assert!(caps.get("changes").is_none(), "a proxy backend observes no changes");
    let (status, _) = get_json(format!("{base}/dicomweb/changes")).await;
    assert_eq!(status, 404);
    handle.abort();
}

#[tokio::test]
async fn capabilities_alias_returns_the_same_document_as_options() {
    let (base, handle, _) = start_test_server(true, vec![], vec![]).await;
    let (status, body) = get_json(format!("{base}/dicomweb/capabilities")).await;
    assert_eq!(status, 200);
    assert_eq!(body, capabilities(&base).await);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_reports_truncated_when_retention_passed_the_cursor() {
    let (base, handle, _dir, store) = start_archive_server(true, true).await;
    for i in 0..3 {
        stow_instance(&base, "1.2.3", "1.2.3.4", &format!("1.2.3.4.{i}"), Some("P1")).await;
    }
    changes_when_settled(&base, "since=0", 3).await;

    // Keep only the newest entry: seqs 1 and 2 are gone.
    tokio::task::block_in_place(|| store.prune_changes(1).unwrap());

    let (status, body) = get_json(format!("{base}/dicomweb/changes?since=1")).await;
    assert_eq!(status, 200);
    assert_eq!(body["truncated"], true, "a cursor below the retained window has lost changes");

    // A cursor that lost nothing must not be told to refresh.
    let (_, body) = get_json(format!("{base}/dicomweb/changes?since=2")).await;
    assert_eq!(body["truncated"], false);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_reports_truncated_when_the_recorder_dropped_events() {
    // A lagging recorder loses changes just as retention does, and must reach
    // the client as the same signal — otherwise the gap is invisible.
    let (base, handle, _dir, store) = start_archive_server(true, true).await;
    stow_instance(&base, "1.2.3", "1.2.3.4", "1.2.3.4.5", Some("P1")).await;
    changes_when_settled(&base, "since=0", 1).await;

    tokio::task::block_in_place(|| {
        store
            .record_changes(&[crate::archive::NewChange {
                change_type: crate::archive::CHANGE_LAGGED,
                ..Default::default()
            }])
            .unwrap()
    });

    let (_, body) = get_json(format!("{base}/dicomweb/changes?since=0")).await;
    assert_eq!(body["truncated"], true);
    // The marker is past a cursor already beyond it.
    let (_, body) = get_json(format!("{base}/dicomweb/changes?since=2")).await;
    assert_eq!(body["truncated"], false);
    handle.abort();
}

// ── Disabled services ────────────────────────────────────────────────────────

fn test_backend() -> Backend {
    Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(vec![])),
        find_fail: false,
        retrieve_result: Arc::new(Mutex::new(vec![])),
        store_calls: Arc::new(Mutex::new(vec![])),
        retrieve_stream: Arc::new(Mutex::new(None)),
        retrieve_options: Default::default(),
        inventory: None,
    }
}

#[tokio::test]
async fn a_disabled_service_is_answered_like_a_server_without_it() {
    let (base, handle) = start_server_disabling(test_backend(), vec![DicomWebService::Stow]).await;
    let studies = format!("{base}/dicomweb/studies");

    // QIDO-RS shares the path, so STOW-RS is a method not allowed there.
    let stow = client().post(&studies).send().await.unwrap();
    assert_eq!(stow.status().as_u16(), 405);
    let qido = client().get(&studies).send().await.unwrap();
    assert_eq!(qido.status().as_u16(), 200);

    let options = client().request(reqwest::Method::OPTIONS, &studies).send().await.unwrap();
    let allow = options.headers().get("allow").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    assert_eq!(allow, "GET, OPTIONS");

    let caps: serde_json::Value =
        client().get(format!("{base}/dicomweb/capabilities")).send().await.unwrap().json().await.unwrap();
    assert!(caps["studies"].get("STOW-RS").is_none(), "{caps}");
    assert!(caps["studies"].get("QIDO-RS").is_some(), "{caps}");
    handle.abort();
}

#[tokio::test]
async fn a_path_left_without_services_is_not_there_at_all() {
    let disabled = vec![DicomWebService::Qido, DicomWebService::Stow, DicomWebService::SendRs];
    let (base, handle) = start_server_disabling(test_backend(), disabled).await;
    for (method, url) in [
        (reqwest::Method::GET, format!("{base}/dicomweb/studies")),
        (reqwest::Method::OPTIONS, format!("{base}/dicomweb/studies")),
        (reqwest::Method::GET, format!("{base}/dicomweb/studies/1.2.3/series")),
        (reqwest::Method::POST, format!("{base}/dicomweb/studies/send-requests/1.2.3.tx.0")),
    ] {
        let resp = client().request(method.clone(), &url).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 404, "{method} {url}");
    }
    handle.abort();
}

#[tokio::test]
async fn retrieve_resources_without_wado_offer_only_what_is_left() {
    let (base, handle) = start_server_disabling(test_backend(), vec![DicomWebService::Wado]).await;
    let study = format!("{base}/dicomweb/studies/1.2.3");
    let get = client().get(&study).send().await.unwrap();
    assert_eq!(get.status().as_u16(), 405, "DELETE keeps the path registered");
    let options = client().request(reqwest::Method::OPTIONS, &study).send().await.unwrap();
    let allow = options.headers().get("allow").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    assert_eq!(allow, "OPTIONS", "deletion is off in the test state too");
    handle.abort();
}
