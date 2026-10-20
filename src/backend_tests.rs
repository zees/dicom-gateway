use std::sync::Arc;

use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;
use wiremock::matchers::{header_regex, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::archive::ArchiveStore;
use crate::config::DicomWebConfig;
use crate::limits::FairPool;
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
        auth_token: None,
        parallel_retrieve_threshold: None,
        max_parallel_connections: 20,
        acquire_timeout_secs: 300,
        disabled_services: Vec::new(),
        encoding: Default::default(),
        cache: crate::config::RetrieveCacheConfig::off(),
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
        retrieve_pool: FairPool::new(cfg.max_parallel_connections, cfg.acquire_timeout()),
        listings: Default::default(),
        cache: None,
        token: Arc::new(crate::backend::FallbackToken::new("dicomweb", cfg.auth_token.as_deref())),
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

/// A STUDY-level identifier for the study of `minimal_obj()`. The archive
/// refuses values on keys it cannot match at a level (plan 37), so a whole
/// instance is no identifier for it.
fn study_query() -> FindQuery {
    let mut identifier = InMemDicomObject::new_empty();
    identifier.put(DataElement::new(Tag(0x0020, 0x000D), VR::UI, PrimitiveValue::from("1.2.3")));
    FindQuery { level: "STUDY".to_string(), identifier, max_results: None }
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
        payload: bytes.into(),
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

    let results = backend.find(&study_query(), None).await.unwrap();
    assert_eq!(results.len(), 1);
}

#[tokio::test]
async fn local_archive_store_then_retrieve_by_study_uid() {
    let dir = tempfile::tempdir().unwrap();
    let backend = archive_backend(dir.path()).await;

    let original = minimal_instance();
    backend.store(&original, None).await.unwrap();

    let id = InstanceId::Study { study_uid: "1.2.3".to_string() };
    let mut rx = backend.retrieve(&id, None, &Default::default()).await.unwrap();
    let instance = rx.recv().await.unwrap().unwrap();
    assert_eq!(instance.sop_instance_uid, "1.2.3.4.5");
    // The archive now persists Part-10 on disk, but retrieval must hand back the
    // exact bare dataset bytes and transfer syntax that were stored (the message
    // representation), i.e. the wrap-on-write / strip-on-read is lossless.
    assert_eq!(instance.transfer_syntax, original.transfer_syntax);
    assert_eq!(instance.payload.bytes().unwrap(), original.payload.bytes().unwrap());
    assert!(rx.recv().await.is_none());
}

/// `minimal_instance()` with SOP Instance UID `1.2.3.4.5.<n>`.
fn numbered_instance(n: usize) -> InstanceData {
    let uid = format!("1.2.3.4.5.{n}");
    let mut obj = minimal_obj();
    obj.put(DataElement::new(Tag(0x0008, 0x0018), VR::UI, PrimitiveValue::Str(uid.clone())));
    let mut bytes = Vec::new();
    obj.write_dataset_with_ts(&mut bytes, &IMPLICIT_VR_LITTLE_ENDIAN.erased()).unwrap();
    InstanceData { sop_instance_uid: uid, payload: bytes.into(), ..minimal_instance() }
}

/// Files are read several at a time, but a retrieve still hands its instances
/// on in the order the index lists them, each with its own bytes.
#[tokio::test]
async fn local_archive_retrieve_reads_in_parallel_but_delivers_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let backend = archive_backend(dir.path()).await;
    let originals: Vec<InstanceData> = (0..25).map(numbered_instance).collect();
    for instance in &originals {
        backend.store(instance, None).await.unwrap();
    }
    let Backend::LocalArchive(store) = &backend else { unreachable!() };
    let store = Arc::clone(store);
    let indexed: Vec<String> = tokio::task::spawn_blocking(move || store.get_instances_for_study("1.2.3"))
        .await
        .unwrap()
        .unwrap()
        .into_iter()
        .map(|si| si.sop_instance_uid)
        .collect();
    assert_eq!(indexed.len(), originals.len());

    let id = InstanceId::Study { study_uid: "1.2.3".to_string() };
    let mut rx = backend.retrieve(&id, None, &Default::default()).await.unwrap();
    let mut delivered = Vec::new();
    while let Some(instance) = rx.recv().await {
        let instance = instance.unwrap();
        let original = originals.iter().find(|o| o.sop_instance_uid == instance.sop_instance_uid).unwrap();
        assert_eq!(instance.payload.bytes().unwrap(), original.payload.bytes().unwrap());
        delivered.push(instance.sop_instance_uid);
    }
    assert_eq!(delivered, indexed);
}

/// The archive splits its backend time into database and file work for the
/// operation awaiting it — and without one, stores and retrieves as before.
#[tokio::test]
async fn local_archive_times_database_and_file_work_for_the_awaiting_operation() {
    use crate::perf::{OpDone, OpKind, OpMeter, Outcome, PerfRecorder};

    let dir = tempfile::tempdir().unwrap();
    let backend = archive_backend(dir.path()).await;
    let perf = PerfRecorder::new();
    let done = |kind| OpDone {
        kind,
        outcome: Outcome::Success,
        status: None,
        via: "archive",
        peer: String::new(),
        assoc_id: None,
    };

    let store = OpMeter::start();
    store.backend(backend.store(&minimal_instance(), None)).await.unwrap();
    perf.record_op(&store, done(OpKind::CStore));

    let retrieve = OpMeter::start();
    let id = InstanceId::Instance {
        study_uid: "1.2.3".into(),
        series_uid: "1.2.3.4".into(),
        sop_uid: "1.2.3.4.5".into(),
    };
    let mut rx = retrieve.backend(backend.retrieve(&id, None, &Default::default())).await.unwrap();
    assert!(retrieve.backend(rx.recv()).await.unwrap().is_ok());
    assert!(retrieve.backend(rx.recv()).await.is_none());
    perf.record_op(&retrieve, done(OpKind::WadoInstance));

    // No meter awaiting: nothing to attribute the work to, and nothing breaks.
    assert!(backend.retrieve(&id, None, &Default::default()).await.unwrap().recv().await.unwrap().is_ok());

    let ops = perf.report(0, 0, 0).ops;
    for op in &ops {
        let archive = op.archive.as_ref().expect("the archive timed its phases");
        assert!(archive.db_us > 0, "{}: no database time", op.kind);
        assert!(archive.file_us > 0, "{}: no file time", op.kind);
        assert!(op.backend_us >= archive.queue_us, "{}: thread wait is part of the backend wait", op.kind);
        assert!(op.backend_us >= archive.resume_us, "{}: pickup is part of the backend wait", op.kind);
    }
}

#[tokio::test]
async fn local_archive_delete_removes_stored_study() {
    let dir = tempfile::tempdir().unwrap();
    let backend = archive_backend(dir.path()).await;
    backend.store(&minimal_instance(), None).await.unwrap();

    let id = InstanceId::Study { study_uid: "1.2.3".to_string() };
    assert_eq!(backend.delete(&id, None).await.unwrap(), Some(1));
    // Second delete finds nothing, and the study is gone from find.
    assert_eq!(backend.delete(&id, None).await.unwrap(), Some(0));
    assert!(backend.find(&study_query(), None).await.unwrap().is_empty());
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
    let query = FindQuery { level: "STUDY".to_string(), identifier: minimal_obj(), max_results: None };
    let results = backend.find(&query, None).await.unwrap();
    assert_eq!(results.len(), 1);
}

// ── Backend credential resolution ─────────────────────────────────────────
//
// A client that authenticated for itself keeps its own identity; the configured
// `auth_token` is only a fallback for clients that cannot present one.

#[test]
fn client_token_wins_over_configured_fallback() {
    let mut cfg = dw_cfg("http://localhost".to_string());
    cfg.auth_token = Some("configured".to_string());
    let backend = dicomweb_backend(&cfg);
    assert_eq!(backend.effective_token(Some("client")).as_deref(), Some("client"));
}

#[test]
fn configured_fallback_used_when_client_sent_none() {
    let mut cfg = dw_cfg("http://localhost".to_string());
    cfg.auth_token = Some("configured".to_string());
    let backend = dicomweb_backend(&cfg);
    assert_eq!(backend.effective_token(None).as_deref(), Some("configured"));
}

#[test]
fn client_token_relayed_when_nothing_configured() {
    let backend = dicomweb_backend(&dw_cfg("http://localhost".to_string()));
    assert_eq!(backend.effective_token(Some("client")).as_deref(), Some("client"));
    assert_eq!(backend.effective_token(None).as_deref(), None);
}

#[test]
fn a_runtime_token_replaces_the_configured_fallback_but_not_the_client() {
    let mut cfg = dw_cfg("http://localhost".to_string());
    cfg.auth_token = Some("configured".to_string());
    let backend = dicomweb_backend(&cfg);
    let fallback = backend.fallback_token().expect("a relay has a fallback token");
    fallback.set("runtime").unwrap();
    assert_eq!(backend.effective_token(Some("client")).as_deref(), Some("client"));
    assert_eq!(backend.effective_token(None).as_deref(), Some("runtime"));
    assert!(matches!(backend.effective_token(None), crate::backend::Credential::Fallback(_)));
    fallback.clear();
    assert_eq!(backend.effective_token(None).as_deref(), Some("configured"));
}

#[test]
fn a_runtime_token_ends_relaying_without_a_fallback() {
    let backend = dicomweb_backend(&dw_cfg("http://localhost".to_string()));
    assert!(backend.relays_without_fallback_token());
    backend.fallback_token().unwrap().set("runtime").unwrap();
    assert!(!backend.relays_without_fallback_token());
}

