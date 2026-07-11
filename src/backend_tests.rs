use std::sync::Arc;

use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;
use wiremock::matchers::{header_regex, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::archive::ArchiveStore;
use crate::config::DicomWebConfig;
use crate::dicomweb::client::{qido::QidoClient, stow::StowClient, wado::WadoClient};

use super::{Backend, BackendTrait, FindQuery, InstanceData, InstanceId};

// ── Shared helpers ────────────────────────────────────────────────────────

fn dw_cfg(base_url: String) -> DicomWebConfig {
    DicomWebConfig {
        base_url,
        use_tls: Some(false),
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        parallel_retrieve_threshold: None,
        max_parallel_connections: 20,
    }
}

fn dicomweb_backend(cfg: &DicomWebConfig) -> Backend {
    let http = crate::dicomweb::client::build_http_client(cfg).unwrap();
    Backend::DicomWeb {
        config: Arc::new(cfg.clone()),
        qido: Arc::new(QidoClient::with_client(cfg, http.clone())),
        wado: Arc::new(WadoClient::with_client(cfg, http.clone())),
        stow: Arc::new(StowClient::with_client(cfg, http.clone())),
        http,
    }
}

/// Minimal dataset with the four mandatory UID tags.
fn minimal_obj() -> InMemDicomObject {
    let mut obj = InMemDicomObject::new_empty();
    for (tag, vr, val) in [
        (Tag(0x0008, 0x0016), VR::UI, "1.2.840.10008.5.1.4.1.1.2"),
        (Tag(0x0008, 0x0018), VR::UI, "1.2.3.4.5"),
        (Tag(0x0020, 0x000D), VR::UI, "1.2.3"),
        (Tag(0x0020, 0x000E), VR::UI, "1.2.3.4"),
    ] {
        obj.put(DataElement::new(tag, vr, PrimitiveValue::Str(val.to_string())));
    }
    obj
}

/// Serialize `minimal_obj()` to IMPLICIT_VR_LE bytes, wrapped in InstanceData.
fn minimal_instance() -> InstanceData {
    let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
    let mut bytes = Vec::new();
    minimal_obj().write_dataset_with_ts(&mut bytes, &ts).unwrap();
    InstanceData {
        sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
        sop_instance_uid: "1.2.3.4.5".to_string(),
        transfer_syntax: "1.2.840.10008.1.2".to_string(),
        bytes: bytes.into(),
    }
}

async fn archive_backend(dir: &std::path::Path) -> Backend {
    let path = dir.to_path_buf();
    let store = tokio::task::spawn_blocking(move || ArchiveStore::open(path))
        .await
        .unwrap()
        .unwrap();
    Backend::LocalArchive(Arc::new(store))
}

// ── LocalArchive ──────────────────────────────────────────────────────────

#[tokio::test]
async fn local_archive_echo_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let backend = archive_backend(dir.path()).await;
    backend.echo().await.unwrap();
}

#[tokio::test]
async fn local_archive_store_then_find_returns_study() {
    let dir = tempfile::tempdir().unwrap();
    let backend = archive_backend(dir.path()).await;

    backend.store(&minimal_instance(), None).await.unwrap();

    let query = FindQuery { level: "STUDY".to_string(), identifier: minimal_obj() };
    let results = backend.find(&query, None).await.unwrap();
    assert_eq!(results.len(), 1);
}

#[tokio::test]
async fn local_archive_store_then_retrieve_by_study_uid() {
    let dir = tempfile::tempdir().unwrap();
    let backend = archive_backend(dir.path()).await;

    let original = minimal_instance();
    backend.store(&original, None).await.unwrap();

    let id = InstanceId::Study { study_uid: "1.2.3".to_string() };
    let mut rx = backend.retrieve(&id, None).await.unwrap();
    let instance = rx.recv().await.unwrap().unwrap();
    assert_eq!(instance.sop_instance_uid, "1.2.3.4.5");
    // The archive now persists Part-10 on disk, but retrieval must hand back the
    // exact bare dataset bytes and transfer syntax that were stored (the message
    // representation), i.e. the wrap-on-write / strip-on-read is lossless.
    assert_eq!(instance.transfer_syntax, original.transfer_syntax);
    assert_eq!(instance.bytes, original.bytes);
    assert!(rx.recv().await.is_none());
}

// ── DicomWeb backend ──────────────────────────────────────────────────────

#[tokio::test]
async fn dicomweb_backend_echo_calls_health_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    dicomweb_backend(&dw_cfg(server.uri())).echo().await.unwrap();
}

#[tokio::test]
async fn dicomweb_backend_find_study_parses_qido_response() {
    let server = MockServer::start().await;
    let study_json = serde_json::json!([{
        "0020000D": {"vr": "UI", "Value": ["1.2.3"]},
        "00100010": {"vr": "PN", "Value": [{"Alphabetic": "Doe^John"}]}
    }]);
    Mock::given(method("GET"))
        .and(path("/studies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(study_json))
        .mount(&server)
        .await;

    let backend = dicomweb_backend(&dw_cfg(server.uri()));
    let query = FindQuery { level: "STUDY".to_string(), identifier: minimal_obj() };
    let results = backend.find(&query, None).await.unwrap();
    assert_eq!(results.len(), 1);
}

#[tokio::test]
async fn dicomweb_backend_retrieve_instance_calls_wado() {
    use dicom_object::{meta::FileMetaTableBuilder, FileDicomObject};

    let server = MockServer::start().await;
    let sop_uid = "1.2.3.4.5";
    let sop_class = "1.2.840.10008.5.1.4.1.1.2";

    let meta = FileMetaTableBuilder::new()
        .media_storage_sop_class_uid(sop_class)
        .media_storage_sop_instance_uid(sop_uid)
        .transfer_syntax("1.2.840.10008.1.2.1")
        .build()
        .unwrap();
    let file_obj = FileDicomObject::new_empty_with_meta(meta);
    let mut part_bytes = Vec::new();
    file_obj.write_all(&mut part_bytes).unwrap();

    let boundary = "test_bnd";
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Type: application/dicom\r\n\r\n");
    body.extend_from_slice(&part_bytes);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let ct = format!("multipart/related; type=\"application/dicom\"; boundary={boundary}");

    Mock::given(method("GET"))
        .and(path(format!("/studies/1.2.3/series/1.2.3.4/instances/{sop_uid}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, &ct))
        .mount(&server)
        .await;

    let backend = dicomweb_backend(&dw_cfg(server.uri()));
    let id = InstanceId::Instance {
        study_uid: "1.2.3".to_string(),
        series_uid: "1.2.3.4".to_string(),
        sop_uid: sop_uid.to_string(),
    };
    let mut rx = backend.retrieve(&id, None).await.unwrap();
    let instance = rx.recv().await.unwrap().unwrap();
    assert_eq!(instance.sop_instance_uid, sop_uid);
}

#[tokio::test]
async fn dicomweb_backend_store_posts_to_stow() {
    let server = MockServer::start().await;
    // Part framing and Part-10 wrapping are asserted in the stow.rs tests;
    // here only the routing and content type family matter.
    Mock::given(method("POST"))
        .and(path("/studies"))
        .and(header_regex("content-type", r#"^multipart/related; type="application/dicom""#))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    dicomweb_backend(&dw_cfg(server.uri()))
        .store(&minimal_instance(), None)
        .await
        .unwrap();
}
