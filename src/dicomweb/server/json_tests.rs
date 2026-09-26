//! Server tests for plan 28: WADO-RS metadata, bulk data, frames, CORS, the
//! DICOMweb backend pass-through and JSON STOW-RS.

use std::net::SocketAddr;
use std::sync::Arc;

use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::app_state::AppState;
use crate::archive::ArchiveStore;
use crate::backend::Backend;
use crate::dicomweb::part10_read::tests::{image, native_pixels, CT};
use crate::tui::state::{GatewayConfig, GatewayState};

use super::build_router;

const EXPLICIT: &str = "1.2.840.10008.1.2.1";
const JLS: &str = "1.2.840.10008.1.2.4.80";
const PIXEL_DATA: Tag = Tag(0x7FE0, 0x0010);

fn gateway() -> Arc<GatewayState> {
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

async fn serve(state: AppState) -> (String, tokio::task::JoinHandle<()>) {
    let router = build_router(Arc::new(state), "/dicomweb", None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let handle = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
    });
    (base, handle)
}

struct Archive {
    base: String,
    handle: tokio::task::JoinHandle<()>,
    store: Arc<ArchiveStore>,
    _dir: tempfile::TempDir,
}

impl Drop for Archive {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn archive_with(configure: impl FnOnce(AppState) -> AppState) -> Archive {
    let dir = tempfile::TempDir::new().unwrap();
    let store = Arc::new(ArchiveStore::open(dir.path().to_path_buf()).unwrap());
    let state = configure(AppState::new(Backend::LocalArchive(Arc::clone(&store)), gateway(), None, 3600));
    let (base, handle) = serve(state).await;
    Archive { base, handle, store, _dir: dir }
}

async fn archive() -> Archive {
    archive_with(|s| s).await
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

/// Encode `obj` as a Part-10 file in `ts`.
fn part10(obj: &InMemDicomObject, ts: &str) -> Vec<u8> {
    use dicom_object::meta::FileMetaTableBuilder;
    let sop = obj.element(Tag(0x0008, 0x0018)).unwrap().to_str().unwrap().to_string();
    let file = obj
        .clone()
        .with_meta(
            FileMetaTableBuilder::new()
                .media_storage_sop_class_uid(CT)
                .media_storage_sop_instance_uid(sop)
                .transfer_syntax(ts),
        )
        .unwrap();
    let mut out = Vec::new();
    file.write_all(&mut out).unwrap();
    out
}

async fn stow(base: &str, files: &[Vec<u8>]) {
    let boundary = "B0undary";
    let mut body = Vec::new();
    for f in files {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").as_bytes());
        body.extend_from_slice(f);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let resp = client()
        .post(format!("{base}/dicomweb/studies"))
        .header("Content-Type", format!("multipart/related; type=\"application/dicom\"; boundary={boundary}"))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{}", resp.text().await.unwrap());
}

/// A native 3-frame image and a single-frame JPEG-LS one, in series 1.2.3.4.
async fn stow_fixtures(base: &str) {
    let mut native = image("1.1", 3);
    native.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(native_pixels(3))));
    let mut jls = image("1.2", 1);
    jls.put(crate::dicomweb::part10_read::encapsulated(vec![b"\xFF\xD8jls!".to_vec()], vec![]));
    stow(base, &[part10(&native, EXPLICIT), part10(&jls, JLS)]).await;
}

const SERIES: &str = "/dicomweb/studies/1.2.3/series/1.2.3.4";

/// Split a multipart body into (part headers, part body).
fn parts(content_type: &str, body: &[u8]) -> Vec<(String, Vec<u8>)> {
    let boundary = content_type.split("boundary=").nth(1).unwrap().trim_matches('"');
    let delim = format!("--{boundary}");
    let text = body.to_vec();
    let mut out = Vec::new();
    let mut rest = &text[..];
    while let Some(start) = find(rest, delim.as_bytes()) {
        rest = &rest[start + delim.len()..];
        if rest.starts_with(b"--") {
            break;
        }
        let head_end = find(rest, b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&rest[2..head_end]).to_string();
        let len: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let data = rest[head_end + 4..head_end + 4 + len].to_vec();
        out.push((head, data));
        rest = &rest[head_end + 4 + len..];
    }
    out
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

// ── Metadata ─────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn series_metadata_is_dicom_json_with_bulk_data_uris_on_the_request_host() {
    let a = archive().await;
    stow_fixtures(&a.base).await;
    let resp = client().get(format!("{}{SERIES}/metadata", a.base)).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["content-type"], "application/dicom+json");
    let json: serde_json::Value = resp.json().await.unwrap();
    let items = json.as_array().unwrap();
    assert_eq!(items.len(), 2);
    let native = items.iter().find(|i| i["00080018"]["Value"][0] == "1.1").unwrap();
    assert_eq!(native["00100010"]["Value"][0]["Alphabetic"], "Doe^Jane");
    assert_eq!(native["00280008"]["Value"][0], 3);
    let uri = native["7FE00010"]["BulkDataURI"].as_str().unwrap();
    assert_eq!(uri, format!("{}{SERIES}/instances/1.1/bulkdata/7FE00010", a.base));