#[tokio::test]
async fn configured_token_is_injected_for_a_client_that_sent_none() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/studies"))
        .and(header_regex("authorization", "^Bearer configured$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    let mut cfg = dw_cfg(server.uri());
    cfg.auth_token = Some("configured".to_string());
    let query = FindQuery { level: "STUDY".to_string(), identifier: minimal_obj(), max_results: None };
    // Unmatched requests get no mock response, so this only succeeds if the
    // Authorization header carried the configured token.
    dicomweb_backend(&cfg).find(&query, None).await.unwrap();
}

#[tokio::test]
async fn a_replaced_fallback_token_is_presented_from_the_next_request_on() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/studies"))
        .and(header_regex("authorization", "^Bearer rotated$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    Mock::given(method("OPTIONS"))
        .and(header_regex("authorization", "^Bearer rotated$"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let mut cfg = dw_cfg(server.uri());
    cfg.auth_token = Some("expired".to_string());
    let backend = dicomweb_backend(&cfg);
    let query = FindQuery { level: "STUDY".to_string(), identifier: minimal_obj(), max_results: None };
    assert!(backend.find(&query, None).await.is_err(), "the configured token is refused");
    backend.fallback_token().unwrap().set("rotated").unwrap();
    backend.find(&query, None).await.unwrap();
    backend.echo().await.expect("the echo presents the new token too");
}

#[tokio::test]
async fn configured_token_does_not_mask_a_client_that_authenticated() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/studies"))
        .and(header_regex("authorization", "^Bearer client$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    let mut cfg = dw_cfg(server.uri());
    cfg.auth_token = Some("configured".to_string());
    let query = FindQuery { level: "STUDY".to_string(), identifier: minimal_obj(), max_results: None };
    dicomweb_backend(&cfg).find(&query, Some("client")).await.unwrap();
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
    let mut rx = backend.retrieve(&id, None, &Default::default()).await.unwrap();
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

// ── DIMSE backend: streaming retrieve ─────────────────────────────────────

/// Pins the streaming behaviour of the DIMSE SCU retrieve: the consumer must
/// receive the first instance while the C-GET is still in progress. The fake
/// PACS releases the second sub-operation only after the test has read the
/// first from the channel — the old collect-then-return implementation
/// deadlocks here and trips the timeout.
#[tokio::test(flavor = "multi_thread")]
async fn dimse_backend_retrieve_streams_during_cget() {
    use std::net::TcpListener;
    use std::time::Duration;

    use dicom_ul::association::server::ServerAssociationOptions;
    use dicom_ul::pdu::{PDataValue, PDataValueType, Pdu};

    use crate::config::{DimseClientConfig, RetrieveMethod};
    use crate::dimse::{
        build_cget_rsp_command, build_cstore_rq_command, STATUS_SUCCESS, STUDY_ROOT_GET,
    };

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

    fn pdu(pc_id: u8, value_type: PDataValueType, data: Vec<u8>) -> Pdu {
        Pdu::PData {
            data: vec![PDataValue { presentation_context_id: pc_id, value_type, is_last: true, data }],
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();

    let pacs = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_GET)
            .with_abstract_syntax(CT_STORAGE)
            .establish(stream)
            .expect("SCP establish");

        let ctxs = assoc.presentation_contexts().to_vec();
        let get_pc = ctxs.iter().find(|pc| pc.abstract_syntax == STUDY_ROOT_GET).unwrap().id;
        let ct_pc = ctxs.iter().find(|pc| pc.abstract_syntax == CT_STORAGE).unwrap().id;

        // C-GET-RQ command + identifier, in one PDU
        let _ = assoc.receive().expect("C-GET-RQ");

        // Sub-op 1
        let cmd = build_cstore_rq_command(CT_STORAGE, 10, "1.2.3.0");
        assoc.send(&pdu(ct_pc, PDataValueType::Command, cmd)).unwrap();
        assoc.send(&pdu(ct_pc, PDataValueType::Data, vec![0u8; 4])).unwrap();
        let _ = assoc.receive().expect("C-STORE-RSP 1");

        // Gate: released only after the consumer has read instance 1.
        gate_rx.recv().expect("gate");

        // Sub-op 2 + final success
        let cmd = build_cstore_rq_command(CT_STORAGE, 11, "1.2.3.1");
        assoc.send(&pdu(ct_pc, PDataValueType::Command, cmd)).unwrap();
        assoc.send(&pdu(ct_pc, PDataValueType::Data, vec![0u8; 4])).unwrap();
        let _ = assoc.receive().expect("C-STORE-RSP 2");
        let rsp = build_cget_rsp_command(STUDY_ROOT_GET, 1, STATUS_SUCCESS, 0, 2, 0, 0);
        assoc.send(&pdu(get_pc, PDataValueType::Command, rsp)).unwrap();
        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let pool = crate::limits::FairPool::new(1, None);

    let backend = Backend::Dimse {
        token: Arc::new(crate::backend::FallbackToken::new("dimse", None)),
        config: Arc::new(DimseClientConfig {
            host: "127.0.0.1".to_string(),
            port,
            calling_ae_title: "TEST-SCU".to_string(),
            called_ae_title: "TEST-SCP".to_string(),
            max_connections: 1,
            acquire_timeout_secs: 300,
            max_pdu_length: 262_144,
            parallel_retrieve_threshold: 0,
            retrieve_associations: 4,
            idle_association_secs: 0,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            retrieve_method: RetrieveMethod::CGet,
            move_aet: None,
            move_port: None,
            extra_sop_classes: Vec::new(),
            disabled_services: Vec::new(),
            cache: crate::config::RetrieveCacheConfig::off(),
        }),
        idle: super::dimse_assoc::IdlePool::new(&pool, std::time::Duration::ZERO),
        pool,
        learned: Arc::new(super::LearnedClasses::in_memory("TEST", 38)),
        assocs: Default::default(),
        cache: None,
        move_listener: None,
    };
    let id = InstanceId::Study { study_uid: "1.2.3".to_string() };

    // Timeout covers retrieve() too: the old code drained the whole C-GET
    // inside retrieve, before handing out the receiver.
    let (mut rx, first) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut rx = backend.retrieve(&id, None, &Default::default()).await.unwrap();
        let first = rx.recv().await;
        (rx, first)
    })
    .await
    .expect("first instance must arrive while the C-GET is still in progress");
    let first = first.expect("stream ended early").unwrap();
    assert_eq!(first.sop_instance_uid, "1.2.3.0");

    gate_tx.send(()).unwrap();
    let second = rx.recv().await.expect("second instance").unwrap();
    assert_eq!(second.sop_instance_uid, "1.2.3.1");
    assert!(rx.recv().await.is_none(), "channel must close after the final C-GET-RSP");
    pacs.join().unwrap();
}

/// `store_batch` must deliver all instances over **one** association: the
/// destination SCP accepts exactly one connection and counts the C-STOREs.
/// A per-instance-association implementation would fail instances 2 and 3
/// (nothing listens after the first accept).
#[tokio::test(flavor = "multi_thread")]
async fn dimse_backend_store_batch_uses_one_association() {
    use std::net::TcpListener;

    use dicom_ul::association::server::ServerAssociationOptions;
    use dicom_ul::pdu::{PDataValue, PDataValueType, Pdu};

    use crate::config::{DimseClientConfig, RetrieveMethod};
    use crate::dimse::scu::encode::{build_c_store_rsp, parse_c_store_rq_command};

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";
    const IMPLICIT_VR_LE: &str = "1.2.840.10008.1.2";

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let dest = std::thread::spawn(move || -> usize {
        // Accept exactly one association; count received C-STORE-RQs.
        let (stream, _) = listener.accept().unwrap();
        drop(listener);
        let mut assoc = ServerAssociationOptions::new()
            .ae_title("DEST-SCP")
            .accept_any()
            .promiscuous(true)
            .with_abstract_syntax(CT_STORAGE)
            .establish(stream)
            .unwrap();
        let mut count = 0usize;
        let mut pending_cmd: Vec<u8> = Vec::new();
        loop {
            match assoc.receive() {
                Ok(Pdu::PData { data }) => {
                    for pdv in &data {
                        if pdv.value_type == PDataValueType::Command {
                            pending_cmd.extend_from_slice(&pdv.data);
                            if pdv.is_last {
                                if let Ok((sop_class, sop_instance, msg_id, _)) =
                                    parse_c_store_rq_command(&pending_cmd)
                                {
                                    count += 1;
                                    let rsp = build_c_store_rsp(&sop_class, &sop_instance, msg_id, 0x0000);
                                    let _ = assoc.send(&Pdu::PData {
                                        data: vec![PDataValue {
                                            presentation_context_id: pdv.presentation_context_id,
                                            value_type: PDataValueType::Command,
                                            is_last: true,
                                            data: rsp,
                                        }],
                                    });
                                }
                                pending_cmd.clear();
                            }
                        }
                    }
                }
                Ok(Pdu::ReleaseRQ) => { let _ = assoc.send(&Pdu::ReleaseRP); break; }
                _ => break,
            }
        }
        count
    });

    let pool = crate::limits::FairPool::new(1, None);

    let backend = Backend::Dimse {
        token: Arc::new(crate::backend::FallbackToken::new("dimse", None)),
        config: Arc::new(DimseClientConfig {
            host: "127.0.0.1".to_string(),
            port,
            calling_ae_title: "GATEWAY".to_string(),
            called_ae_title: "DEST-SCP".to_string(),
            max_connections: 1,
            acquire_timeout_secs: 300,
            max_pdu_length: 262_144,
            parallel_retrieve_threshold: 0,
            retrieve_associations: 4,
            idle_association_secs: 0,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            retrieve_method: RetrieveMethod::CGet,
            move_aet: None,
            move_port: None,
            extra_sop_classes: Vec::new(),
            disabled_services: Vec::new(),
            cache: crate::config::RetrieveCacheConfig::off(),
        }),
        idle: super::dimse_assoc::IdlePool::new(&pool, std::time::Duration::ZERO),
        pool,
        learned: Arc::new(super::LearnedClasses::in_memory("TEST", 38)),
        assocs: Default::default(),
        cache: None,
        move_listener: None,
    };

    let instances: Vec<InstanceData> = (0..3)
        .map(|i| InstanceData {
            sop_class_uid: CT_STORAGE.to_string(),
            sop_instance_uid: format!("1.2.3.4.{i}"),
            transfer_syntax: IMPLICIT_VR_LE.to_string(),
            payload: Default::default(),
        })
        .collect();

    let outcomes = backend.store_batch(&instances, None).await;
    assert_eq!(outcomes.len(), 3);
    for (i, o) in outcomes.iter().enumerate() {
        assert!(o.is_ok(), "instance {i} failed: {:?}", o.as_ref().err());
    }
    assert_eq!(dest.join().unwrap(), 3, "one association must carry all three instances");
}

/// `store_stream` sends each instance as it arrives, all over **one**
/// association: the destination accepts one connection and counts the C-STOREs,
/// and the third instance is only handed over after the first two have been
/// answered — so nothing was buffered and nothing opened a second association.
#[tokio::test(flavor = "multi_thread")]
async fn dimse_backend_store_stream_sends_as_instances_arrive() {
    use std::net::TcpListener;

    use dicom_ul::association::server::ServerAssociationOptions;
    use dicom_ul::pdu::{PDataValue, PDataValueType, Pdu};

    use crate::dimse::scu::encode::{build_c_store_rsp, parse_c_store_rq_command};

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";
    const IMPLICIT_VR_LE: &str = "1.2.840.10008.1.2";

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let dest = std::thread::spawn(move || -> usize {
        let (stream, _) = listener.accept().unwrap();
        drop(listener); // no second association may be opened
        let mut assoc = ServerAssociationOptions::new()
            .ae_title("DEST-SCP")
            .accept_any()
            .promiscuous(true)
            .with_abstract_syntax(CT_STORAGE)
            .establish(stream)
            .unwrap();
        let mut count = 0usize;
        let mut pending_cmd: Vec<u8> = Vec::new();
        loop {
            match assoc.receive() {
                Ok(Pdu::PData { data }) => {
                    for pdv in &data {
                        if pdv.value_type == PDataValueType::Command {
                            pending_cmd.extend_from_slice(&pdv.data);
                            if pdv.is_last {
                                if let Ok((sop_class, sop_instance, msg_id, _)) =
                                    parse_c_store_rq_command(&pending_cmd)
                                {
                                    count += 1;
                                    let rsp = build_c_store_rsp(&sop_class, &sop_instance, msg_id, 0x0000);
                                    let _ = assoc.send(&Pdu::PData {
                                        data: vec![PDataValue {
                                            presentation_context_id: pdv.presentation_context_id,
                                            value_type: PDataValueType::Command,
                                            is_last: true,
                                            data: rsp,
                                        }],
                                    });
                                }
                                pending_cmd.clear();
                            }
                        }
                    }
                }
                Ok(Pdu::ReleaseRQ) => { let _ = assoc.send(&Pdu::ReleaseRP); break; }
                _ => break,
            }
        }
        count
    });

    let mut cfg = relay_cfg(port);
    cfg.calling_ae_title = "GATEWAY".to_string();
    cfg.called_ae_title = "DEST-SCP".to_string();
    let backend = Backend::dimse(cfg, None).expect("DIMSE backend");

    let instance = |i: usize| InstanceData {
        sop_class_uid: CT_STORAGE.to_string(),
        sop_instance_uid: format!("1.2.3.4.{i}"),
        transfer_syntax: IMPLICIT_VR_LE.to_string(),
        payload: Default::default(),
    };

    let (instances_tx, instances_rx) = tokio::sync::mpsc::channel::<InstanceData>(1);
    let (outcomes_tx, mut outcomes_rx) = tokio::sync::mpsc::channel::<anyhow::Result<crate::backend::Stored>>(1);

    let feed = async {
        // The third is offered only once the first two are answered: a backend
        // that buffered the stream before storing would deadlock here.
        instances_tx.send(instance(0)).await.unwrap();
        instances_tx.send(instance(1)).await.unwrap();
        assert!(outcomes_rx.recv().await.unwrap().is_ok());
        assert!(outcomes_rx.recv().await.unwrap().is_ok());
        instances_tx.send(instance(2)).await.unwrap();
        drop(instances_tx);
        assert!(outcomes_rx.recv().await.unwrap().is_ok());
        assert!(outcomes_rx.recv().await.is_none(), "one outcome per instance and no more");
    };
    tokio::join!(feed, backend.store_stream(instances_rx, outcomes_tx, None));

    assert_eq!(dest.join().unwrap(), 3, "one association carried all three instances");
}

/// The DIMSE backend sends each instance encoded in the syntax its context was
/// accepted with. This PACS accepts only Explicit VR LE, offered as an
/// alternative to the instances' own Implicit VR LE: sending the Implicit
/// bytes unchanged would label them Explicit and the PACS would store garbage.
#[tokio::test(flavor = "multi_thread")]
async fn dimse_backend_store_transcodes_to_the_accepted_syntax() {
    use std::net::TcpListener;

    use dicom_ul::association::server::ServerAssociationOptions;
    use dicom_ul::pdu::{PDataValue, PDataValueType, Pdu};

    use crate::config::{DimseClientConfig, RetrieveMethod};
    use crate::dimse::scp::pdu::{decode_dataset, encode_dataset};
    use crate::dimse::scu::encode::{build_c_store_rsp, parse_c_store_rq_command};
    use crate::dimse::{EXPLICIT_VR_LE, IMPLICIT_VR_LE};

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    // Two associations: one for `store`, one for `store_batch`. Returns the
    // datasets received, decoded with the syntax their context was accepted with.
    let dest = std::thread::spawn(move || -> Vec<InMemDicomObject> {
        let mut received = Vec::new();
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            let mut assoc = ServerAssociationOptions::new()
                .ae_title("DEST-SCP")
                .accept_any()
                .with_abstract_syntax(CT_STORAGE)
                .with_transfer_syntax(EXPLICIT_VR_LE)
                .establish(stream)
                .unwrap();
            let accepted = assoc.presentation_contexts()[0].transfer_syntax.clone();
            assert_eq!(accepted, EXPLICIT_VR_LE);
            let (mut cmd, mut data) = (Vec::new(), Vec::new());
            let mut rq = None;
            loop {
                match assoc.receive() {
                    Ok(Pdu::PData { data: pdvs }) => {
                        for pdv in &pdvs {
                            match pdv.value_type {
                                PDataValueType::Command => {
                                    cmd.extend_from_slice(&pdv.data);
                                    if pdv.is_last {
                                        rq = parse_c_store_rq_command(&cmd).ok();
                                        cmd.clear();
                                    }
                                }
                                PDataValueType::Data => {
                                    data.extend_from_slice(&pdv.data);
                                    if pdv.is_last {
                                        received.push(decode_dataset(&data, &accepted).unwrap());
                                        data.clear();
                                        let (sop_class, sop_instance, msg_id, _) = rq.take().unwrap();
                                        let _ = assoc.send(&Pdu::PData {
                                            data: vec![PDataValue {
                                                presentation_context_id: pdv.presentation_context_id,
                                                value_type: PDataValueType::Command,
                                                is_last: true,
                                                data: build_c_store_rsp(&sop_class, &sop_instance, msg_id, 0x0000),
                                            }],
                                        });
                                    }
                                }
                            }
                        }
                    }
                    Ok(Pdu::ReleaseRQ) => { let _ = assoc.send(&Pdu::ReleaseRP); break; }
                    _ => break,
                }
            }
        }
        received
    });

    let pool = crate::limits::FairPool::new(1, None);

    let backend = Backend::Dimse {
        token: Arc::new(crate::backend::FallbackToken::new("dimse", None)),
        config: Arc::new(DimseClientConfig {
            host: "127.0.0.1".to_string(),
            port,
            calling_ae_title: "GATEWAY".to_string(),
            called_ae_title: "DEST-SCP".to_string(),
            max_connections: 1,
            acquire_timeout_secs: 300,
            max_pdu_length: 262_144,
            parallel_retrieve_threshold: 0,
            retrieve_associations: 4,
            idle_association_secs: 0,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            retrieve_method: RetrieveMethod::CGet,
            move_aet: None,
            move_port: None,
            extra_sop_classes: Vec::new(),
            disabled_services: Vec::new(),
            cache: crate::config::RetrieveCacheConfig::off(),
        }),
        idle: super::dimse_assoc::IdlePool::new(&pool, std::time::Duration::ZERO),
        pool,
        learned: Arc::new(super::LearnedClasses::in_memory("TEST", 38)),
        assocs: Default::default(),
        cache: None,
        move_listener: None,
    };

    let instance = |sop: &str| {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(Tag(0x0008, 0x0016), VR::UI, PrimitiveValue::from(CT_STORAGE)));
        obj.put(DataElement::new(Tag(0x0008, 0x0018), VR::UI, PrimitiveValue::from(sop)));
        obj.put(DataElement::new(Tag(0x0010, 0x0010), VR::PN, PrimitiveValue::from("Doe^Jane")));
        InstanceData {
            sop_class_uid: CT_STORAGE.to_string(),
            sop_instance_uid: sop.to_string(),
            transfer_syntax: IMPLICIT_VR_LE.to_string(),
            payload: encode_dataset(&obj, IMPLICIT_VR_LE).unwrap().into(),
        }
    };

    backend.store(&instance("1.2.3.4.1"), None).await.unwrap();
    let outcomes = backend.store_batch(&[instance("1.2.3.4.2"), instance("1.2.3.4.3")], None).await;
    assert!(outcomes.iter().all(Result::is_ok), "{:?}", outcomes.iter().filter_map(|o| o.as_ref().err()).collect::<Vec<_>>());

    let received = dest.join().unwrap();
    let sops: Vec<String> = received
        .iter()
        .map(|obj| obj.element(Tag(0x0008, 0x0018)).unwrap().to_str().unwrap().trim_end_matches('\0').to_string())
        .collect();
    assert_eq!(sops, ["1.2.3.4.1", "1.2.3.4.2", "1.2.3.4.3"]);
    for obj in &received {
        assert_eq!(obj.element(Tag(0x0010, 0x0010)).unwrap().to_str().unwrap().trim(), "Doe^Jane");
    }
}

/// Archive `store_batch`: per-instance outcomes with one shared transaction —
/// a bad instance (missing StudyInstanceUID) fails alone, the others are
/// stored and indexed.
#[tokio::test]
async fn archive_store_batch_partial_failure_keeps_good_rows() {
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};

    fn instance_bytes(with_study_uid: bool, sop_uid: &str) -> InstanceData {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(Tag(0x0008, 0x0016), VR::UI,
            PrimitiveValue::Str("1.2.840.10008.5.1.4.1.1.2".to_string())));
        obj.put(DataElement::new(Tag(0x0008, 0x0018), VR::UI,
            PrimitiveValue::Str(sop_uid.to_string())));
        if with_study_uid {
            obj.put(DataElement::new(Tag(0x0020, 0x000D), VR::UI,
                PrimitiveValue::Str("1.2.3".to_string())));
        }
        obj.put(DataElement::new(Tag(0x0020, 0x000E), VR::UI,
            PrimitiveValue::Str("1.2.3.4".to_string())));
        let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
        let mut bytes = Vec::new();
        obj.write_dataset_with_ts(&mut bytes, &ts).unwrap();
        InstanceData {
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
            sop_instance_uid: sop_uid.to_string(),
            transfer_syntax: "1.2.840.10008.1.2".to_string(),
            payload: bytes.into(),
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let backend = archive_backend(dir.path()).await;

    let batch = vec![
        instance_bytes(true, "1.2.3.4.1"),
        instance_bytes(false, "1.2.3.4.2"), // missing StudyInstanceUID → must fail
        instance_bytes(true, "1.2.3.4.3"),
    ];
    let outcomes = backend.store_batch(&batch, None).await;
    assert_eq!(outcomes.len(), 3);
    assert!(outcomes[0].is_ok());
    assert!(outcomes[1].is_err(), "instance without StudyInstanceUID must fail");
    assert!(outcomes[2].is_ok());

    // The two good instances are retrievable; the bad one is not indexed.
    let id = InstanceId::Study { study_uid: "1.2.3".to_string() };
    let mut rx = backend.retrieve(&id, None, &Default::default()).await.unwrap();
    let mut uids = Vec::new();
    while let Some(item) = rx.recv().await {
        uids.push(item.unwrap().sop_instance_uid);
    }
    uids.sort();
    assert_eq!(uids, vec!["1.2.3.4.1".to_string(), "1.2.3.4.3".to_string()]);
}

// ── DIMSE backend: what a C-GET proposes, and recovery ────────────────────

mod mock_pacs {
    use std::net::{TcpListener, TcpStream};

    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_object::InMemDicomObject;
    use dicom_ul::association::server::{ServerAssociation, ServerAssociationOptions};
    use dicom_ul::pdu::{PDataValue, PDataValueType, Pdu};

    use crate::dimse::scp::pdu::{decode_dataset, encode_dataset};
    use crate::dimse::DimseCommand;

    pub type Script = Box<dyn FnOnce(&mut ServerAssociation<TcpStream>) + Send>;
    /// Yields the abstract syntaxes each association proposed, and the listener.
    pub type Finished = std::thread::JoinHandle<(Vec<Vec<String>>, TcpListener)>;

    /// Accept one association per script, recording the abstract syntaxes each
    /// proposed. An association proposing more than `max_contexts` is aborted
    /// and its script kept for the next. Returns the port and a handle yielding
    /// the proposals and the still-open listener.
    pub fn start(
        max_contexts: usize,
        scripts: Vec<Script>,
    ) -> (u16, Finished) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut proposals = Vec::new();
            let mut scripts = scripts.into_iter();
            let mut next = scripts.next();
            while let Some(script) = next.take() {
                let (stream, _) = listener.accept().unwrap();
                let mut assoc = ServerAssociationOptions::new()
                    .accept_any()
                    .promiscuous(true)
                    .ae_title("PACS")
                    .establish(stream)
                    .unwrap();
                let proposed: Vec<String> =
                    assoc.presentation_contexts().iter().map(|pc| pc.abstract_syntax.clone()).collect();
                let too_many = proposed.len() > max_contexts;
                proposals.push(proposed);
                if too_many {
                    let _ = assoc.abort();
                    next = Some(script);
                    continue;
                }
                script(&mut assoc);
                if let Ok(Pdu::ReleaseRQ) = assoc.receive() {
                    let _ = assoc.send(&Pdu::ReleaseRP);
                }
                next = scripts.next();
            }
            (proposals, listener)
        });
        (port, handle)
    }

    fn pdv(pc_id: u8, value_type: PDataValueType, data: Vec<u8>) -> Pdu {
        Pdu::PData { data: vec![PDataValue { presentation_context_id: pc_id, value_type, is_last: true, data }] }
    }

    pub fn pc_of(assoc: &ServerAssociation<TcpStream>, abstract_syntax: &str) -> u8 {
        assoc.presentation_contexts().iter().find(|pc| pc.abstract_syntax == abstract_syntax).unwrap().id
    }

    /// Receive a request: its command and identifier, which the gateway sends
    /// in one P-DATA-TF.
    pub fn request(assoc: &mut ServerAssociation<TcpStream>) -> (DimseCommand, InMemDicomObject) {
        let Ok(Pdu::PData { data }) = assoc.receive() else { panic!("expected a request") };
        let [command, identifier] = &data[..] else { panic!("command and identifier in one PDU") };
        assert_eq!(command.value_type, PDataValueType::Command);
        let ts = assoc.presentation_contexts().iter()
            .find(|pc| pc.id == identifier.presentation_context_id).unwrap().transfer_syntax.clone();
        (DimseCommand::parse(&command.data).unwrap(), decode_dataset(&identifier.data, &ts).unwrap())
    }

    /// Whether the PACS was asked a C-FIND on this association: the inventory.
    pub fn is_find(command: &DimseCommand) -> bool {
        command.affected_sop_class == crate::dimse::STUDY_ROOT_FIND
    }

    pub fn command(assoc: &mut ServerAssociation<TcpStream>, pc_id: u8, bytes: Vec<u8>) {
        assoc.send(&pdv(pc_id, PDataValueType::Command, bytes)).unwrap();
    }

    /// A pending C-FIND-RSP carrying `elements` as its identifier.
    pub fn find_match(assoc: &mut ServerAssociation<TcpStream>, pc_id: u8, elements: &[(Tag, &str)]) {
        let mut obj = InMemDicomObject::new_empty();
        for (tag, value) in elements {
            obj.put(DataElement::new(*tag, VR::UI, PrimitiveValue::from(*value)));
        }
        let ts = assoc.presentation_contexts().iter().find(|pc| pc.id == pc_id).unwrap().transfer_syntax.clone();
        let rsp = crate::dimse::build_cfind_rsp_command(crate::dimse::STUDY_ROOT_FIND, 1, crate::dimse::STATUS_PENDING, true);
        command(assoc, pc_id, rsp);
        assoc.send(&pdv(pc_id, PDataValueType::Data, encode_dataset(&obj, &ts).unwrap())).unwrap();
    }

    /// Send one C-STORE sub-operation of `sop_class` and take its response.
    pub fn sub_operation(assoc: &mut ServerAssociation<TcpStream>, sop_class: &str, sop_uid: &str) {
        let pc_id = pc_of(assoc, sop_class);
        command(assoc, pc_id, crate::dimse::build_cstore_rq_command(sop_class, 10, sop_uid));
        assoc.send(&pdv(pc_id, PDataValueType::Data, vec![0u8; 4])).unwrap();
        let _ = assoc.receive().expect("C-STORE-RSP");
    }
}

const PRIVATE_STORAGE: &str = "1.2.826.0.1.3680043.2.1234.5.1";

fn relay_cfg(port: u16) -> crate::config::DimseClientConfig {
    crate::config::DimseClientConfig {
        host: "127.0.0.1".to_string(),
        port,
        calling_ae_title: "RELAY".to_string(),
        called_ae_title: "PACS".to_string(),
        max_connections: 1,
        acquire_timeout_secs: 300,
        max_pdu_length: 262_144,
        parallel_retrieve_threshold: 0,
        retrieve_associations: 4,
        idle_association_secs: 0,
        use_tls: Some(false),
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        auth_token: None,
        retrieve_method: crate::config::RetrieveMethod::CGet,
        move_aet: None,
        move_port: None,
        extra_sop_classes: Vec::new(),
        disabled_services: Vec::new(),
        cache: crate::config::RetrieveCacheConfig::off(),
    }
}

/// Drain a retrieve: the instance UIDs received and the errors.
async fn drain(
    backend: &Backend,
    id: &InstanceId,
    options: &super::RetrieveOptions,
) -> (Vec<String>, Vec<anyhow::Error>) {
    let mut rx = backend.retrieve(id, None, options).await.unwrap();
    let (mut uids, mut errors) = (Vec::new(), Vec::new());
    while let Some(item) = rx.recv().await {
        match item {
            Ok(instance) => uids.push(instance.sop_instance_uid),
            Err(e) => errors.push(e),
        }
    }
    (uids, errors)
}