    // The URI answers with the pixel data.
    let resp = client().get(uri).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp.headers()["content-type"].to_str().unwrap().to_string();
    assert!(ct.starts_with("multipart/related; type=\"application/octet-stream\""), "{ct}");
    let got = parts(&ct, &resp.bytes().await.unwrap());
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].1, native_pixels(3));
    assert!(got[0].0.contains("transfer-syntax=1.2.840.10008.1.2.1"), "{}", got[0].0);
}

#[tokio::test(flavor = "multi_thread")]
async fn study_and_instance_metadata_and_an_empty_scope() {
    let a = archive().await;
    stow_fixtures(&a.base).await;
    let study: serde_json::Value = client().get(format!("{}/dicomweb/studies/1.2.3/metadata", a.base))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(study.as_array().unwrap().len(), 2);
    let one: serde_json::Value = client().get(format!("{}{SERIES}/instances/1.2/metadata", a.base))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(one.as_array().unwrap().len(), 1);
    let none = client().get(format!("{}/dicomweb/studies/9.9/metadata", a.base)).send().await.unwrap();
    assert_eq!(none.status(), 204);
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata_is_json_only() {
    let a = archive().await;
    stow_fixtures(&a.base).await;
    let resp = client()
        .get(format!("{}{SERIES}/metadata", a.base))
        .header("Accept", "application/dicom+xml")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 406);
}