fn series_scope() -> InstanceId {
    InstanceId::Series { study_uid: "1.2.3".to_string(), series_uid: "1.2.3.4".to_string() }
}

fn assert_no_further_association(listener: std::net::TcpListener) {
    listener.set_nonblocking(true).unwrap();
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "no further association may be opened",
    );
}

/// A relay serving a DIMSE requester proposes exactly the requester's classes
/// — well under a PACS that refuses large proposals — and runs no recovery
/// when that PACS reports a failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_c_get_for_a_dimse_requester_proposes_its_classes_and_never_recovers() {
    use crate::dimse::{build_cget_rsp_command, STUDY_ROOT_GET};

    const CT: &str = "1.2.840.10008.5.1.4.1.1.2";
    const MR: &str = "1.2.840.10008.5.1.4.1.1.4";
    const RT_DOSE: &str = "1.2.840.10008.5.1.4.1.1.481.2";

    let (port, pacs) = mock_pacs::start(10, vec![Box::new(|assoc| {
        let (command, _) = mock_pacs::request(assoc);
        mock_pacs::sub_operation(assoc, CT, "1.2.3.4.1");
        let get_pc = mock_pacs::pc_of(assoc, STUDY_ROOT_GET);
        mock_pacs::command(assoc, get_pc, build_cget_rsp_command(STUDY_ROOT_GET, command.message_id, 0xB000, 0, 1, 1, 0));
    })]);

    let relay = Backend::dimse(relay_cfg(port), None).expect("DIMSE backend");
    let options = super::RetrieveOptions { storage_classes: Some([CT, MR, RT_DOSE].map(String::from).to_vec()), ..Default::default() };
    let (uids, errors) = drain(&relay, &series_scope(), &options).await;

    let (proposals, listener) = pacs.join().unwrap();
    assert_eq!(uids, ["1.2.3.4.1"]);
    assert_eq!(errors.len(), 1);
    assert_eq!(crate::error::GatewayError::failed_instances(&errors[0]), 1);
    assert_eq!(proposals.len(), 1, "accepted at the first attempt");
    assert_eq!(proposals[0], [STUDY_ROOT_GET, CT, MR, RT_DOSE]);
    assert_no_further_association(listener);
}

/// Without SOPClassUID in the inventory there is nothing to build a second
/// association from: the failure is reported as it was.
#[tokio::test(flavor = "multi_thread")]
async fn an_inventory_without_sop_classes_reports_the_failure_unrecovered() {
    use crate::dimse::{build_cfind_rsp_command, build_cget_rsp_command, STATUS_SUCCESS, STUDY_ROOT_FIND, STUDY_ROOT_GET};

    // The recovery's inventory goes on the association that just finished the
    // C-GET.
    let (port, pacs) = mock_pacs::start(128, vec![
        Box::new(|assoc| {
            let (command, _) = mock_pacs::request(assoc);
            let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_GET);
            mock_pacs::command(assoc, pc, build_cget_rsp_command(STUDY_ROOT_GET, command.message_id, 0xC000, 0, 0, 1, 0));
            let (command, _) = mock_pacs::request(assoc);
            assert!(mock_pacs::is_find(&command));
            let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_FIND);
            mock_pacs::find_match(assoc, pc, &[(Tag(0x0008, 0x0018), "1.2.3.4.5"), (Tag(0x0020, 0x000E), "1.2.3.4")]);
            mock_pacs::command(assoc, pc, build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_SUCCESS, false));
        }),
    ]);

    let relay = Backend::dimse(relay_cfg(port), None).expect("DIMSE backend");
    let (uids, errors) = drain(&relay, &series_scope(), &Default::default()).await;

    let (proposals, listener) = pacs.join().unwrap();
    assert_eq!(proposals.len(), 1, "the C-GET and the recovery's inventory on one association");
    assert!(uids.is_empty());
    assert_eq!(errors.len(), 1);
    assert_eq!(crate::error::GatewayError::failed_instances(&errors[0]), 1);
    assert!(relay.learned_sop_classes().is_empty());
    assert_no_further_association(listener);
}

/// A PACS that refuses a list of SOP Instance UIDs outright gets asked for
/// each instance on the same association.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_uid_list_is_asked_for_one_instance_at_a_time() {
    use crate::dimse::{build_cfind_rsp_command, build_cget_rsp_command, STATUS_SUCCESS, STUDY_ROOT_FIND, STUDY_ROOT_GET};

    let (port, pacs) = mock_pacs::start(128, vec![
        Box::new(|assoc| {
            let (command, _) = mock_pacs::request(assoc);
            assert!(!assoc.presentation_contexts().iter().any(|pc| pc.abstract_syntax == PRIVATE_STORAGE));
            let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_GET);
            mock_pacs::command(assoc, pc, build_cget_rsp_command(STUDY_ROOT_GET, command.message_id, 0xC000, 0, 0, 2, 0));
            let _ = mock_pacs::request(assoc);
            let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_FIND);
            for uid in ["1.2.3.4.5", "1.2.3.4.6"] {
                mock_pacs::find_match(assoc, pc, &[
                    (Tag(0x0008, 0x0016), PRIVATE_STORAGE),
                    (Tag(0x0008, 0x0018), uid),
                    (Tag(0x0020, 0x000E), "1.2.3.4"),
                ]);
            }
            mock_pacs::command(assoc, pc, build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_SUCCESS, false));
        }),
        Box::new(|assoc| {
            let get_pc = mock_pacs::pc_of(assoc, STUDY_ROOT_GET);
            let (command, identifier) = mock_pacs::request(assoc);
            let list = identifier.element(Tag(0x0008, 0x0018)).unwrap().to_str().unwrap().to_string();
            assert!(list.contains('\\'), "the first request names both instances: {list}");
            mock_pacs::command(assoc, get_pc, build_cget_rsp_command(STUDY_ROOT_GET, command.message_id, 0xC000, 0, 0, 0, 0));
            for _ in 0..2 {
                let (command, identifier) = mock_pacs::request(assoc);
                let uid = identifier.element(Tag(0x0008, 0x0018)).unwrap().to_str().unwrap().trim_end_matches('\0').to_string();
                mock_pacs::sub_operation(assoc, PRIVATE_STORAGE, &uid);
                mock_pacs::command(assoc, get_pc, build_cget_rsp_command(STUDY_ROOT_GET, command.message_id, STATUS_SUCCESS, 0, 1, 0, 0));
            }
        }),
    ]);

    let relay = Backend::dimse(relay_cfg(port), None).expect("DIMSE backend");
    let (mut uids, errors) = drain(&relay, &series_scope(), &Default::default()).await;
    uids.sort();

    let (proposals, listener) = pacs.join().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(uids, ["1.2.3.4.5", "1.2.3.4.6"]);
    assert_eq!(proposals.len(), 2, "the C-GET with the inventory, then the recovery");
    assert_eq!(proposals[1], [crate::dimse::STUDY_ROOT_GET, PRIVATE_STORAGE], "the recovery proposes only the missing class");
    assert_eq!(relay.learned_sop_classes(), [PRIVATE_STORAGE]);
    let learned = match &relay { Backend::Dimse { learned, .. } => learned.entries(), _ => unreachable!() };
    assert_eq!((learned[0].recoveries, learned[0].instances), (1, 2));
    assert_no_further_association(listener);
}

// ── DIMSE backend: parallel retrieve ──────────────────────────────────────

/// A PACS holding `series`, answering the inventory C-FIND and then one C-GET
/// per share of the split: the first on the inventory's association, each
/// further one on an association of its own.
///
/// Each C-GET script answers exactly one request, so the shares a caller sets up
/// must come out one request each: a series split over several shares, or one
/// series per share.
fn splitting_pacs(series: &[(&'static str, Vec<&'static str>)], gets: usize) -> (u16, mock_pacs::Finished) {
    use crate::dimse::{build_cfind_rsp_command, build_cget_rsp_command, STATUS_SUCCESS, STUDY_ROOT_FIND};

    fn serve_uid_list(assoc: &mut dicom_ul::ServerAssociation<std::net::TcpStream>) {
        let pc = mock_pacs::pc_of(assoc, crate::dimse::STUDY_ROOT_GET);
        let (command, identifier) = mock_pacs::request(assoc);
        let list = identifier.element(Tag(0x0008, 0x0018)).unwrap().to_str().unwrap().to_string();
        let asked: Vec<&str> = list.trim_end_matches('\0').split('\\').collect();
        for uid in &asked {
            mock_pacs::sub_operation(assoc, CT_STORAGE, uid);
        }
        mock_pacs::command(assoc, pc, build_cget_rsp_command(
            crate::dimse::STUDY_ROOT_GET, command.message_id, STATUS_SUCCESS, 0, asked.len() as u16, 0, 0,
        ));
    }

    let owned: Vec<(String, Vec<String>)> = series
        .iter()
        .map(|(s, uids)| ((*s).to_string(), uids.iter().map(|u| (*u).to_string()).collect()))
        .collect();
    let mut scripts: Vec<mock_pacs::Script> = vec![Box::new(move |assoc| {
        // The inventory: one IMAGE-level query naming every instance it holds.
        let (command, _) = mock_pacs::request(assoc);
        assert!(mock_pacs::is_find(&command), "the inventory comes first");
        let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_FIND);
        for (series_uid, uids) in &owned {
            for uid in uids {
                mock_pacs::find_match(assoc, pc, &[
                    (Tag(0x0008, 0x0016), CT_STORAGE),
                    (Tag(0x0008, 0x0018), uid),
                    (Tag(0x0020, 0x000E), series_uid),
                ]);
            }
        }
        mock_pacs::command(assoc, pc, build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_SUCCESS, false));
        serve_uid_list(assoc);
    })];
    for _ in 1..gets {
        scripts.push(Box::new(serve_uid_list));
    }
    mock_pacs::start(128, scripts)
}