#[tokio::test(flavor = "multi_thread")]
async fn public_url_is_the_base_of_bulk_data_uris() {
    let a = archive_with(|s| s.with_public_url(Some("https://pacs.example.org/dw/".into()))).await;
    stow_fixtures(&a.base).await;
    let json: serde_json::Value = client().get(format!("{}{SERIES}/instances/1.1/metadata", a.base))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(
        json[0]["7FE00010"]["BulkDataURI"],
        "https://pacs.example.org/dw/studies/1.2.3/series/1.2.3.4/instances/1.1/bulkdata/7FE00010"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_error_after_the_first_instance_truncates_the_array() {
    let a = archive().await;
    stow_fixtures(&a.base).await;
    // The second instance's file goes missing behind the index's back.
    let rows = a.store.get_instance("1.2").unwrap();
    std::fs::remove_file(&rows[0].file_path).unwrap();
    let resp = client().get(format!("{}{SERIES}/metadata", a.base)).send().await.unwrap();
    assert_eq!(resp.status(), 200, "the first instance commits the status");
    let body = resp.text().await.unwrap_or_default();
    assert!(body.starts_with('['));
    assert!(!body.ends_with(']'), "no closing bracket: {body}");
    assert!(serde_json::from_str::<serde_json::Value>(&body).is_err());
}

// ── Frames and bulk data ─────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn native_frames_are_sliced_from_the_pixel_data() {
    let a = archive().await;
    stow_fixtures(&a.base).await;
    let resp = client().get(format!("{}{SERIES}/instances/1.1/frames/3,1", a.base)).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp.headers()["content-type"].to_str().unwrap().to_string();
    let got = parts(&ct, &resp.bytes().await.unwrap());
    assert_eq!(got.iter().map(|p| p.1.clone()).collect::<Vec<_>>(), vec![vec![3u8; 8], vec![1u8; 8]]);

    // The bare type is sent bare.
    let resp = client()
        .get(format!("{}{SERIES}/instances/1.1/frames/2", a.base))
        .header("Accept", "application/octet-stream")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp.headers()["content-type"].to_str().unwrap().starts_with("application/octet-stream"));
    assert_eq!(resp.bytes().await.unwrap().as_ref(), &[2u8; 8]);
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_frames_paths_and_instances_are_refused() {
    let a = archive().await;
    stow_fixtures(&a.base).await;
    let status = |url: String| async move { client().get(url).send().await.unwrap().status().as_u16() };
    assert_eq!(status(format!("{}{SERIES}/instances/1.1/frames/0", a.base)).await, 400);
    assert_eq!(status(format!("{}{SERIES}/instances/1.1/frames/4", a.base)).await, 404);
    assert_eq!(status(format!("{}{SERIES}/instances/9.9/frames/1", a.base)).await, 404);
    assert_eq!(status(format!("{}/dicomweb/studies/1.2.3/series/other/instances/1.1/frames/1", a.base)).await, 404);
    assert_eq!(status(format!("{}{SERIES}/instances/1.1/bulkdata/00100010", a.base)).await, 404);
    assert_eq!(status(format!("{}{SERIES}/instances/1.1/bulkdata/not-a-tag", a.base)).await, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn compressed_frames_are_sent_as_stored_or_not_at_all() {
    let a = archive().await;
    stow_fixtures(&a.base).await;
    let url = format!("{}{SERIES}/instances/1.2/frames/1", a.base);
    // Octet-stream without a syntax is Explicit VR LE, which the gateway cannot make.
    let resp = client()
        .get(&url)
        .header("Accept", "multipart/related; type=\"application/octet-stream\"")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 406);
    assert!(resp.text().await.unwrap().contains(JLS), "the body names the stored syntax");

    for accept in [
        "*/*",
        "multipart/related; type=\"application/octet-stream\"; transfer-syntax=*",
        "multipart/related; type=\"image/jls\"",
    ] {
        let resp = client().get(&url).header("Accept", accept).send().await.unwrap();
        assert_eq!(resp.status(), 200, "{accept}");
        let ct = resp.headers()["content-type"].to_str().unwrap().to_string();
        let got = parts(&ct, &resp.bytes().await.unwrap());
        assert!(got[0].0.contains(&format!("transfer-syntax={JLS}")), "{}", got[0].0);
        assert_eq!(&got[0].1[..6], b"\xFF\xD8jls!");
    }
}

// ── Capabilities and CORS ────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn options_and_capabilities_list_the_new_resources() {
    let a = archive().await;
    let resp = client()
        .request(reqwest::Method::OPTIONS, format!("{}{SERIES}/metadata", a.base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["allow"], "GET, OPTIONS");
    let caps: serde_json::Value = client().get(format!("{}/dicomweb/capabilities", a.base))
        .send().await.unwrap().json().await.unwrap();
    let resources = &caps["studies"]["WADO-RS"]["resources"];
    for r in ["metadata", "bulkdata", "frames"] {
        assert!(resources.as_array().unwrap().iter().any(|v| v == r), "{r}");
    }
}

async fn preflight(base: &str, origin: &str) -> reqwest::Response {
    client()
        .request(reqwest::Method::OPTIONS, format!("{base}{SERIES}/metadata"))
        .header("Origin", origin)
        .header("Access-Control-Request-Method", "GET")
        .header("Access-Control-Request-Headers", "authorization")
        .send()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn cors_answers_listed_origins_only() {
    let a = archive_with(|s| s.with_cors_allowed_origins(vec!["http://viewer:3000".into()])).await;
    let ok = preflight(&a.base, "http://viewer:3000").await;
    assert_eq!(ok.headers()["access-control-allow-origin"], "http://viewer:3000");
    assert!(ok.headers()["access-control-allow-headers"].to_str().unwrap().contains("authorization"));
    let other = preflight(&a.base, "http://evil:3000").await;
    assert!(other.headers().get("access-control-allow-origin").is_none());

    let get = client().get(format!("{}/dicomweb/studies", a.base)).header("Origin", "http://viewer:3000").send().await.unwrap();
    assert_eq!(get.headers()["access-control-allow-origin"], "http://viewer:3000");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_origins_there_are_no_cors_headers() {
    let a = archive().await;
    let resp = preflight(&a.base, "http://viewer:3000").await;
    assert!(resp.headers().get("access-control-allow-origin").is_none());
}

// ── DICOMweb backend pass-through ────────────────────────────────────────────

fn dicomweb_state(base_url: &str) -> AppState {
    // As main.rs runs a relay: the token is passed on, not checked.
    AppState::new(dicomweb_backend(base_url, Default::default()), gateway(), None, 3600).with_enforce_auth(false)
}

fn dicomweb_backend(base_url: &str, encoding: crate::config::BackendEncoding) -> Backend {
    let cfg = crate::config::DicomWebConfig {
        base_url: base_url.to_string(),
        use_tls: Some(false),
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        auth_token: None,
        parallel_retrieve_threshold: None,
        max_parallel_connections: 20,
        acquire_timeout_secs: 300,
        disabled_services: Vec::new(),
        encoding,
    };
    let http = crate::dicomweb::client::build_http_client(&cfg).unwrap();
    use crate::dicomweb::client::{qido::QidoClient, stow::StowClient, wado::WadoClient};
    let backend = Backend::DicomWeb {
        config: Arc::new(cfg.clone()),
        qido: Arc::new(QidoClient::with_client(&cfg, http.clone())),
        wado: Arc::new(WadoClient::with_client(&cfg, http.clone())),
        stow: Arc::new(StowClient::with_client(&cfg, http.clone())),
        http,
        retrieve_pool: crate::limits::FairPool::new(20, cfg.acquire_timeout()),
        listings: Default::default(),
    };
    backend
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dicomweb_backends_metadata_is_passed_through_via_the_gateway() {
    let pacs = MockServer::start().await;
    let pacs_base = format!("{}/dw", pacs.uri());
    let metadata = serde_json::json!([{
        "00080018": {"vr": "UI", "Value": ["1.1"]},
        "7FE00010": {"vr": "OW", "BulkDataURI": format!("{pacs_base}/studies/1/series/2/instances/1.1/bulk/7fe00010")},
        "00091010": {"vr": "OB", "BulkDataURI": "https://storage.example.com/blob/42"}
    }]);
    Mock::given(method("GET"))
        .and(path("/dw/studies/1/series/2/metadata"))
        .and(header("authorization", "Bearer tok"))
        .respond_with(ResponseTemplate::new(200).set_body_json(metadata))
        .mount(&pacs)
        .await;
    Mock::given(method("GET"))
        .and(path("/dw/studies/1/series/2/instances/1.1/bulk/7fe00010"))
        .and(header("authorization", "Bearer tok"))
        .respond_with(ResponseTemplate::new(200).insert_header("content-type", "application/octet-stream").set_body_bytes(vec![7u8; 4]))
        .mount(&pacs)
        .await;
    Mock::given(method("GET"))
        .and(path("/dw/studies/1/series/2/instances/1.1/frames/1"))
        .respond_with(ResponseTemplate::new(200).insert_header("content-type", "image/jls").set_body_bytes(b"jls".to_vec()))
        .mount(&pacs)
        .await;

    let (base, handle) = serve(dicomweb_state(&pacs_base)).await;
    let resp = client()
        .get(format!("{base}/dicomweb/studies/1/series/2/metadata"))
        .bearer_auth("tok")
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let text = resp.text().await.unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{status} {text:?}: {e}"));
    let relayed = json[0]["7FE00010"]["BulkDataURI"].as_str().unwrap();
    assert_eq!(relayed, format!("{base}/dicomweb/bulkdata-relay/studies/1/series/2/instances/1.1/bulk/7fe00010"));
    assert_eq!(json[0]["00091010"]["BulkDataURI"], "https://storage.example.com/blob/42", "other origins untouched");

    let resp = client().get(relayed).bearer_auth("tok").send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["content-type"], "application/octet-stream");
    assert_eq!(resp.bytes().await.unwrap().as_ref(), &[7u8; 4]);

    let frames = client().get(format!("{base}/dicomweb/studies/1/series/2/instances/1.1/frames/1")).send().await.unwrap();
    assert_eq!(frames.headers()["content-type"], "image/jls");

    let climb = client().get(format!("{base}/dicomweb/bulkdata-relay/a//b")).send().await.unwrap();
    assert_eq!(climb.status(), 400);
    handle.abort();
}

// ── JSON STOW-RS ─────────────────────────────────────────────────────────────

/// A multipart body: the JSON array first, then `(Content-Location, type, bytes)` parts.
fn json_stow_body(datasets: serde_json::Value, bulk: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"--J\r\nContent-Type: application/dicom+json\r\n\r\n");
    body.extend_from_slice(datasets.to_string().as_bytes());
    body.extend_from_slice(b"\r\n");
    for (location, media, bytes) in bulk {
        body.extend_from_slice(format!("--J\r\nContent-Type: {media}\r\nContent-Location: {location}\r\n\r\n").as_bytes());
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--J--\r\n");
    body
}

async fn json_stow(base: &str, body: Vec<u8>) -> (u16, serde_json::Value) {
    let resp = client()
        .post(format!("{base}/dicomweb/studies"))
        .header("Content-Type", "multipart/related; type=\"application/dicom+json\"; boundary=J")
        .body(body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
}

fn ct_dataset(sop: &str, pixel_uri: &str, frames: u32) -> serde_json::Value {
    serde_json::json!({
        "00080016": {"vr": "UI", "Value": [CT]},
        "00080018": {"vr": "UI", "Value": [sop]},
        "0020000D": {"vr": "UI", "Value": ["7.7"]},
        "0020000E": {"vr": "UI", "Value": ["7.7.1"]},
        "00100010": {"vr": "PN", "Value": [{"Alphabetic": "Ødegård^Åse"}]},
        "00280002": {"vr": "US", "Value": [1]},
        "00280008": {"vr": "IS", "Value": [frames]},
        "00280010": {"vr": "US", "Value": [2]},
        "00280011": {"vr": "US", "Value": [2]},
        "00280100": {"vr": "US", "Value": [16]},
        "7FE00010": {"vr": "OW", "BulkDataURI": pixel_uri}
    })
}

/// The stored instance, retrieved as binary and decoded.
async fn retrieve_stored(base: &str, series: &str, sop: &str) -> dicom_object::DefaultDicomObject {
    let resp = client()
        .get(format!("{base}/dicomweb/studies/7.7/series/{series}/instances/{sop}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp.headers()["content-type"].to_str().unwrap().to_string();
    let body = resp.bytes().await.unwrap();
    let delim = format!("--{}", ct.split("boundary=").nth(1).unwrap().trim_matches('"'));
    let start = find(&body, b"\r\n\r\n").unwrap() + 4;
    let end = start + find(&body[start..], delim.as_bytes()).unwrap() - 2;
    dicom_object::from_reader(std::io::Cursor::new(&body[start + 128..end])).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_native_json_instance_is_stored_as_explicit_little_endian_utf8() {
    let a = archive().await;
    let body = json_stow_body(
        serde_json::json!([ct_dataset("7.7.1.1", "pixels/1", 2)]),
        &[("pixels/1", "application/octet-stream", &native_pixels(2))],
    );
    let (status, response) = json_stow(&a.base, body).await;
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["00081199"]["Value"][0]["00081155"]["Value"][0], "7.7.1.1");
    assert!(response["00081190"]["Value"][0].as_str().unwrap().ends_with("/dicomweb/studies/7.7"));

    let stored = retrieve_stored(&a.base, "7.7.1", "7.7.1.1").await;
    assert_eq!(stored.meta().transfer_syntax(), EXPLICIT);
    assert_eq!(stored.element(Tag(0x0008, 0x0005)).unwrap().to_str().unwrap(), "ISO_IR 192");
    assert_eq!(stored.element(Tag(0x0010, 0x0010)).unwrap().to_str().unwrap(), "Ødegård^Åse");
    assert_eq!(stored.element(PIXEL_DATA).unwrap().to_bytes().unwrap().as_ref(), native_pixels(2).as_slice());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_compressed_json_instance_keeps_its_syntax() {
    let a = archive().await;
    let frame = b"\xFF\xD8compressed-frame";
    let body = json_stow_body(
        serde_json::json!([ct_dataset("7.7.1.2", "http://elsewhere/pixels", 1)]),
        &[("http://elsewhere/pixels", "image/jls", frame)],
    );
    let (status, response) = json_stow(&a.base, body).await;
    assert_eq!(status, 200, "{response}");
    let stored = retrieve_stored(&a.base, "7.7.1", "7.7.1.2").await;
    assert_eq!(stored.meta().transfer_syntax(), JLS);

    let resp = client()
        .get(format!("{}/dicomweb/studies/7.7/series/7.7.1/instances/7.7.1.2/frames/1", a.base))
        .header("Accept", "multipart/related; type=\"image/jls\"")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let ct = resp.headers()["content-type"].to_str().unwrap().to_string();
    let got = parts(&ct, &resp.bytes().await.unwrap());
    assert_eq!(&got[0].1[..frame.len()], frame);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_rt_struct_without_bulk_data_is_stored() {
    let a = archive().await;
    let rtstruct = serde_json::json!([{
        "00080016": {"vr": "UI", "Value": ["1.2.840.10008.5.1.4.1.1.481.3"]},
        "00080018": {"vr": "UI", "Value": ["7.7.2.1"]},
        "0020000D": {"vr": "UI", "Value": ["7.7"]},
        "0020000E": {"vr": "UI", "Value": ["7.7.2"]},
        "30060039": {"vr": "SQ", "Value": [{
            "30060040": {"vr": "SQ", "Value": [{
                "30060050": {"vr": "DS", "Value": [1.5, 2.25, -3]}
            }]}
        }]}
    }]);
    let (status, response) = json_stow(&a.base, json_stow_body(rtstruct, &[])).await;
    assert_eq!(status, 200, "{response}");
    let stored = retrieve_stored(&a.base, "7.7.2", "7.7.2.1").await;
    let contour = &stored.element(Tag(0x3006, 0x0039)).unwrap().items().unwrap()[0]
        .element(Tag(0x3006, 0x0040)).unwrap().items().unwrap()[0];
    assert_eq!(contour.element(Tag(0x3006, 0x0050)).unwrap().to_str().unwrap(), "1.5\\2.25\\-3");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_bulk_part_fails_its_instance_alone() {
    let a = archive().await;
    let body = json_stow_body(
        serde_json::json!([ct_dataset("7.7.1.3", "pixels/3", 1), ct_dataset("7.7.1.4", "pixels/missing", 1)]),
        &[("pixels/3", "application/octet-stream", &native_pixels(1))],
    );
    let (status, response) = json_stow(&a.base, body).await;
    assert_eq!(status, 202, "{response}");
    assert_eq!(response["00081199"]["Value"][0]["00081155"]["Value"][0], "7.7.1.3");
    let failed = &response["00081198"]["Value"][0];
    assert_eq!(failed["00081155"]["Value"][0], "7.7.1.4");
    assert_eq!(failed["00081150"]["Value"][0], CT);
    assert_eq!(failed["00081197"]["Value"][0], 0xC000);

    let (status, response) = json_stow(
        &a.base,
        json_stow_body(serde_json::json!([ct_dataset("7.7.1.5", "nowhere", 1)]), &[]),
    )
    .await;
    assert_eq!(status, 409, "none stored: {response}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stow_refuses_xml_parts() {
    let a = archive().await;
    let resp = client()
        .post(format!("{}/dicomweb/studies", a.base))
        .header("Content-Type", "multipart/related; type=\"application/dicom+xml\"; boundary=J")
        .body("--J--\r\n")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 415);
}

// ── [frontend.dicomweb] encoding ─────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn a_binary_only_frontend_offers_no_json() {
    use crate::config::FrontendEncoding;
    let a = archive_with(|s| s.with_encoding(FrontendEncoding::Binary)).await;
    stow_fixtures(&a.base).await;
    let status = |url: String| async move { client().get(url).send().await.unwrap().status().as_u16() };
    assert_eq!(status(format!("{}{SERIES}/metadata", a.base)).await, 404);
    assert_eq!(status(format!("{}{SERIES}/instances/1.1/frames/1", a.base)).await, 404);
    assert_eq!(status(format!("{}{SERIES}/instances/1.1", a.base)).await, 200);
    let (json_status, _) = json_stow(&a.base, json_stow_body(serde_json::json!([ct_dataset("7.7.1.9", "p", 1)]), &[])).await;
    assert_eq!(json_status, 415);
    let caps: serde_json::Value = client().get(format!("{}/dicomweb/capabilities", a.base))
        .send().await.unwrap().json().await.unwrap();
    assert!(!caps["studies"]["WADO-RS"]["resources"].as_array().unwrap().iter().any(|r| r == "metadata"));
    assert!(!caps.to_string().contains("dicom+json\\\""), "no JSON STOW or metadata type advertised: {caps}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_json_only_frontend_refuses_part10() {
    use crate::config::FrontendEncoding;
    let a = archive_with(|s| s.with_encoding(FrontendEncoding::Json)).await;
    // Binary STOW is refused, JSON STOW stores.
    let native = {
        let mut obj = image("1.1", 1);
        obj.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(native_pixels(1))));
        part10(&obj, EXPLICIT)
    };
    let boundary = "B0undary";
    let mut body = format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").into_bytes();
    body.extend_from_slice(&native);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let resp = client()
        .post(format!("{}/dicomweb/studies", a.base))
        .header("Content-Type", format!("multipart/related; type=\"application/dicom\"; boundary={boundary}"))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 415);
    let (status, response) = json_stow(
        &a.base,
        json_stow_body(serde_json::json!([ct_dataset("7.7.1.1", "px", 1)]), &[("px", "application/octet-stream", &native_pixels(1))]),
    )
    .await;
    assert_eq!(status, 200, "{response}");
    let base = format!("{}/dicomweb/studies/7.7/series/7.7.1", a.base);
    assert_eq!(client().get(format!("{base}/instances/7.7.1.1")).send().await.unwrap().status(), 406);
    assert_eq!(client().get(format!("{base}/metadata")).send().await.unwrap().status(), 200);
}

// ── [dicomweb] encoding = "json" ─────────────────────────────────────────────

/// A DICOMweb backend speaking JSON, pointed at an archive frontend: an
/// instance stored through it and retrieved back is the dataset that went in.
#[tokio::test(flavor = "multi_thread")]
async fn a_json_dicomweb_backend_stores_and_retrieves_through_metadata_and_bulk_data() {
    use crate::backend::{BackendTrait, InstanceId};
    let a = archive().await;
    let backend = &dicomweb_backend(&format!("{}/dicomweb", a.base), crate::config::BackendEncoding::Json);

    // A multi-frame native image and a JPEG-LS one, stored as JSON.
    let mut native = image("1.1", 3);
    native.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(native_pixels(3))));
    let mut jls = image("1.2", 1);
    jls.put(crate::dicomweb::part10_read::encapsulated(vec![b"\xFF\xD8jls!".to_vec()], vec![]));
    for (obj, ts) in [(&native, EXPLICIT), (&jls, JLS)] {
        let file = part10(obj, ts);
        let instance = crate::dicomweb::part10::parse_part(file.into()).unwrap();
        backend.store(&instance, None).await.unwrap();
    }
    // The archive got them as JSON STOW: native as Explicit LE, JPEG-LS kept.
    let rows = a.store.get_instances_for_series("1.2.3.4").unwrap();
    let mut syntaxes: Vec<_> = rows.iter().map(|r| (r.sop_instance_uid.clone(), r.transfer_syntax.clone())).collect();
    syntaxes.sort();
    assert_eq!(syntaxes, [("1.1".to_string(), EXPLICIT.to_string()), ("1.2".to_string(), JLS.to_string())]);

    let id = InstanceId::Series { study_uid: "1.2.3".into(), series_uid: "1.2.3.4".into() };
    let mut rx = backend.retrieve(&id, None, &Default::default()).await.unwrap();
    let mut got = Vec::new();
    while let Some(item) = rx.recv().await {
        got.push(item.unwrap());
    }
    got.sort_by(|x, y| x.sop_instance_uid.cmp(&y.sop_instance_uid));
    assert_eq!(got.len(), 2);
    assert_eq!(got[1].transfer_syntax, JLS, "compressed pixel data keeps its syntax");
    let decode = |i: &crate::backend::InstanceData| {
        crate::dicomweb::part10_read::InstanceMeta::from_bytes(&i.payload.bytes().unwrap(), &i.transfer_syntax).unwrap()
    };
    let back = decode(&got[0]);
    assert_eq!(back.read_frames(&[2]).unwrap().parts[0][0].bytes().unwrap().as_ref(), &[2u8; 8]);
    assert_eq!(back.uid(Tag(0x0010, 0x0010)).as_deref(), Some("Doe^Jane"));
    let frame = decode(&got[1]).read_frames(&[1]).unwrap().parts[0][0].bytes().unwrap();
    assert_eq!(&frame[..6], b"\xFF\xD8jls!");
}