const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

/// A series larger than one association's share is cut into UID lists: six
/// instances over three associations is one inventory C-FIND and then three
/// C-GET associations, each asking for two of them by UID. Every instance
/// arrives exactly once.
#[tokio::test(flavor = "multi_thread")]
async fn a_series_larger_than_a_share_is_split_into_uid_lists() {
    let (port, pacs) = splitting_pacs(
        &[("1.2.3.4", vec!["1.2.3.4.1", "1.2.3.4.2", "1.2.3.4.3", "1.2.3.4.4", "1.2.3.4.5", "1.2.3.4.6"])],
        3,
    );

    let mut cfg = relay_cfg(port);
    cfg.max_connections = 4;
    cfg.parallel_retrieve_threshold = 4;
    cfg.retrieve_associations = 3;
    let relay = Backend::dimse(cfg, None).expect("DIMSE backend");
    let (mut uids, errors) = drain(&relay, &series_scope(), &Default::default()).await;
    uids.sort();

    let (proposals, listener) = pacs.join().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(uids, ["1.2.3.4.1", "1.2.3.4.2", "1.2.3.4.3", "1.2.3.4.4", "1.2.3.4.5", "1.2.3.4.6"]);
    // The mock answers exactly one inventory C-FIND, on the first.
    assert_eq!(proposals.len(), 3, "three C-GET associations, the first also carrying the inventory");
    assert_no_further_association(listener);
}

/// Several series are split by series, so each association asks one series for
/// its own instances.
#[tokio::test(flavor = "multi_thread")]
async fn several_series_are_shared_out_one_per_association() {
    let (port, pacs) = splitting_pacs(
        &[("1.2.3.4", vec!["1.2.3.4.1", "1.2.3.4.2"]),
          ("1.2.3.5", vec!["1.2.3.5.1", "1.2.3.5.2"]),
          ("1.2.3.6", vec!["1.2.3.6.1", "1.2.3.6.2"])],
        3,
    );

    let mut cfg = relay_cfg(port);
    cfg.max_connections = 4;
    cfg.parallel_retrieve_threshold = 4;
    cfg.retrieve_associations = 3;
    let relay = Backend::dimse(cfg, None).expect("DIMSE backend");
    let (mut uids, errors) = drain(&relay, &series_scope(), &Default::default()).await;
    uids.sort();

    let (proposals, listener) = pacs.join().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(uids, ["1.2.3.4.1", "1.2.3.4.2", "1.2.3.5.1", "1.2.3.5.2", "1.2.3.6.1", "1.2.3.6.2"]);
    assert_eq!(proposals.len(), 3, "three C-GET associations, the first also carrying the inventory");
    assert_no_further_association(listener);
}

/// Below the threshold nothing is split: the inventory says the scope is small,
/// and the one C-GET asks for the scope itself rather than a UID list — on the
/// association the inventory was taken on, so the retrieve costs one
/// association setup, not two.
#[tokio::test(flavor = "multi_thread")]
async fn a_scope_below_the_threshold_stays_on_one_association() {
    use crate::dimse::{
        build_cfind_rsp_command, build_cget_rsp_command, STATUS_SUCCESS, STUDY_ROOT_FIND,
        STUDY_ROOT_GET,
    };

    let (port, pacs) = mock_pacs::start(128, vec![
        Box::new(|assoc| {
            let (command, _) = mock_pacs::request(assoc);
            assert!(mock_pacs::is_find(&command), "the inventory comes first");
            let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_FIND);
            for uid in ["1.2.3.4.1", "1.2.3.4.2"] {
                mock_pacs::find_match(assoc, pc, &[
                    (Tag(0x0008, 0x0016), CT_STORAGE),
                    (Tag(0x0008, 0x0018), uid),
                    (Tag(0x0020, 0x000E), "1.2.3.4"),
                ]);
            }
            mock_pacs::command(assoc, pc, build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_SUCCESS, false));

            let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_GET);
            let (command, identifier) = mock_pacs::request(assoc);
            assert!(
                identifier.element_opt(Tag(0x0008, 0x0018)).unwrap().is_none(),
                "a small scope is asked for as a scope, not as a list of instances",
            );
            for uid in ["1.2.3.4.1", "1.2.3.4.2"] {
                mock_pacs::sub_operation(assoc, CT_STORAGE, uid);
            }
            mock_pacs::command(assoc, pc, build_cget_rsp_command(STUDY_ROOT_GET, command.message_id, STATUS_SUCCESS, 0, 2, 0, 0));
        }),
    ]);

    let mut cfg = relay_cfg(port);
    cfg.parallel_retrieve_threshold = 50;
    cfg.retrieve_associations = 3;
    let relay = Backend::dimse(cfg, None).expect("DIMSE backend");
    let (mut uids, errors) = drain(&relay, &series_scope(), &Default::default()).await;
    uids.sort();

    let (proposals, listener) = pacs.join().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(uids, ["1.2.3.4.1", "1.2.3.4.2"]);
    assert_eq!(proposals.len(), 1, "the inventory and the C-GET on one association");
    assert!(proposals[0].contains(&STUDY_ROOT_FIND.to_string()));
    assert_no_further_association(listener);
}

/// An instance retrieve is one instance: it is never worth asking the PACS what
/// is in the scope first, however the threshold is set.
#[tokio::test(flavor = "multi_thread")]
async fn an_instance_retrieve_asks_for_no_inventory() {
    use crate::dimse::{build_cget_rsp_command, STATUS_SUCCESS, STUDY_ROOT_GET};

    let (port, pacs) = mock_pacs::start(128, vec![Box::new(|assoc| {
        let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_GET);
        let (command, _) = mock_pacs::request(assoc);
        mock_pacs::sub_operation(assoc, CT_STORAGE, "1.2.3.4.1");
        mock_pacs::command(assoc, pc, build_cget_rsp_command(STUDY_ROOT_GET, command.message_id, STATUS_SUCCESS, 0, 1, 0, 0));
    })]);

    let mut cfg = relay_cfg(port);
    cfg.parallel_retrieve_threshold = 1;
    let relay = Backend::dimse(cfg, None).expect("DIMSE backend");
    let id = InstanceId::Instance {
        study_uid: "1.2.3".into(),
        series_uid: "1.2.3.4".into(),
        sop_uid: "1.2.3.4.1".into(),
    };
    let (uids, errors) = drain(&relay, &id, &Default::default()).await;

    let (proposals, listener) = pacs.join().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(uids, ["1.2.3.4.1"]);
    assert_eq!(proposals.len(), 1, "one C-GET association and nothing else");
    assert_no_further_association(listener);
}

/// With `parallel_retrieve_threshold = 0` a retrieve behaves exactly as it did
/// before the split existed: one association, and no inventory C-FIND.
#[tokio::test(flavor = "multi_thread")]
async fn the_threshold_switched_off_keeps_one_association() {
    use crate::dimse::{build_cget_rsp_command, STATUS_SUCCESS, STUDY_ROOT_GET};

    let (port, pacs) = mock_pacs::start(128, vec![Box::new(|assoc| {
        let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_GET);
        let (command, _) = mock_pacs::request(assoc);
        for uid in ["1.2.3.4.1", "1.2.3.4.2"] {
            mock_pacs::sub_operation(assoc, CT_STORAGE, uid);
        }
        mock_pacs::command(assoc, pc, build_cget_rsp_command(STUDY_ROOT_GET, command.message_id, STATUS_SUCCESS, 0, 2, 0, 0));
    })]);

    // relay_cfg has the threshold at 0.
    let relay = Backend::dimse(relay_cfg(port), None).expect("DIMSE backend");
    let (mut uids, errors) = drain(&relay, &series_scope(), &Default::default()).await;
    uids.sort();

    let (proposals, listener) = pacs.join().unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(uids, ["1.2.3.4.1", "1.2.3.4.2"]);
    assert_eq!(proposals.len(), 1);
    assert_no_further_association(listener);
}

/// Failed sub-operations across the shares trigger **one** recovery pass, which
/// reuses the inventory the split already took — so the whole retrieve costs one
/// C-FIND, not two — and asks for no instance that already arrived.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_retrieve_recovers_once_and_reuses_its_inventory() {
    use crate::dimse::{
        build_cfind_rsp_command, build_cget_rsp_command, STATUS_SUCCESS, STUDY_ROOT_FIND,
        STUDY_ROOT_GET,
    };

    // Three instances of a class the base list proposes, three of one it does not.
    const CT: [&str; 3] = ["1.2.3.4.1", "1.2.3.4.2", "1.2.3.4.3"];
    const PRIVATE: [&str; 3] = ["1.2.3.4.4", "1.2.3.4.5", "1.2.3.4.6"];

    // One C-GET per share: it delivers what its list names of the proposed class
    // and reports the rest as failed sub-operations, as a PACS does for a class
    // the association never offered.
    fn serve_share(assoc: &mut dicom_ul::ServerAssociation<std::net::TcpStream>) {
        let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_GET);
        let (command, identifier) = mock_pacs::request(assoc);
        let list = identifier.element(Tag(0x0008, 0x0018)).unwrap().to_str().unwrap().to_string();
        let (mut done, mut failed) = (0u16, 0u16);
        for uid in list.trim_end_matches('\0').split('\\') {
            if CT.contains(&uid) {
                mock_pacs::sub_operation(assoc, CT_STORAGE, uid);
                done += 1;
            } else {
                failed += 1;
            }
        }
        let status = if failed > 0 { 0xB000 } else { STATUS_SUCCESS };
        mock_pacs::command(assoc, pc, build_cget_rsp_command(
            STUDY_ROOT_GET, command.message_id, status, 0, done, failed, 0,
        ));
    }

    let mut scripts: Vec<mock_pacs::Script> = vec![Box::new(|assoc| {
        let _ = mock_pacs::request(assoc);
        let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_FIND);
        for (class, uids) in [(CT_STORAGE, CT), (PRIVATE_STORAGE, PRIVATE)] {
            for uid in uids {
                mock_pacs::find_match(assoc, pc, &[
                    (Tag(0x0008, 0x0016), class),
                    (Tag(0x0008, 0x0018), uid),
                    (Tag(0x0020, 0x000E), "1.2.3.4"),
                ]);
            }
        }
        mock_pacs::command(assoc, pc, build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_SUCCESS, false));
        serve_share(assoc);
    })];
    for _ in 1..3 {
        scripts.push(Box::new(serve_share));
    }
    // The recovery pass: one association proposing only the missing class.
    scripts.push(Box::new(|assoc| {
        let pc = mock_pacs::pc_of(assoc, STUDY_ROOT_GET);
        let (command, identifier) = mock_pacs::request(assoc);
        let list = identifier.element(Tag(0x0008, 0x0018)).unwrap().to_str().unwrap().to_string();
        let asked: Vec<&str> = list.trim_end_matches('\0').split('\\').collect();
        assert_eq!(asked.len(), 3, "recovery asks only for what is missing: {list}");
        assert!(asked.iter().all(|uid| PRIVATE.contains(uid)), "{list}");
        for uid in &asked {
            mock_pacs::sub_operation(assoc, PRIVATE_STORAGE, uid);
        }
        mock_pacs::command(assoc, pc, build_cget_rsp_command(
            STUDY_ROOT_GET, command.message_id, STATUS_SUCCESS, 0, 3, 0, 0,
        ));
    }));
    let (port, pacs) = mock_pacs::start(128, scripts);

    let mut cfg = relay_cfg(port);
    cfg.max_connections = 4;
    cfg.parallel_retrieve_threshold = 4;
    cfg.retrieve_associations = 3;
    let relay = Backend::dimse(cfg, None).expect("DIMSE backend");
    let (mut uids, errors) = drain(&relay, &series_scope(), &Default::default()).await;
    uids.sort();

    let (proposals, listener) = pacs.join().unwrap();
    assert!(errors.is_empty(), "every instance was recovered: {errors:?}");
    assert_eq!(uids.len(), 6, "{uids:?}");
    // The mock answers one inventory C-FIND only: a second would fail the
    // recovery script's request.
    assert_eq!(proposals.len(), 4, "three shares, the first with the inventory, then one recovery");
    assert_eq!(proposals[3], [STUDY_ROOT_GET, PRIVATE_STORAGE], "recovery proposes only the missing class");
    assert_eq!(relay.learned_sop_classes(), [PRIVATE_STORAGE]);
    assert_no_further_association(listener);
}

// ── DIMSE backend: association reuse (plan 38) ────────────────────────────

mod pool_pacs {
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_object::InMemDicomObject;
    use dicom_ul::association::server::{ServerAssociation, ServerAssociationOptions};
    use dicom_ul::pdu::{PDataValue, PDataValueType, Pdu};

    use crate::dimse::{scp::pdu::encode_dataset, DimseCommand, STATUS_PENDING, STATUS_SUCCESS};

    /// What the PACS saw.
    #[derive(Default)]
    pub struct Seen {
        pub associations: AtomicUsize,
        pub requests: AtomicUsize,
        pub releases: AtomicUsize,
        open: AtomicUsize,
        /// The most associations open at once.
        pub most_open: AtomicUsize,
    }

    impl Seen {
        pub fn get(counter: &AtomicUsize) -> usize {
            counter.load(Ordering::SeqCst)
        }
    }

    /// How the PACS treats an association between requests.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Quirk {
        None,
        /// Closes the connection, without a word, right after its first answer.
        HangUpAfterFirst,
        /// Takes a second request and closes the connection without answering
        /// it, as a PACS that dropped the association while it was idle.
        DropSecondRequest,
    }

    /// A PACS answering any number of C-FIND (one match each), C-GET (nothing
    /// to send) and C-ECHO requests per association, serving each association
    /// on a thread of its own.
    pub fn start(quirk: Quirk) -> (u16, Arc<Seen>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Seen::default());
        let counts = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let seen = Arc::clone(&counts);
                std::thread::spawn(move || serve(stream, quirk, &seen));
            }
        });
        (port, seen)
    }

    fn serve(stream: TcpStream, quirk: Quirk, seen: &Seen) {
        let Ok(mut assoc) = ServerAssociationOptions::new()
            .accept_any()
            .promiscuous(true)
            .ae_title("PACS")
            .establish(stream)
        else {
            return;
        };
        seen.associations.fetch_add(1, Ordering::SeqCst);
        let open = seen.open.fetch_add(1, Ordering::SeqCst) + 1;
        seen.most_open.fetch_max(open, Ordering::SeqCst);
        let mut answered = 0;
        loop {
            match assoc.receive() {
                Ok(Pdu::PData { data }) => {
                    let Some(command) = data.iter().find(|v| v.value_type == PDataValueType::Command) else {
                        continue;
                    };
                    seen.requests.fetch_add(1, Ordering::SeqCst);
                    if quirk == Quirk::DropSecondRequest && answered == 1 {
                        break;
                    }
                    let pc_id = command.presentation_context_id;
                    let command = DimseCommand::parse(&command.data).unwrap();
                    answer(&mut assoc, pc_id, &command);
                    answered += 1;
                    if quirk == Quirk::HangUpAfterFirst {
                        break;
                    }
                }
                Ok(Pdu::ReleaseRQ) => {
                    seen.releases.fetch_add(1, Ordering::SeqCst);
                    let _ = assoc.send(&Pdu::ReleaseRP);
                    break;
                }
                _ => break,
            }
        }
        // The PACS's own count drops before the socket closes, as a PACS that
        // counts associations does on A-RELEASE.
        seen.open.fetch_sub(1, Ordering::SeqCst);
    }

    fn answer(assoc: &mut ServerAssociation<TcpStream>, pc_id: u8, command: &DimseCommand) {
        let pdu = |value_type, data| Pdu::PData {
            data: vec![PDataValue { presentation_context_id: pc_id, value_type, is_last: true, data }],
        };
        let id = command.message_id;
        match command.affected_sop_class.as_str() {
            crate::dimse::STUDY_ROOT_FIND => {
                let mut found = InMemDicomObject::new_empty();
                found.put(DataElement::new(Tag(0x0020, 0x000D), VR::UI, PrimitiveValue::from("1.2.3")));
                let ts = assoc.presentation_contexts().iter().find(|pc| pc.id == pc_id).unwrap().transfer_syntax.clone();
                let rsp = crate::dimse::build_cfind_rsp_command(&command.affected_sop_class, id, STATUS_PENDING, true);
                assoc.send(&pdu(PDataValueType::Command, rsp)).unwrap();
                assoc.send(&pdu(PDataValueType::Data, encode_dataset(&found, &ts).unwrap())).unwrap();
                let rsp = crate::dimse::build_cfind_rsp_command(&command.affected_sop_class, id, STATUS_SUCCESS, false);
                assoc.send(&pdu(PDataValueType::Command, rsp)).unwrap();
            }
            crate::dimse::STUDY_ROOT_GET => {
                let rsp = crate::dimse::build_cget_rsp_command(&command.affected_sop_class, id, STATUS_SUCCESS, 0, 0, 0, 0);
                assoc.send(&pdu(PDataValueType::Command, rsp)).unwrap();
            }
            _ => {
                let rsp = crate::dimse::build_cecho_rsp_command(&command.affected_sop_class, id, STATUS_SUCCESS);
                assoc.send(&pdu(PDataValueType::Command, rsp)).unwrap();
            }
        }
    }
}

/// A relay to `port` keeping idle associations for `idle_secs`.
fn pooling_relay(port: u16, idle_secs: u64) -> Backend {
    let mut cfg = relay_cfg(port);
    cfg.max_connections = 4;
    cfg.idle_association_secs = idle_secs;
    Backend::dimse(cfg, None).expect("DIMSE backend")
}

fn idle_associations(backend: &Backend) -> usize {
    match backend {
        Backend::Dimse { idle, .. } => idle.idle_count(),
        _ => unreachable!(),
    }
}

/// Wait up to a second for `done`; for what a background release does.
async fn eventually(done: impl Fn() -> bool) -> bool {
    for _ in 0..100 {
        if done() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    done()
}

#[tokio::test(flavor = "multi_thread")]
async fn sequential_searches_with_one_token_share_one_association() {
    use pool_pacs::Seen;

    let (port, seen) = pool_pacs::start(pool_pacs::Quirk::None);
    let relay = pooling_relay(port, 20);
    for _ in 0..3 {
        let found = relay.find(&study_query(), Some("token-a")).await.expect("C-FIND");
        assert_eq!(found.len(), 1);
    }
    relay.echo().await.expect("C-ECHO");

    assert_eq!(Seen::get(&seen.requests), 4);
    assert_eq!(Seen::get(&seen.associations), 2, "one for the searches, one for the echo");
    assert_eq!(idle_associations(&relay), 2);
    drop(relay);
    assert!(eventually(|| Seen::get(&seen.releases) == 2).await, "idle associations are released, not dropped");
}

#[tokio::test(flavor = "multi_thread")]
async fn another_token_gets_another_association() {
    use pool_pacs::Seen;

    let (port, seen) = pool_pacs::start(pool_pacs::Quirk::None);
    let relay = pooling_relay(port, 20);
    for token in ["token-a", "token-b", "token-a", "token-b"] {
        relay.find(&study_query(), Some(token)).await.expect("C-FIND");
    }
    assert_eq!(Seen::get(&seen.associations), 2, "one per token, each reused");
}

/// Replacing the fallback token releases the idle associations opened with
/// it, and only those: a client's own token keeps its association.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_fallback_token_releases_its_idle_associations() {
    use pool_pacs::Seen;

    let (port, seen) = pool_pacs::start(pool_pacs::Quirk::None);
    let mut cfg = relay_cfg(port);
    cfg.max_connections = 4;
    cfg.idle_association_secs = 20;
    cfg.auth_token = Some("token-a".to_string());
    let relay = Backend::dimse(cfg, None).expect("DIMSE backend");
    relay.find(&study_query(), None).await.expect("C-FIND on the fallback token");
    relay.find(&study_query(), Some("client")).await.expect("C-FIND on a client token");
    assert_eq!(idle_associations(&relay), 2);

    relay.fallback_token().unwrap().set("token-b").unwrap();
    assert_eq!(idle_associations(&relay), 1, "only the client's association is kept");
    assert!(eventually(|| Seen::get(&seen.releases) == 1).await, "the stale one is released with A-RELEASE");

    relay.find(&study_query(), None).await.expect("C-FIND on the new token");
    relay.find(&study_query(), Some("client")).await.expect("C-FIND on the client token again");
    assert_eq!(Seen::get(&seen.associations), 3, "a new one for token-b, the client's reused");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_association_past_its_time_is_released() {
    use pool_pacs::Seen;

    let (port, seen) = pool_pacs::start(pool_pacs::Quirk::None);
    let relay = pooling_relay(port, 1);
    relay.find(&study_query(), None).await.expect("C-FIND");
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    relay.find(&study_query(), None).await.expect("C-FIND");

    assert_eq!(Seen::get(&seen.associations), 2, "the expired association is not reused");
    assert!(eventually(|| Seen::get(&seen.releases) == 1).await, "and was released with A-RELEASE");
}

#[tokio::test(flavor = "multi_thread")]
async fn with_pooling_off_every_search_opens_and_releases_its_own() {
    use pool_pacs::Seen;

    let (port, seen) = pool_pacs::start(pool_pacs::Quirk::None);
    let relay = pooling_relay(port, 0);
    relay.find(&study_query(), None).await.expect("C-FIND");
    relay.find(&study_query(), None).await.expect("C-FIND");
    assert_eq!(Seen::get(&seen.associations), 2);
    assert!(eventually(|| Seen::get(&seen.releases) == 2).await);
    assert_eq!(idle_associations(&relay), 0);
}

/// An association the PACS closed while it was idle is noticed before it is
/// used, and replaced.
#[tokio::test(flavor = "multi_thread")]
async fn an_association_the_pacs_closed_while_idle_is_not_reused() {
    use pool_pacs::Seen;

    let (port, seen) = pool_pacs::start(pool_pacs::Quirk::HangUpAfterFirst);
    let relay = pooling_relay(port, 20);
    relay.find(&study_query(), None).await.expect("C-FIND");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    relay.find(&study_query(), None).await.expect("C-FIND on a new association");
    assert_eq!(Seen::get(&seen.associations), 2);
    assert_eq!(Seen::get(&seen.requests), 2, "nothing was sent on the closed one");
}

/// A PACS that drops an idle association without a word shows it only when
/// the next request gets no answer: that request is sent once more, on a new
/// association, and succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_on_a_dead_association_is_retried_once_on_a_new_one() {
    use pool_pacs::Seen;

    let (port, seen) = pool_pacs::start(pool_pacs::Quirk::DropSecondRequest);
    let relay = pooling_relay(port, 20);
    relay.find(&study_query(), None).await.expect("C-FIND");
    let found = relay.find(&study_query(), None).await.expect("retried C-FIND");
    assert_eq!(found.len(), 1);
    assert_eq!(Seen::get(&seen.associations), 2);
    assert_eq!(Seen::get(&seen.requests), 3, "first, lost, retried");
}

/// An idle C-FIND association holds a permit, but never one an operation
/// needs: with a single connection a retrieve still gets it — once the idle
/// association is released, so the PACS never sees two.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_association_gives_way_to_a_retrieve_at_the_connection_limit() {
    use pool_pacs::Seen;

    let (port, seen) = pool_pacs::start(pool_pacs::Quirk::None);
    let mut cfg = relay_cfg(port);
    cfg.max_connections = 1;
    cfg.acquire_timeout_secs = 5;
    cfg.idle_association_secs = 20;
    let relay = Backend::dimse(cfg, None).expect("DIMSE backend");

    relay.find(&study_query(), None).await.expect("C-FIND");
    assert_eq!(idle_associations(&relay), 1);
    let (uids, errors) = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        drain(&relay, &series_scope(), &Default::default()),
    )
    .await
    .expect("the retrieve is not left waiting for the idle association's permit");
    assert!(uids.is_empty() && errors.is_empty(), "{errors:?}");
    assert_eq!(idle_associations(&relay), 0);
    assert_eq!(Seen::get(&seen.releases), 2, "the idle association, then the C-GET's");
    assert_eq!(Seen::get(&seen.most_open), 1, "never two associations at once");
}

// ── Disabled services ─────────────────────────────────────────────────────

/// Whether `error` is the refusal of a switched-off service, which the
/// frontends answer differently from a backend failure.
fn is_service_disabled(error: &anyhow::Error) -> bool {
    error.chain().any(|c| matches!(
        c.downcast_ref::<crate::error::GatewayError>(),
        Some(crate::error::GatewayError::ServiceDisabled(_))
    ))
}

#[tokio::test]
async fn a_dicomweb_backend_without_qido_asks_nothing_and_has_no_listing() {
    use crate::config::DicomWebService;

    let server = MockServer::start().await;
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(200)).expect(0).mount(&server).await;
    let mut cfg = dw_cfg(server.uri());
    cfg.disabled_services = vec![DicomWebService::Qido];
    let backend = dicomweb_backend(&cfg);

    let query = FindQuery { level: "STUDY".to_string(), identifier: minimal_obj(), max_results: None };
    let err = backend.find(&query, None).await.unwrap_err();
    assert!(is_service_disabled(&err), "{err:#}");

    // Association negotiation falls back to the generic class list.
    let id = InstanceId::Study { study_uid: "1.2.3".to_string() };
    assert!(backend.list_sop_classes(&id, None).await.unwrap().is_none());
}

#[tokio::test]
async fn a_dicomweb_backend_without_stow_or_wado_fails_those_operations() {
    use crate::config::DicomWebService;

    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).expect(0).mount(&server).await;
    let mut cfg = dw_cfg(server.uri());
    cfg.disabled_services = vec![DicomWebService::Stow, DicomWebService::Wado];
    let backend = dicomweb_backend(&cfg);

    let err = backend.store(&minimal_instance(), None).await.unwrap_err();
    assert!(is_service_disabled(&err), "{err:#}");
    let id = InstanceId::Study { study_uid: "1.2.3".to_string() };
    let err = backend.retrieve(&id, None, &Default::default()).await.expect_err("refused");
    assert!(is_service_disabled(&err), "{err:#}");
}

#[tokio::test]
async fn a_dimse_backend_refuses_its_disabled_services_before_connecting() {
    use crate::config::{DimseClientConfig, DimseService, RetrieveMethod};

    // Port 9 (discard) on loopback: any attempt to connect would fail with a
    // different error than the one asserted.
    let cfg = DimseClientConfig {
        host: "127.0.0.1".to_string(),
        port: 9,
        calling_ae_title: "TEST-SCU".to_string(),
        called_ae_title: "TEST-SCP".to_string(),
        max_connections: 1,
        acquire_timeout_secs: 300,
        max_pdu_length: 262_144,
        parallel_retrieve_threshold: 0,
        retrieve_associations: 4,
        idle_association_secs: 0,
        use_tls: Some(false),
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        auth_token: None,
        retrieve_method: RetrieveMethod::CGet,
        move_aet: None,
        move_port: None,
        extra_sop_classes: Vec::new(),
        disabled_services: DimseService::ALL.to_vec(),
        cache: crate::config::RetrieveCacheConfig::off(),
    };
    let backend = Backend::dimse(cfg, None).expect("DIMSE backend");

    let err = backend.echo().await.unwrap_err();
    assert!(is_service_disabled(&err), "{err:#}");
    let query = FindQuery { level: "STUDY".to_string(), identifier: minimal_obj(), max_results: None };
    let err = backend.find(&query, None).await.unwrap_err();
    assert!(is_service_disabled(&err), "{err:#}");
    let err = backend.store(&minimal_instance(), None).await.unwrap_err();
    assert!(is_service_disabled(&err), "{err:#}");
    let outcomes = backend.store_batch(&[minimal_instance(), minimal_instance()], None).await;
    assert!(outcomes.iter().all(|o| o.as_ref().is_err_and(is_service_disabled)));
    let id = InstanceId::Study { study_uid: "1.2.3".to_string() };
    let err = backend.retrieve(&id, None, &Default::default()).await.expect_err("refused");
    assert!(is_service_disabled(&err), "{err:#}");
}

