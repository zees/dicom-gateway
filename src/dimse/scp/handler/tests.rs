use super::{reject_connection, Admission};
use crate::perf::AssocMeter;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use dicom_object::InMemDicomObject;
use dicom_ul::ClientAssociationOptions;
use dicom_ul::pdu::{PDataValue, PDataValueType, Pdu};

use crate::backend::{Backend, InstanceData, ScopeInventory};
use crate::config::Config;
use crate::dimse::{
    DimseCommand,
    C_CANCEL_RQ, C_FIND_RQ, C_FIND_RSP,
    STATUS_SOP_CLASS_NOT_SUPPORTED, STATUS_SUCCESS,
    STUDY_ROOT_FIND, STUDY_ROOT_GET, VERIFICATION_SOP_CLASS,
};
use crate::dimse::scu::cfind::{execute_cfind, find_study_root_pc};
use crate::dimse::scu::cget::{execute_cget, execute_cget_with, find_study_root_get_pc, CGetOutcome};
use crate::dimse::scu::contexts::StorageContexts;
use crate::dimse::scu::client::{
    establish_association, establish_association_cget, establish_association_echo,
    establish_association_cstore, IMPLICIT_VR_LE, STUDY_ROOT_MOVE,
};
use crate::dimse::scu::cstore::{execute_cstore, find_pc_for_abstract_syntax};
use crate::dimse::scu::echo::execute_cecho;
use crate::dimse::scu::encode::{
    build_c_move_rq, encode_identifier_dataset, encode_str, encode_uid,
    parse_c_store_rq_command, build_c_store_rsp,
};
use crate::tui::state::{GatewayConfig, GatewayState};
use crate::config::{DimseClientConfig, MoveDestinationConfig, RetrieveMethod};
use dicom_ul::association::server::ServerAssociationOptions;

use super::handle_connection;
use crate::pipeline::PipelineRegistry;

const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

pub(in crate::dimse::scp) fn test_backend(
    echo_ok: bool,
    find_result: Vec<InMemDicomObject>,
    find_fail: bool,
    retrieve_result: Vec<InstanceData>,
) -> (Backend, Arc<Mutex<Vec<InstanceData>>>) {
    let store_calls = Arc::new(Mutex::new(Vec::new()));
    let backend = Backend::Test {
        echo_ok,
        find_result: Arc::new(Mutex::new(find_result)),
        find_fail,
        retrieve_result: Arc::new(Mutex::new(retrieve_result)),
        store_calls: Arc::clone(&store_calls),
        retrieve_stream: Arc::new(Mutex::new(None)),
        retrieve_options: Default::default(),
        inventory: None,
    };
    (backend, store_calls)
}

fn test_config() -> Config {
    toml::from_str("").expect("empty TOML → default Config")
}

pub(in crate::dimse::scp) fn test_gateway() -> Arc<GatewayState> {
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

pub(in crate::dimse::scp) fn scu_cfg(port: u16) -> DimseClientConfig {
    DimseClientConfig {
        host: "127.0.0.1".to_string(),
        port,
        calling_ae_title: "TEST-SCU".to_string(),
        called_ae_title: "GATEWAY".to_string(),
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
    }
}

// ── C-ECHO ───────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn cecho_handler_responds_success() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association_echo(&scu_cfg(addr.port()), None).unwrap();
        execute_cecho(&mut assoc, 1).unwrap(); // asserts STATUS_SUCCESS
        crate::test_support::release_ok(assoc.release());
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();

    // The closed association keeps what it negotiated for the admin UI.
    let closed = gateway.closed_scp_assocs.lock().unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].ops, 1);
    let details = closed[0].details.as_deref().expect("negotiation recorded");
    assert!(!details.tls);
    let echo = details
        .contexts
        .iter()
        .find(|c| c.abstract_syntax == VERIFICATION_SOP_CLASS)
        .expect("verification context");
    assert_eq!(echo.result, "accepted");
    assert!(echo.transfer_syntax.is_some());
}

// ── Admission ────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
// Only that the slots come back after a release. That they are back before
// the A-RELEASE-RP goes out is a sub-millisecond ordering this test cannot
// tell apart — the handler finishes too quickly either way.
async fn association_slots_are_given_back_when_the_association_is_released() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let ip: std::net::IpAddr = [127, 0, 0, 1].into();
    let pool = Arc::new(tokio::sync::Semaphore::new(1));
    let peers = crate::limits::PeerLimiter::new(crate::config::PeerCap::Fixed(1));
    let admission = Admission::new(
        Arc::clone(&pool).try_acquire_owned().unwrap(),
        peers.try_admit(ip).unwrap(),
    );

    let (client_pool, client_peers) = (Arc::clone(&pool), Arc::clone(&peers));
    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association_echo(&scu_cfg(addr.port()), None).unwrap();
        execute_cecho(&mut assoc, 1).unwrap();
        crate::test_support::release_ok(assoc.release());
        (client_pool.available_permits(), client_peers.try_admit(ip).is_some())
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, admission).await.unwrap();
    scu.join().unwrap();
    assert_eq!(pool.available_permits(), 1, "global permit returned");
    assert!(peers.try_admit(ip).is_some(), "peer slot returned");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_turned_away_at_the_limit_is_recorded() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let scu = std::thread::spawn(move || {
        establish_association_echo(&scu_cfg(addr.port()), None).is_err()
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let gateway = test_gateway();
    let meter = AssocMeter::start(Arc::clone(&gateway.perf), 42, "127.0.0.1:1".into(), "archive");
    tokio::task::spawn_blocking(move || reject_connection(stream, meter)).await.unwrap();
    assert!(scu.join().unwrap(), "the client is rejected");

    let report = gateway.perf.report(0, 0, 0);
    assert_eq!(report.assocs.len(), 1);
    let assoc = &report.assocs[0];
    assert_eq!((assoc.assoc_id, assoc.outcome.as_str(), assoc.ops), (42, "limit_reached", 0));
    assert!(assoc.setup_us.is_none());
    assert_eq!(report.assoc_summary.total.failed, 1);
}

// ── C-FIND ───────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn cfind_handler_sends_pending_then_success() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association(&scu_cfg(addr.port()), None).unwrap();
        let pc_id = find_study_root_pc(&assoc).unwrap();
        let results = execute_cfind(&mut assoc, pc_id, 1, vec![]).unwrap();
        assert_eq!(results.len(), 2);
        crate::test_support::release_ok(assoc.release());
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let (backend, _) = test_backend(
        true,
        vec![InMemDicomObject::new_empty(), InMemDicomObject::new_empty()],
        false,
        vec![],
    );
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cfind_is_audited_with_its_identifier() {
    use crate::audit::{context::AuditContext, Actor, AuditSink, EventKind, Outcome};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association(&scu_cfg(addr.port()), None).unwrap();
        let pc_id = find_study_root_pc(&assoc).unwrap();
        execute_cfind(&mut assoc, pc_id, 1, vec![]).unwrap();
        crate::test_support::release_ok(assoc.release());
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let (backend, _) = test_backend(true, vec![InMemDicomObject::new_empty()], false, vec![]);
    let gateway = test_gateway();
    let (sink, mut rx) = AuditSink::channel(16);
    gateway.set_audit(Arc::new(AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None))));
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();

    let event = rx.try_recv().expect("one Query record");
    let EventKind::Query { leg, outcome, sop_class, query, .. } = event.kind else {
        panic!("unexpected {:?}", event.kind)
    };
    assert_eq!(outcome, Outcome::Success);
    assert_eq!(sop_class, STUDY_ROOT_FIND);
    assert_eq!(leg.source.ae_title.as_deref(), Some("TEST-SCU"));
    assert!(query.transfer_syntax.is_some(), "a DIMSE query records its transfer syntax");
    assert!(rx.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn cfind_handler_backend_error_sends_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scu = std::thread::spawn(move || {
        // Connect using raw dicom-ul so we can inspect the response status directly.
        let mut assoc = ClientAssociationOptions::new()
            .calling_ae_title("TEST-SCU")
            .called_ae_title("GATEWAY")
            .with_presentation_context(STUDY_ROOT_FIND, vec![IMPLICIT_VR_LE])
            .establish(format!("127.0.0.1:{}", addr.port()))
            .unwrap();

        let pc_id = assoc.presentation_contexts()
            .iter()
            .find(|pc| pc.abstract_syntax == STUDY_ROOT_FIND)
            .map(|pc| pc.id)
            .unwrap();

        // Send C-FIND-RQ command + empty identifier
        assoc.send(&Pdu::PData { data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Command,
            is_last: true,
            data: crate::dimse::scu::encode::build_c_get_rq(STUDY_ROOT_FIND, 1), // reuse any cmd builder
        }]}).unwrap();
        assoc.send(&Pdu::PData { data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Data,
            is_last: true,
            data: vec![],
        }]}).unwrap();

        // Receive C-FIND-RSP — expect FAILURE
        let pdu = assoc.receive().unwrap();
        if let Pdu::PData { data } = pdu {
            let cmd_bytes = data.into_iter()
                .find(|v| v.value_type == PDataValueType::Command)
                .map(|v| v.data)
                .unwrap();
            let cmd = DimseCommand::parse(&cmd_bytes).unwrap();
            assert_ne!(cmd.status, STATUS_SUCCESS, "expected non-success status");
        } else {
            panic!("expected PData");
        }

        let _ = assoc.release();
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let (backend, _) = test_backend(true, vec![], true, vec![]); // find_fail = true
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();
}

// ── C-STORE ──────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn cstore_handler_records_instance() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scu = std::thread::spawn(move || {
        let sop_class = CT_STORAGE.to_string();
        let ts = IMPLICIT_VR_LE.to_string();
        let mut assoc = establish_association_cstore(
            &scu_cfg(addr.port()),
            &[(sop_class.clone(), ts)],
            None,
        ).unwrap();
        let pc_id = find_pc_for_abstract_syntax(&assoc, &sop_class).unwrap();
        execute_cstore(&mut assoc, pc_id, &sop_class, "1.2.3.4.5", vec![0u8; 4].into(), 1, None)
            .unwrap();
        crate::test_support::release_ok(assoc.release());
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let (backend, store_calls) = test_backend(true, vec![], false, vec![]);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();

    let calls = store_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].sop_instance_uid, "1.2.3.4.5");
    assert_eq!(calls[0].sop_class_uid, CT_STORAGE);
}

/// Two instances of one study in one association give one Instances
/// Transferred record naming the caller, the patient and the count.
#[tokio::test(flavor = "multi_thread")]
async fn cstore_association_is_audited_once_per_study() {
    use crate::audit::{context::AuditContext, Actor, AuditSink, EventKind, Outcome, Requestor};
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut obj = InMemDicomObject::new_empty();
    obj.put(DataElement::new(Tag(0x0010, 0x0020), VR::LO, PrimitiveValue::from("P1")));
    obj.put(DataElement::new(Tag(0x0020, 0x000D), VR::UI, PrimitiveValue::from("1.2.3")));
    let dataset = super::super::pdu::encode_dataset(&obj, IMPLICIT_VR_LE).unwrap();

    let scu = std::thread::spawn(move || {
        let sop_class = CT_STORAGE.to_string();
        let mut assoc = establish_association_cstore(
            &scu_cfg(addr.port()),
            &[(sop_class.clone(), IMPLICIT_VR_LE.to_string())],
            None,
        ).unwrap();
        let pc_id = find_pc_for_abstract_syntax(&assoc, &sop_class).unwrap();
        for (i, sop) in ["1.2.3.4.5", "1.2.3.4.6"].into_iter().enumerate() {
            execute_cstore(&mut assoc, pc_id, &sop_class, sop, dataset.clone().into(), i as u16 + 1, None).unwrap();
        }
        crate::test_support::release_ok(assoc.release());
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let gateway = test_gateway();
    let (sink, mut rx) = AuditSink::channel(16);
    gateway.set_audit(Arc::new(AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None))));
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();

    // Emitted once the last per-instance task has added its instance.
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
    let EventKind::InstancesTransferred { leg, outcome, studies, .. } = event.kind else {
        panic!("unexpected {:?}", event.kind)
    };
    assert_eq!(outcome, Outcome::Success);
    assert_eq!(leg.source.ae_title.as_deref(), Some("TEST-SCU"));
    assert_eq!(leg.source.address.as_deref(), Some("127.0.0.1"));
    assert_eq!(leg.requestor, Requestor::Source);
    assert_eq!(studies.len(), 1);
    assert_eq!(studies[0].study_uid, "1.2.3");
    assert_eq!(studies[0].patient.as_ref().map(|p| p.id.as_str()), Some("P1"));
    assert_eq!(studies[0].sop_classes[CT_STORAGE], 2);
    assert!(rx.try_recv().is_err(), "the test backend is not a node of its own: no second leg");
}

#[tokio::test(flavor = "multi_thread")]
async fn cstore_is_measured_per_operation_and_association() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scu = std::thread::spawn(move || {
        let sop_class = CT_STORAGE.to_string();
        let mut assoc = establish_association_cstore(
            &scu_cfg(addr.port()),
            &[(sop_class.clone(), IMPLICIT_VR_LE.to_string())],
            None,
        ).unwrap();
        let pc_id = find_pc_for_abstract_syntax(&assoc, &sop_class).unwrap();
        execute_cstore(&mut assoc, pc_id, &sop_class, "1.2.3.4.5", vec![0u8; 4].into(), 1, None)
            .unwrap();
        crate::test_support::release_ok(assoc.release());
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();

    let report = gateway.perf.report(0, 0, 0);
    assert_eq!(report.ops.len(), 1);
    let op = &report.ops[0];
    assert_eq!((op.kind.as_str(), op.outcome.as_str()), ("c_store", "success"));
    assert_eq!((op.instances, op.bytes, op.status), (1, 4, Some(0x0000)));
    assert_eq!((op.peer.as_str(), op.via.as_str()), ("TEST-SCU", "test"));
    assert_eq!(op.sop_instance_uid.as_deref(), Some("1.2.3.4.5"));
    assert_eq!(op.sop_classes[0].uid, CT_STORAGE);
    assert_eq!(op.sop_classes[0].name, "CT Image Storage");

    assert_eq!(report.assocs.len(), 1, "the association is recorded when the handler returns");
    let assoc = &report.assocs[0];
    assert_eq!((assoc.outcome.as_str(), assoc.ops, assoc.instances), ("released", 1, 1));
    assert!(assoc.setup_us.is_some());
    assert_eq!(op.assoc_id, Some(assoc.assoc_id));
}

// ── C-MOVE helpers ───────────────────────────────────────────────────────────

/// Build a Config containing one named move destination.
fn config_with_dest(ae: &str, host: &str, port: u16) -> Config {
    let mut cfg = test_config();
    cfg.move_destinations = vec![MoveDestinationConfig {
        ae_title: ae.to_string(),
        host: Some(host.to_string()),
        port: Some(port),
        send_rs_url: None,
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        max_associations: None,
    }];
    cfg
}

/// Run as a C-MOVE SCU against `scp_port`: send a STUDY-level C-MOVE-RQ for
/// `study_uid` targeting `dest_aet`, then drain all C-MOVE-RSP responses and
/// return the terminal status.
fn run_cmove_scu(scp_port: u16, dest_aet: &str, study_uid: &str) -> u16 {
    run_cmove_scu_collecting(scp_port, dest_aet, study_uid).0
}

/// Sub-operation counters of a C-MOVE-RSP: remaining, completed, failed.
fn subop_counts(cmd: &[u8]) -> (u16, u16, u16) {
    let mut counts = (0, 0, 0);
    let mut pos = 0;
    while pos + 8 <= cmd.len() {
        let elem = u16::from_le_bytes([cmd[pos + 2], cmd[pos + 3]]);
        let len = u32::from_le_bytes(cmd[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let value = &cmd[pos + 8..pos + 8 + len];
        let us = || u16::from_le_bytes([value[0], value[1]]);
        match elem {
            0x1020 => counts.0 = us(),
            0x1021 => counts.1 = us(),
            0x1022 => counts.2 = us(),
            _ => {}
        }
        pos += 8 + len;
    }
    counts
}

/// [`run_cmove_scu`], also returning the counters of every pending response.
fn run_cmove_scu_collecting(scp_port: u16, dest_aet: &str, study_uid: &str) -> (u16, Vec<(u16, u16, u16)>) {
    let mut pending = Vec::new();
    let mut assoc = ClientAssociationOptions::new()
        .calling_ae_title("TEST-SCU")
        .called_ae_title("GATEWAY")
        .with_presentation_context(STUDY_ROOT_MOVE, vec![IMPLICIT_VR_LE])
        .establish(format!("127.0.0.1:{scp_port}"))
        .unwrap();

    let pc_id = assoc.presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == STUDY_ROOT_MOVE)
        .map(|pc| pc.id)
        .unwrap();

    let id = encode_identifier_dataset(&[
        (0x0008, 0x0052, encode_str("STUDY")),
        (0x0020, 0x000D, encode_uid(study_uid)),
    ]);
    let cmd = build_c_move_rq(STUDY_ROOT_MOVE, dest_aet, 1);

    assoc.send(&Pdu::PData {
        data: vec![
            PDataValue { presentation_context_id: pc_id, value_type: PDataValueType::Command, is_last: true, data: cmd },
            PDataValue { presentation_context_id: pc_id, value_type: PDataValueType::Data,    is_last: true, data: id  },
        ],
    }).unwrap();

    loop {
        match assoc.receive() {
            Ok(Pdu::PData { data }) => {
                if let Some(pdv) = data.into_iter().find(|p| p.value_type == PDataValueType::Command && p.is_last)
                    && let Ok(cmd) = DimseCommand::parse(&pdv.data)
                {
                    if cmd.status == 0xFF00 || cmd.status == 0xFF01 {
                        pending.push(subop_counts(&pdv.data));
                        continue;
                    }
                    let _ = assoc.release();
                    return (cmd.status, pending);
                }
            }
            Ok(Pdu::AbortRQ { .. }) | Err(_) => return (0xC000, pending),
            _ => {}
        }
    }
}

/// Minimal C-STORE SCP destination: accepts one DICOM association, responds to
/// every C-STORE-RQ with success, and records the count of received instances.
/// Returns (port, received_count, thread_handle).
fn start_cstore_dest() -> (u16, Arc<Mutex<usize>>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(Mutex::new(0usize));
    let count_clone = Arc::clone(&count);

    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut opts = ServerAssociationOptions::new()
            .ae_title("DEST-SCP")
            .accept_any()
            .promiscuous(true);
        for &sc in crate::dimse::STORAGE_SOP_CLASSES {
            opts = opts.with_abstract_syntax(sc);
        }
        let mut assoc = opts.establish(stream).unwrap();
        let mut pending_cmd: Vec<u8> = Vec::new();
        loop {
            match assoc.receive() {
                Ok(Pdu::PData { data }) => {
                    for pdv in &data {
                        match pdv.value_type {
                            PDataValueType::Command => {
                                pending_cmd.extend_from_slice(&pdv.data);
                                if pdv.is_last {
                                    let pc_id = pdv.presentation_context_id;
                                    if let Ok((sop_class, sop_instance, msg_id, _)) =
                                        parse_c_store_rq_command(&pending_cmd)
                                    {
                                        *count_clone.lock().unwrap() += 1;
                                        let rsp = build_c_store_rsp(&sop_class, &sop_instance, msg_id, 0x0000);
                                        let _ = assoc.send(&Pdu::PData {
                                            data: vec![PDataValue {
                                                presentation_context_id: pc_id,
                                                value_type: PDataValueType::Command,
                                                is_last: true,
                                                data: rsp,
                                            }],
                                        });
                                    }
                                    pending_cmd.clear();
                                }
                            }
                            PDataValueType::Data => {} // ignore payload bytes
                        }
                    }
                }
                Ok(Pdu::ReleaseRQ) => { let _ = assoc.send(&Pdu::ReleaseRP); break; }
                _ => break,
            }
        }
    });

    (port, count, handle)
}

// ── C-MOVE ───────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn cmove_handler_unknown_destination_sends_failure_rsp() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let scp_port = listener.local_addr().unwrap().port();

    let scu = std::thread::spawn(move || {
        let status = run_cmove_scu(scp_port, "UNKNOWN-AET", "1.2.3.study");
        assert_ne!(status, STATUS_SUCCESS, "unknown destination must not return SUCCESS");
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cmove_handler_empty_retrieve_sends_success_rsp() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let scp_port = listener.local_addr().unwrap().port();

    let scu = std::thread::spawn(move || {
        let status = run_cmove_scu(scp_port, "DEST-SCP", "1.2.3.study");
        assert_eq!(status, STATUS_SUCCESS, "empty retrieve must return SUCCESS");
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    // Dest exists in config but retrieve is empty — gateway never connects to it.
    let cfg = config_with_dest("DEST-SCP", "127.0.0.1", 19999);
    handle_connection(stream, &cfg, &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cmove_handler_forwards_instances_to_destination() {
    let (dest_port, dest_count, dest_handle) = start_cstore_dest();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let scp_port = listener.local_addr().unwrap().port();

    let scu = std::thread::spawn(move || {
        let status = run_cmove_scu(scp_port, "DEST-SCP", "1.2.3.study");
        assert_eq!(status, STATUS_SUCCESS);
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let instances = vec![
        InstanceData { sop_class_uid: CT_STORAGE.to_string(), sop_instance_uid: "1.2.3.4.100".to_string(), transfer_syntax: IMPLICIT_VR_LE.to_string(), payload: Default::default() },
        InstanceData { sop_class_uid: CT_STORAGE.to_string(), sop_instance_uid: "1.2.3.4.101".to_string(), transfer_syntax: IMPLICIT_VR_LE.to_string(), payload: Default::default() },
    ];
    let (backend, _) = test_backend(true, vec![], false, instances);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    let cfg = config_with_dest("DEST-SCP", "127.0.0.1", dest_port);
    handle_connection(stream, &cfg, &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();

    scu.join().unwrap();
    dest_handle.join().unwrap();
    assert_eq!(*dest_count.lock().unwrap(), 2, "destination must receive both instances");
}

/// Every finished sub-operation is reported with a pending C-MOVE-RSP,
/// counting the remaining ones down from what the backend listed.
#[tokio::test(flavor = "multi_thread")]
async fn cmove_handler_reports_progress_with_pending_responses() {
    let (dest_port, dest_count, dest_handle) = start_cstore_dest();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let scp_port = listener.local_addr().unwrap().port();

    let scu = std::thread::spawn(move || run_cmove_scu_collecting(scp_port, "DEST-SCP", "1.2.3.study"));

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let instances = (0..3)
        .map(|i| InstanceData {
            sop_class_uid: CT_STORAGE.to_string(),
            sop_instance_uid: format!("1.2.3.4.30{i}"),
            transfer_syntax: IMPLICIT_VR_LE.to_string(),
            payload: Default::default(),
        })
        .collect();
    let (mut backend, _) = test_backend(true, vec![], false, instances);
    let Backend::Test { inventory, .. } = &mut backend else { unreachable!() };
    *inventory = Some(ScopeInventory { sop_classes: vec![CT_STORAGE.to_string()], instances: 3 });
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    let cfg = config_with_dest("DEST-SCP", "127.0.0.1", dest_port);
    handle_connection(stream, &cfg, &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();

    let (status, pending) = scu.join().unwrap();
    dest_handle.join().unwrap();
    assert_eq!(*dest_count.lock().unwrap(), 3);
    assert_eq!(status, STATUS_SUCCESS);
    assert_eq!(pending, vec![(2, 1, 0), (1, 2, 0), (0, 3, 0)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn cmove_handler_ret_routing_forwards_to_peer() {
    let (dest_port, dest_count, dest_handle) = start_cstore_dest();
    let dest_aet = format!("RET{dest_port}");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let scp_port = listener.local_addr().unwrap().port();

    let scu = std::thread::spawn(move || {
        let status = run_cmove_scu(scp_port, &dest_aet, "1.2.3.study");
        assert_eq!(status, STATUS_SUCCESS);
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let instances = vec![
        InstanceData { sop_class_uid: CT_STORAGE.to_string(), sop_instance_uid: "1.2.3.4.200".to_string(), transfer_syntax: IMPLICIT_VR_LE.to_string(), payload: Default::default() },
    ];
    let (backend, _) = test_backend(true, vec![], false, instances);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();

    scu.join().unwrap();
    dest_handle.join().unwrap();
    assert_eq!(*dest_count.lock().unwrap(), 1, "destination must receive the instance via RET routing");
}

/// The auto-route connects back without TLS: under `[atna] enforce` it is
/// refused as an unknown destination, nothing is sent, and the refusal is
/// a Security Alert.
#[tokio::test(flavor = "multi_thread")]
async fn cmove_handler_refuses_ret_routing_under_atna_enforce() {
    use crate::audit::{context::AuditContext, Actor, AlertKind, AuditSink, EventKind};

    let (dest_port, dest_count, _dest_handle) = start_cstore_dest();
    let dest_aet = format!("RET{dest_port}");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let scp_port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || run_cmove_scu(scp_port, &dest_aet, "1.2.3.study"));

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let instances = vec![
        InstanceData { sop_class_uid: CT_STORAGE.to_string(), sop_instance_uid: "1.2.3.4.210".to_string(), transfer_syntax: IMPLICIT_VR_LE.to_string(), payload: Default::default() },
    ];
    let (backend, _) = test_backend(true, vec![], false, instances);
    let gateway = test_gateway();
    let (sink, mut rx) = AuditSink::channel(16);
    gateway.set_audit(Arc::new(AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None))));
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    let mut cfg = test_config();
    cfg.atna.enforce = true;
    handle_connection(stream, &cfg, &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();

    assert_eq!(scu.join().unwrap(), crate::dimse::STATUS_MOVE_DESTINATION_UNKNOWN);
    assert_eq!(*dest_count.lock().unwrap(), 0, "nothing goes out without TLS");
    let alert = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|e| match e.kind {
        EventKind::SecurityAlert { kind, detail, .. } => Some((kind, detail)),
        _ => None,
    });
    let (kind, detail) = alert.expect("a Security Alert");
    assert_eq!(kind, AlertKind::UseOfRestrictedFunction);
    assert!(detail.contains("enforce"), "{detail}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cmove_handler_missing_dimse_host_sends_failure_rsp() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let scp_port = listener.local_addr().unwrap().port();

    let scu = std::thread::spawn(move || {
        let status = run_cmove_scu(scp_port, "CLOUD-ONLY", "1.2.3.study");
        assert_ne!(status, STATUS_SUCCESS, "destination with no DIMSE host must not return SUCCESS");
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let instances = vec![
        InstanceData { sop_class_uid: CT_STORAGE.to_string(), sop_instance_uid: "1.2.3.4.300".to_string(), transfer_syntax: IMPLICIT_VR_LE.to_string(), payload: Default::default() },
    ];
    let (backend, _) = test_backend(true, vec![], false, instances);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    let mut cfg = test_config();
    cfg.move_destinations = vec![MoveDestinationConfig {
        ae_title: "CLOUD-ONLY".to_string(),
        host: None,
        port: None,
        send_rs_url: Some("https://cloud.example.org/stow".to_string()),
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        max_associations: None,
    }];
    handle_connection(stream, &cfg, &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();
}

// ── C-GET ────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn cget_handler_sends_cstore_sub_operations() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association_cget(&scu_cfg(addr.port()), &StorageContexts::built_in(), None).unwrap();
        let pc_id = find_study_root_get_pc(&assoc).unwrap();
        // Identifier: STUDY level with a StudyInstanceUID
        let id = crate::dimse::scu::encode::encode_identifier_dataset(&[
            (0x0008, 0x0052, crate::dimse::scu::encode::encode_str("STUDY")),
            (0x0020, 0x000D, crate::dimse::scu::encode::encode_uid("1.2.3")),
        ]);
        let results = execute_cget(&mut assoc, pc_id, 1, id).unwrap();
        assert_eq!(results.len(), 2);
        let _ = assoc.release(); // SCP may close first
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let instances = vec![
        InstanceData {
            sop_class_uid: CT_STORAGE.to_string(),
            sop_instance_uid: "1.2.3.4.100".to_string(),
            transfer_syntax: IMPLICIT_VR_LE.to_string(),
            payload: Default::default(), // empty dataset — handler passes raw bytes when TS matches
        },
        InstanceData {
            sop_class_uid: CT_STORAGE.to_string(),
            sop_instance_uid: "1.2.3.4.101".to_string(),
            transfer_syntax: IMPLICIT_VR_LE.to_string(),
            payload: Default::default(),
        },
    ];
    let (backend, _) = test_backend(true, vec![], false, instances);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();
}

/// A caller that asks for a C-GET and then stops reading is cut off by the
/// idle timeout, not left holding the association (and a shutdown) for as
/// long as it stays connected. The instance is larger than any socket
/// buffer, so the gateway's write blocks once the caller stops reading.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_stops_reading_is_cut_off_at_the_idle_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (finished, wait_finished) = std::sync::mpsc::channel::<()>();

    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association_cget(&scu_cfg(addr.port()), &StorageContexts::built_in(), None).unwrap();
        let pc_id = find_study_root_get_pc(&assoc).unwrap();
        let id = crate::dimse::scu::encode::encode_identifier_dataset(&[
            (0x0008, 0x0052, crate::dimse::scu::encode::encode_str("STUDY")),
            (0x0020, 0x000D, crate::dimse::scu::encode::encode_uid("1.2.3")),
        ]);
        crate::dimse::scu::cget::send_request(
            &mut assoc,
            pc_id,
            crate::dimse::scu::encode::build_c_get_rq(crate::dimse::STUDY_ROOT_GET, 1),
            id,
        )
        .unwrap();
        // Ask, then read nothing until the test is over.
        let _ = wait_finished.recv();
        drop(assoc);
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let instances = vec![InstanceData {
        sop_class_uid: CT_STORAGE.to_string(),
        sop_instance_uid: "1.2.3.4.100".to_string(),
        // The negotiated syntax, so the bytes go out as they are (no transcode).
        transfer_syntax: crate::dimse::EXPLICIT_VR_LE.to_string(),
        payload: vec![0u8; 64 << 20].into(),
    }];
    let (backend, _) = test_backend(true, vec![], false, instances);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    let cfg: Config = toml::from_str("[frontend.scp]\nidle_timeout_secs = 1\n").unwrap();

    // On its own task: the handler blocks its thread (block_in_place), so a
    // timeout polled on the same task could never fire.
    let started = std::time::Instant::now();
    let handler = tokio::spawn(async move {
        handle_connection(stream, &cfg, &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await
    });
    // Without the write timeout the handler never returns, so returning at all is
    // the property. The ceiling only names a regression before nextest's 120 s kill:
    // building and sending 64 MB in a debug build took 39 s on a clamped runner,
    // so no tighter constant is safe, and none is needed to catch the fault.
    let handled = tokio::time::timeout(std::time::Duration::from_secs(100), handler).await;
    let took = started.elapsed();
    finished.send(()).unwrap();
    scu.join().unwrap();
    handled
        .unwrap_or_else(|_| panic!("the handler was still blocked after {took:?}: a write with no progress was never cut off"))
        .unwrap()
        .ok();
}

/// A C-GET sends back to its caller: Begin Transferring, then Instances
/// Transferred (Read) with the caller as requesting destination.
#[tokio::test(flavor = "multi_thread")]
async fn cget_is_audited_as_a_transfer_to_the_caller() {
    use crate::audit::{context::AuditContext, Actor, AuditSink, DataAction, EventKind, Outcome, Requestor};
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association_cget(&scu_cfg(addr.port()), &StorageContexts::built_in(), None).unwrap();
        let pc_id = find_study_root_get_pc(&assoc).unwrap();
        let id = crate::dimse::scu::encode::encode_identifier_dataset(&[
            (0x0008, 0x0052, crate::dimse::scu::encode::encode_str("STUDY")),
            (0x0020, 0x000D, crate::dimse::scu::encode::encode_uid("1.2.3")),
        ]);
        assert_eq!(execute_cget(&mut assoc, pc_id, 1, id).unwrap().len(), 2);
        let _ = assoc.release();
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let mut header = InMemDicomObject::new_empty();
    header.put(DataElement::new(Tag(0x0010, 0x0020), VR::LO, PrimitiveValue::from("P1")));
    header.put(DataElement::new(Tag(0x0020, 0x000D), VR::UI, PrimitiveValue::from("1.2.3")));
    let dataset = super::super::pdu::encode_dataset(&header, IMPLICIT_VR_LE).unwrap();
    let instances = ["1.2.3.4.100", "1.2.3.4.101"]
        .map(|sop| InstanceData {
            sop_class_uid: CT_STORAGE.to_string(),
            sop_instance_uid: sop.to_string(),
            transfer_syntax: IMPLICIT_VR_LE.to_string(),
            payload: bytes::Bytes::from(dataset.clone()).into(),
        })
        .to_vec();
    let (backend, _) = test_backend(true, vec![], false, instances);
    let gateway = test_gateway();
    let (sink, mut rx) = AuditSink::channel(16);
    gateway.set_audit(Arc::new(AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None))));
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(matches!(events[0].kind, EventKind::BeginTransferring { .. }));
    let EventKind::InstancesTransferred { leg, action, outcome, studies } = &events[1].kind else {
        panic!("unexpected {:?}", events[1].kind)
    };
    assert_eq!((*action, *outcome), (DataAction::Read, Outcome::Success));
    assert_eq!(leg.destination.ae_title.as_deref(), Some("TEST-SCU"));
    assert_eq!(leg.requestor, Requestor::Destination);
    assert_eq!(studies[0].sop_classes[CT_STORAGE], 2);
}

/// Instances the backend's PACS failed to send are counted as failed in
/// the C-GET response to the requester, not dropped silently.
#[tokio::test(flavor = "multi_thread")]
async fn cget_handler_reports_sub_operations_the_backend_lost() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association_cget(&scu_cfg(addr.port()), &StorageContexts::built_in(), None).unwrap();
        let pc_id = find_study_root_get_pc(&assoc).unwrap();
        let id = crate::dimse::scu::encode::encode_identifier_dataset(&[
            (0x0008, 0x0052, crate::dimse::scu::encode::encode_str("STUDY")),
            (0x0020, 0x000D, crate::dimse::scu::encode::encode_uid("1.2.3")),
        ]);
        let mut received = 0;
        let failed = crate::dimse::scu::cget::execute_cget_with(&mut assoc, pc_id, 1, id, &mut |_| {
            received += 1;
            true
        })
        .unwrap()
        .failed;
        let _ = assoc.release();
        (received, failed)
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    tx.send(Ok(InstanceData {
        sop_class_uid: CT_STORAGE.to_string(),
        sop_instance_uid: "1.2.3.4.100".to_string(),
        transfer_syntax: IMPLICIT_VR_LE.to_string(),
        payload: Default::default(),
    })).await.unwrap();
    tx.send(Err(crate::error::GatewayError::SubOperationsFailed(5).into())).await.unwrap();
    drop(tx);
    let backend = Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(vec![])),
        find_fail: false,
        retrieve_result: Arc::new(Mutex::new(vec![])),
        store_calls: Arc::new(Mutex::new(vec![])),
        retrieve_stream: Arc::new(Mutex::new(Some(rx))),
        retrieve_options: Default::default(),
        inventory: None,
    };
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    assert_eq!(scu.join().unwrap(), (1, 5), "one delivered, five reported as failed");
}

/// A file-backed payload (a large instance from the archive) reaches the
/// SCU byte for byte, across read-block and PDV boundaries.
#[tokio::test(flavor = "multi_thread")]
async fn cget_handler_streams_a_file_backed_payload() {
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;
    use std::io::Write;

    let mut obj = InMemDicomObject::new_empty();
    obj.put(DataElement::new(Tag(0x0008, 0x0018), VR::UI, PrimitiveValue::from("1.2.3.4.100")));
    let pixels: Vec<u8> = (0..1_600_000u32).map(|i| (i % 251) as u8).collect();
    obj.put(DataElement::new(Tag(0x7FE0, 0x0010), VR::OB, PrimitiveValue::from(pixels)));
    let mut dataset = Vec::new();
    obj.write_dataset_with_ts(&mut dataset, &EXPLICIT_VR_LITTLE_ENDIAN.erased()).unwrap();
    assert!(dataset.len() > crate::backend::FILE_CHUNK, "must span more than one read block");

    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(b"HEADER").unwrap();
    tmp.write_all(&dataset).unwrap();
    let file = std::fs::File::open(tmp.path()).unwrap();
    let payload = crate::backend::Payload::File(crate::backend::FileSlice::new(file, 6, dataset.len() as u64));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let expected = dataset.clone();
    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association_cget(&scu_cfg(addr.port()), &StorageContexts::built_in(), None).unwrap();
        let pc_id = find_study_root_get_pc(&assoc).unwrap();
        let id = crate::dimse::scu::encode::encode_identifier_dataset(&[
            (0x0008, 0x0052, crate::dimse::scu::encode::encode_str("STUDY")),
            (0x0020, 0x000D, crate::dimse::scu::encode::encode_uid("1.2.3")),
        ]);
        let results = execute_cget(&mut assoc, pc_id, 1, id).unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].dataset_bytes[..] == expected[..], "dataset must arrive byte for byte");
        let _ = assoc.release();
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let instances = vec![InstanceData {
        sop_class_uid: CT_STORAGE.to_string(),
        sop_instance_uid: "1.2.3.4.100".to_string(),
        transfer_syntax: "1.2.840.10008.1.2.1".to_string(),
        payload,
    }];
    let (backend, _) = test_backend(true, vec![], false, instances);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();
}

/// Regression guard for the removed `dicom-ul-patched` role-selection echo.
///
/// A strict C-GET SCU (e.g. pynetdicom >= 2.0) proposes the Storage **SCP**
/// role for the sub-operation SOP classes and requires the acceptor to
/// confirm it in the Association-AC. `GatewayRoleNegotiation` restores that
/// behaviour natively on dicom-ul 0.10 (replacing the fork's raw 0x54 echo).
/// Without `.with_negotiation(GatewayRoleNegotiation)` in `handle_connection`,
/// the AC would carry no role item and `requestor_roles_for(...).scp` would
/// default to `false` — so this test fails, pinning the behaviour.
#[tokio::test(flavor = "multi_thread")]
async fn cget_scp_role_is_confirmed_in_ac() {
    use dicom_ul::association::Association;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scu = std::thread::spawn(move || {
        // Propose the Storage SCP role, as a C-GET SCU does to receive the
        // sub-operation C-STOREs.
        let assoc = ClientAssociationOptions::new()
            .calling_ae_title("TEST-SCU")
            .called_ae_title("GATEWAY")
            .with_presentation_context(CT_STORAGE, vec![IMPLICIT_VR_LE])
            .with_role_selection(CT_STORAGE, false, true)
            .establish(format!("127.0.0.1:{}", addr.port()))
            .unwrap();
        let scp_confirmed = assoc.requestor_roles_for(CT_STORAGE).scp;
        let _ = assoc.release();
        scp_confirmed
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();

    let scp_confirmed = scu.join().unwrap();
    assert!(
        scp_confirmed,
        "acceptor must confirm the proposed Storage SCP role in the Association-AC",
    );
}

// ── Private SOP classes ──────────────────────────────────────────────────────

const PRIVATE_STORAGE: &str = "1.2.826.0.1.3680043.2.1234.5.1";
const MODALITY_WORKLIST_FIND: &str = "1.2.840.10008.5.1.4.31";
const MPPS: &str = "1.2.840.10008.3.1.2.3.3";
const N_CREATE_RQ: u16 = 0x0140;

fn config_accepting(extra: &[&str], accept_unknown: bool) -> Config {
    let mut cfg = test_config();
    cfg.frontend.scp.extra_sop_classes = extra.iter().map(|s| s.to_string()).collect();
    cfg.frontend.scp.accept_unknown_sop_classes = accept_unknown;
    cfg
}

/// Accept one connection on `listener` and run it to completion.
async fn serve_one(listener: TcpListener, cfg: &Config, backend: &Backend) {
    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await.unwrap();
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, cfg, backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
}

/// A DIMSE command set with an arbitrary command field.
fn command_set(command_field: u16, sop_class: &str, message_id: u16, has_dataset: bool) -> Vec<u8> {
    fn element(element: u16, value: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0];
        out.extend(element.to_le_bytes());
        out.extend((value.len() as u32).to_le_bytes());
        out.extend(value);
        out
    }
    let mut uid = sop_class.as_bytes().to_vec();
    if uid.len() % 2 == 1 {
        uid.push(0);
    }
    let dataset_type: u16 = if has_dataset { 0x0000 } else { 0x0101 };
    let mut tail = element(0x0002, &uid);
    tail.extend(element(0x0100, &command_field.to_le_bytes()));
    tail.extend(element(0x0110, &message_id.to_le_bytes()));
    tail.extend(element(0x0800, &dataset_type.to_le_bytes()));
    let mut out = element(0x0000, &(tail.len() as u32).to_le_bytes());
    out.extend(tail);
    out
}

fn pc_for(assoc: &dicom_ul::ClientAssociation<std::net::TcpStream>, sop_class: &str) -> u8 {
    assoc.presentation_contexts().iter()
        .find(|pc| pc.abstract_syntax == sop_class)
        .map(|pc| pc.id)
        .unwrap()
}

/// Propose `sop_class` next to Verification — so the association
/// establishes either way — and report whether it was accepted.
async fn proposal_is_accepted(cfg: Config, sop_class: &'static str) -> bool {
    use dicom_ul::pdu::PresentationContextResultReason;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let assoc = ClientAssociationOptions::new()
            .calling_ae_title("TEST-SCU")
            .called_ae_title("GATEWAY")
            .with_presentation_context(VERIFICATION_SOP_CLASS, vec![IMPLICIT_VR_LE])
            .with_presentation_context(sop_class, vec![IMPLICIT_VR_LE])
            .establish(format!("127.0.0.1:{port}"))
            .unwrap();
        let accepted = assoc.presentation_contexts().iter().any(|pc| {
            pc.abstract_syntax == sop_class && pc.reason == PresentationContextResultReason::Acceptance
        });
        let _ = assoc.release();
        accepted
    });
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    serve_one(listener, &cfg, &backend).await;
    scu.join().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_storage_class_is_refused_by_default() {
    assert!(!proposal_is_accepted(test_config(), PRIVATE_STORAGE).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unlisted_private_class_is_accepted_when_unknown_classes_are() {
    assert!(proposal_is_accepted(config_accepting(&[], true), PRIVATE_STORAGE).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listed_private_class_is_stored_with_its_uid_intact() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let pairs = [(PRIVATE_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())];
        let mut assoc = establish_association_cstore(&scu_cfg(port), &pairs, None).unwrap();
        let pc_id = find_pc_for_abstract_syntax(&assoc, PRIVATE_STORAGE).expect("context accepted");
        execute_cstore(&mut assoc, pc_id, PRIVATE_STORAGE, "1.2.3.4.5", vec![0u8; 4].into(), 1, None)
            .unwrap();
        crate::test_support::release_ok(assoc.release());
    });
    let (backend, store_calls) = test_backend(true, vec![], false, vec![]);
    serve_one(listener, &config_accepting(&[PRIVATE_STORAGE], false), &backend).await;
    scu.join().unwrap();

    let calls = store_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].sop_class_uid, PRIVATE_STORAGE);
}

fn private_instance_bytes() -> Vec<u8> {
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;

    let mut obj = InMemDicomObject::new_empty();
    for (tag, value) in [
        (Tag(0x0008, 0x0016), PRIVATE_STORAGE),
        (Tag(0x0008, 0x0018), "1.2.3.4.5"),
        (Tag(0x0020, 0x000D), "1.2.3"),
        (Tag(0x0020, 0x000E), "1.2.3.4"),
    ] {
        obj.put(DataElement::new(tag, VR::UI, PrimitiveValue::from(value)));
    }
    let mut bytes = Vec::new();
    obj.write_dataset_with_ts(&mut bytes, &IMPLICIT_VR_LITTLE_ENDIAN.erased()).unwrap();
    bytes
}

/// C-GET study 1.2.3, proposing the private class with the SCP role.
/// Returns the instances received and the operation's outcome.
fn cget_private_study(port: u16) -> (usize, crate::error::Result<CGetOutcome>) {
    let mut assoc = ClientAssociationOptions::new()
        .calling_ae_title("TEST-SCU")
        .called_ae_title("GATEWAY")
        .with_presentation_context(STUDY_ROOT_GET, vec![IMPLICIT_VR_LE])
        .with_presentation_context(PRIVATE_STORAGE, vec![IMPLICIT_VR_LE])
        .with_role_selection(PRIVATE_STORAGE, false, true)
        .establish(format!("127.0.0.1:{port}"))
        .unwrap();
    let pc_id = find_study_root_get_pc(&assoc).unwrap();
    let id = encode_identifier_dataset(&[
        (0x0008, 0x0052, encode_str("STUDY")),
        (0x0020, 0x000D, encode_uid("1.2.3")),
    ]);
    let mut received = 0;
    let outcome = execute_cget_with(&mut assoc, pc_id, 1, id, &mut |result| {
        assert_eq!(result.sop_class_uid, PRIVATE_STORAGE);
        received += 1;
        true
    });
    let _ = assoc.release();
    (received, outcome)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_class_round_trips_through_the_archive_only_when_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let store = tokio::task::spawn_blocking(move || crate::archive::ArchiveStore::open(path))
        .await.unwrap().unwrap();
    let backend = Backend::LocalArchive(Arc::new(store));
    let listed = config_accepting(&[PRIVATE_STORAGE], false);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let pairs = [(PRIVATE_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())];
        let mut assoc = establish_association_cstore(&scu_cfg(port), &pairs, None).unwrap();
        let pc_id = find_pc_for_abstract_syntax(&assoc, PRIVATE_STORAGE).unwrap();
        execute_cstore(&mut assoc, pc_id, PRIVATE_STORAGE, "1.2.3.4.5", private_instance_bytes().into(), 1, None)
            .unwrap();
        crate::test_support::release_ok(assoc.release());
    });
    serve_one(listener, &listed, &backend).await;
    scu.join().unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || cget_private_study(port));
    serve_one(listener, &listed, &backend).await;
    let (received, outcome) = scu.join().unwrap();
    assert_eq!(received, 1);
    assert!(matches!(outcome, Ok(CGetOutcome { status: 0x0000, failed: 0, .. })), "{outcome:?}");

    // Not listed: the requester's storage context is refused, so the one
    // sub-operation fails and the C-GET as a whole does — counted, and
    // shown as refused by the gateway.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || cget_private_study(port));
    serve_one(listener, &test_config(), &backend).await;
    let (received, outcome) = scu.join().unwrap();
    assert_eq!(received, 0);
    assert!(
        matches!(outcome, Ok(CGetOutcome { status: 0xC000, failed: 1, received: 0 })),
        "{outcome:?}",
    );
}

/// Regression guard: `handle_cfind` never looks at the SOP class, so a
/// worklist query used to be answered with study matches.
#[tokio::test(flavor = "multi_thread")]
async fn a_worklist_query_is_refused_without_matches() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let mut assoc = ClientAssociationOptions::new()
            .calling_ae_title("TEST-SCU")
            .called_ae_title("GATEWAY")
            .with_presentation_context(MODALITY_WORKLIST_FIND, vec![IMPLICIT_VR_LE])
            .establish(format!("127.0.0.1:{port}"))
            .unwrap();
        let pc_id = pc_for(&assoc, MODALITY_WORKLIST_FIND);
        let id = encode_identifier_dataset(&[(0x0010, 0x0010, encode_str(""))]);
        assoc.send(&Pdu::PData { data: vec![
            PDataValue {
                presentation_context_id: pc_id,
                value_type: PDataValueType::Command,
                is_last: true,
                data: command_set(C_FIND_RQ, MODALITY_WORKLIST_FIND, 1, true),
            },
            PDataValue { presentation_context_id: pc_id, value_type: PDataValueType::Data, is_last: true, data: id },
        ]}).unwrap();
        let Ok(Pdu::PData { data }) = assoc.receive() else { panic!("expected a response") };
        let cmd_bytes = data.into_iter().find(|v| v.value_type == PDataValueType::Command).unwrap().data;
        let cmd = DimseCommand::parse(&cmd_bytes).unwrap();
        let _ = assoc.release();
        (cmd.command_field, cmd.status)
    });
    // A match the backend would happily return.
    let (backend, _) = test_backend(true, vec![InMemDicomObject::new_empty()], false, vec![]);
    serve_one(listener, &config_accepting(&[], true), &backend).await;
    assert_eq!(scu.join().unwrap(), (C_FIND_RSP, STATUS_SOP_CLASS_NOT_SUPPORTED));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dimse_n_request_aborts_the_association_instead_of_hanging() {
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let mut assoc = ClientAssociationOptions::new()
            .calling_ae_title("TEST-SCU")
            .called_ae_title("GATEWAY")
            .with_presentation_context(MPPS, vec![IMPLICIT_VR_LE])
            .read_timeout(Duration::from_secs(30))
            .establish(format!("127.0.0.1:{port}"))
            .unwrap();
        let pc_id = pc_for(&assoc, MPPS);
        assoc.send(&Pdu::PData { data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Command,
            is_last: true,
            data: command_set(N_CREATE_RQ, MPPS, 1, false),
        }]}).unwrap();
        let started = Instant::now();
        let reply = assoc.receive();
        (started.elapsed(), matches!(reply, Ok(Pdu::PData { .. })))
    });
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    tokio::time::timeout(
        Duration::from_secs(10),
        serve_one(listener, &config_accepting(&[], true), &backend),
    )
    .await
    .expect("the handler must not wait on the peer");
    let (elapsed, got_response) = scu.join().unwrap();
    assert!(!got_response, "no N-RSP is synthesised");
    assert!(elapsed < Duration::from_secs(10), "the peer saw the abort, not its read timeout");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_c_cancel_is_ignored() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association_echo(&scu_cfg(port), None).unwrap();
        let pc_id = pc_for(&assoc, VERIFICATION_SOP_CLASS);
        assoc.send(&Pdu::PData { data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Command,
            is_last: true,
            data: command_set(C_CANCEL_RQ, "", 7, false),
        }]}).unwrap();
        execute_cecho(&mut assoc, 2).unwrap();
        crate::test_support::release_ok(assoc.release());
    });
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    serve_one(listener, &test_config(), &backend).await;
    scu.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_scp_role_is_confirmed_for_a_private_class() {
    use dicom_ul::association::Association;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let assoc = ClientAssociationOptions::new()
            .calling_ae_title("TEST-SCU")
            .called_ae_title("GATEWAY")
            .with_presentation_context(PRIVATE_STORAGE, vec![IMPLICIT_VR_LE])
            .with_role_selection(PRIVATE_STORAGE, false, true)
            .establish(format!("127.0.0.1:{port}"))
            .unwrap();
        let scp_confirmed = assoc.requestor_roles_for(PRIVATE_STORAGE).scp;
        let _ = assoc.release();
        scp_confirmed
    });
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    serve_one(listener, &config_accepting(&[PRIVATE_STORAGE], false), &backend).await;
    assert!(scu.join().unwrap(), "the Storage SCP role must be confirmed for a private class");
}

// ── Plan 21: what a C-GET requester can receive ─────────────────────────────

use crate::backend::{BackendTrait, InstanceId};

const MR_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.4";
const RT_DOSE_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.481.2";

fn cget_study_identifier() -> Vec<u8> {
    encode_identifier_dataset(&[
        (0x0008, 0x0052, encode_str("STUDY")),
        (0x0020, 0x000D, encode_uid("1.2.3")),
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn the_backend_is_told_the_storage_classes_the_requester_accepted() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let mut assoc = ClientAssociationOptions::new()
            .calling_ae_title("TEST-SCU")
            .called_ae_title("GATEWAY")
            .with_presentation_context(STUDY_ROOT_GET, vec![IMPLICIT_VR_LE])
            .with_presentation_context(crate::dimse::VERIFICATION_SOP_CLASS, vec![IMPLICIT_VR_LE])
            .with_presentation_context(CT_STORAGE, vec![IMPLICIT_VR_LE])
            .with_presentation_context(PRIVATE_STORAGE, vec![IMPLICIT_VR_LE])
            .with_presentation_context(MR_STORAGE, vec![IMPLICIT_VR_LE])
            .with_presentation_context(RT_DOSE_STORAGE, vec![IMPLICIT_VR_LE])
            .establish(format!("127.0.0.1:{port}"))
            .unwrap();
        let pc_id = find_study_root_get_pc(&assoc).unwrap();
        execute_cget_with(&mut assoc, pc_id, 1, cget_study_identifier(), &mut |_| true).unwrap();
        let _ = assoc.release();
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();
    scu.join().unwrap();

    let Backend::Test { retrieve_options, .. } = &backend else { unreachable!() };
    let expected = [CT_STORAGE, MR_STORAGE, RT_DOSE_STORAGE].map(String::from).to_vec();
    assert_eq!(
        *retrieve_options.lock().unwrap(),
        [crate::backend::RetrieveOptions { storage_classes: Some(expected), ..Default::default() }],
        "verification, Q/R and the refused private context are not storage classes it can receive",
    );
    let refused = gateway.sop_classes.refused();
    assert_eq!(refused.len(), 1);
    assert_eq!((refused[0].peer_aet.as_str(), refused[0].sop_class_uid.as_str()), ("TEST-SCU", PRIVATE_STORAGE));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_instance_the_requester_proposed_no_context_for_is_counted_as_not_offered() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let mut assoc = ClientAssociationOptions::new()
            .calling_ae_title("ARCHIVE2")
            .called_ae_title("GATEWAY")
            .with_presentation_context(STUDY_ROOT_GET, vec![IMPLICIT_VR_LE])
            .with_presentation_context(MR_STORAGE, vec![IMPLICIT_VR_LE])
            .establish(format!("127.0.0.1:{port}"))
            .unwrap();
        let pc_id = find_study_root_get_pc(&assoc).unwrap();
        let outcome = execute_cget_with(&mut assoc, pc_id, 1, cget_study_identifier(), &mut |_| true).unwrap();
        let _ = assoc.release();
        outcome
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let ct = InstanceData {
        sop_class_uid: CT_STORAGE.to_string(),
        sop_instance_uid: "1.2.3.4.100".to_string(),
        transfer_syntax: IMPLICIT_VR_LE.to_string(),
        payload: Default::default(),
    };
    let (backend, _) = test_backend(true, vec![], false, vec![ct.clone(), InstanceData {
        sop_instance_uid: "1.2.3.4.101".to_string(), ..ct
    }]);
    let gateway = test_gateway();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    guard.set_aet("ARCHIVE2");
    handle_connection(stream, &test_config(), &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await.unwrap();

    let outcome = scu.join().unwrap();
    assert_eq!((outcome.status, outcome.failed), (0xC000, 2));
    let not_offered = gateway.sop_classes.not_offered();
    assert_eq!(not_offered.len(), 1);
    assert_eq!(
        (not_offered[0].peer_aet.as_str(), not_offered[0].sop_class_uid.as_str(), not_offered[0].instances),
        ("ARCHIVE2", CT_STORAGE, 2),
    );
}

/// The final C-GET-RSP says why it failed — Error Comment — and which
/// instances did — Failed SOP Instance UID List in its identifier — so a
/// requester missing a storage context can tell, not just see 0xC000.
///
/// Proposed and refused is told apart from never proposed: the first is
/// the gateway's doing, the second the requester's.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_c_get_says_why_and_lists_the_failed_instances() {
    // Only MR proposed: the CT instances' class was never offered.
    let (comment, failed) = failed_cget(MR_STORAGE, CT_STORAGE).await;
    assert_eq!(comment, format!("Not proposed by requester: {CT_STORAGE}"));
    assert_eq!(failed, ["1.2.3.4.100", "1.2.3.4.101"]);

    // The private class proposed, but not on the gateway's list.
    let (comment, _) = failed_cget(PRIVATE_STORAGE, PRIVATE_STORAGE).await;
    assert_eq!(comment, format!("Context refused by gateway: {PRIVATE_STORAGE}"));
}

/// C-GET two instances of `stored` class, proposing storage for `proposed`
/// only; the final response's Error Comment and Failed SOP Instance UIDs.
async fn failed_cget(proposed: &'static str, stored: &str) -> (String, Vec<String>) {
    use dicom_core::Tag;
    use crate::dimse::scp::pdu::decode_dataset;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let mut assoc = ClientAssociationOptions::new()
            .calling_ae_title("VIEWER")
            .called_ae_title("GATEWAY")
            .with_presentation_context(STUDY_ROOT_GET, vec![IMPLICIT_VR_LE])
            .with_presentation_context(proposed, vec![IMPLICIT_VR_LE])
            .establish(format!("127.0.0.1:{port}"))
            .unwrap();
        let pc_id = pc_for(&assoc, STUDY_ROOT_GET);
        assoc.send(&Pdu::PData { data: vec![
            PDataValue {
                presentation_context_id: pc_id,
                value_type: PDataValueType::Command,
                is_last: true,
                data: command_set(0x0010, STUDY_ROOT_GET, 1, true),
            },
            PDataValue {
                presentation_context_id: pc_id,
                value_type: PDataValueType::Data,
                is_last: true,
                data: cget_study_identifier(),
            },
        ]}).unwrap();

        let mut pdvs: Vec<PDataValue> = Vec::new();
        let mut next = |assoc: &mut dicom_ul::ClientAssociation<std::net::TcpStream>| loop {
            if !pdvs.is_empty() {
                break pdvs.remove(0);
            }
            let Ok(Pdu::PData { data }) = assoc.receive() else { panic!("expected P-DATA") };
            pdvs.extend(data);
        };
        let final_cmd = loop {
            let pdv = next(&mut assoc);
            assert_eq!(pdv.value_type, PDataValueType::Command);
            if DimseCommand::parse(&pdv.data).unwrap().status != 0xFF00 {
                break pdv.data;
            }
        };
        let identifier = next(&mut assoc);
        assert_eq!(identifier.value_type, PDataValueType::Data);
        let _ = assoc.release();
        (final_cmd, identifier.data)
    });

    let instance = InstanceData {
        sop_class_uid: stored.to_string(),
        sop_instance_uid: "1.2.3.4.100".to_string(),
        transfer_syntax: IMPLICIT_VR_LE.to_string(),
        payload: Default::default(),
    };
    let (backend, _) = test_backend(true, vec![], false, vec![instance.clone(), InstanceData {
        sop_instance_uid: "1.2.3.4.101".to_string(), ..instance
    }]);
    serve_one(listener, &test_config(), &backend).await;
    let (final_cmd, identifier) = scu.join().unwrap();

    let cmd = DimseCommand::parse(&final_cmd).unwrap();
    assert_eq!((cmd.status, cmd.dataset_type != 0x0101), (0xC000, true));
    let comment = decode_dataset(&final_cmd, IMPLICIT_VR_LE).unwrap()
        .element(Tag(0x0000, 0x0902)).unwrap().to_str().unwrap().trim().to_string();
    let failed = decode_dataset(&identifier, IMPLICIT_VR_LE).unwrap()
        .element(Tag(0x0008, 0x0058)).unwrap().to_multi_str().unwrap().to_vec();
    (comment, failed)
}

// ── Plan 21: recovery against the gateway's own archive SCP ─────────────────

fn instance_in_series(sop_class: &str, sop_uid: &str) -> InstanceData {
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;

    let mut obj = InMemDicomObject::new_empty();
    for (tag, value) in [
        (Tag(0x0008, 0x0016), sop_class),
        (Tag(0x0008, 0x0018), sop_uid),
        (Tag(0x0020, 0x000D), "1.2.3"),
        (Tag(0x0020, 0x000E), "1.2.3.4"),
    ] {
        obj.put(DataElement::new(tag, VR::UI, PrimitiveValue::from(value)));
    }
    let mut bytes = Vec::new();
    obj.write_dataset_with_ts(&mut bytes, &IMPLICIT_VR_LITTLE_ENDIAN.erased()).unwrap();
    InstanceData {
        sop_class_uid: sop_class.to_string(),
        sop_instance_uid: sop_uid.to_string(),
        transfer_syntax: IMPLICIT_VR_LE.to_string(),
        payload: bytes.into(),
    }
}

/// The gateway SCP over an archive holding one CT and one private-class
/// instance in series 1.2.3.4, accepting `extra` classes. Serves every
/// connection until the test ends; returns its port and a connection count.
async fn archive_pacs(
    dir: &std::path::Path,
    extra: &[&str],
) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    let instances = [instance_in_series(CT_STORAGE, "1.2.3.4.1"), instance_in_series(PRIVATE_STORAGE, "1.2.3.4.5")];
    archive_pacs_holding(dir, extra, &instances).await
}

/// [`archive_pacs`] holding `instances` instead.
async fn archive_pacs_holding(
    dir: &std::path::Path,
    extra: &[&str],
    instances: &[InstanceData],
) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let path = dir.to_path_buf();
    let store = tokio::task::spawn_blocking(move || crate::archive::ArchiveStore::open(path))
        .await.unwrap().unwrap();
    let backend = Arc::new(Backend::LocalArchive(Arc::new(store)));
    for instance in instances {
        backend.store(instance, None).await.unwrap();
    }

    let cfg = Arc::new(config_accepting(extra, false));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let connections = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&connections);
    tokio::spawn(async move {
        let gateway = test_gateway();
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            let stream = stream.into_std().unwrap();
            stream.set_nonblocking(false).unwrap();
            let (cfg, backend, gateway) = (Arc::clone(&cfg), Arc::clone(&backend), Arc::clone(&gateway));
            tokio::spawn(async move {
                let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
                let _ = handle_connection(stream, &cfg, &backend, None, &PipelineRegistry::default(), guard, Admission::default()).await;
            });
        }
    });
    (port, connections)
}

/// Retrieve series 1.2.3.4 through `relay`; returns the instance UIDs
/// received, sorted, and the errors.
async fn retrieve_series(relay: &Backend) -> (Vec<String>, Vec<String>) {
    let id = InstanceId::Series { study_uid: "1.2.3".to_string(), series_uid: "1.2.3.4".to_string() };
    let mut rx = relay.retrieve(&id, None, &Default::default()).await.unwrap();
    let (mut uids, mut errors) = (Vec::new(), Vec::new());
    while let Some(item) = rx.recv().await {
        match item {
            Ok(instance) => uids.push(instance.sop_instance_uid),
            Err(e) => errors.push(format!("{e:#}")),
        }
    }
    uids.sort();
    (uids, errors)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_instance_of_an_unproposed_class_is_recovered_and_its_class_learned() {
    use std::sync::atomic::Ordering;

    let dir = tempfile::tempdir().unwrap();
    let (port, connections) = archive_pacs(dir.path(), &[PRIVATE_STORAGE]).await;
    let relay = Backend::dimse(scu_cfg(port), None).expect("DIMSE backend");

    let (uids, errors) = retrieve_series(&relay).await;
    assert_eq!(uids, ["1.2.3.4.1", "1.2.3.4.5"], "{errors:?}");
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(connections.load(Ordering::SeqCst), 2, "C-GET with the inventory C-FIND on it, recovery C-GET");
    assert_eq!(relay.learned_sop_classes(), [PRIVATE_STORAGE]);

    let (uids, errors) = retrieve_series(&relay).await;
    assert_eq!(uids, ["1.2.3.4.1", "1.2.3.4.5"], "{errors:?}");
    assert_eq!(connections.load(Ordering::SeqCst), 3, "the learned class is proposed up front");
}

/// A split retrieve asks for instances by UID lists; the gateway's own
/// SCP must retrieve each UID, not read the list as one UID and report
/// success with nothing sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_retrieve_from_the_gateway_scp_gets_every_instance() {
    let dir = tempfile::tempdir().unwrap();
    let sops: Vec<String> = (1..=7).map(|i| format!("1.2.3.4.{i}")).collect();
    let instances: Vec<_> = sops.iter().map(|sop| instance_in_series(CT_STORAGE, sop)).collect();
    let (port, _) = archive_pacs_holding(dir.path(), &[], &instances).await;
    let mut cfg = scu_cfg(port);
    cfg.parallel_retrieve_threshold = 2;
    cfg.retrieve_associations = 3;
    cfg.max_connections = 4;
    let relay = Backend::dimse(cfg, None).expect("DIMSE backend");

    let (uids, errors) = retrieve_series(&relay).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(uids, sops, "every instance of the split arrives");
}

/// With one connection a split retrieve runs on the operation's own
/// permit instead of waiting for a second one that can never come free.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_retrieve_works_within_a_single_connection() {
    let dir = tempfile::tempdir().unwrap();
    let sops: Vec<String> = (1..=5).map(|i| format!("1.2.3.4.{i}")).collect();
    let instances: Vec<_> = sops.iter().map(|sop| instance_in_series(CT_STORAGE, sop)).collect();
    let (port, _) = archive_pacs_holding(dir.path(), &[], &instances).await;
    let mut cfg = scu_cfg(port);
    cfg.parallel_retrieve_threshold = 2;
    cfg.retrieve_associations = 3;
    cfg.max_connections = 1;
    cfg.acquire_timeout_secs = 3;
    let relay = Backend::dimse(cfg, None).expect("DIMSE backend");

    let (uids, errors) = retrieve_series(&relay).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(uids, sops);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_of_a_proposed_class_is_reported_without_a_second_c_get() {
    use std::sync::atomic::Ordering;

    let dir = tempfile::tempdir().unwrap();
    // The PACS refuses the private class the relay proposes.
    let (port, connections) = archive_pacs(dir.path(), &[]).await;
    let mut cfg = scu_cfg(port);
    cfg.extra_sop_classes = vec![PRIVATE_STORAGE.to_string()];
    let relay = Backend::dimse(cfg, None).expect("DIMSE backend");

    let (uids, errors) = retrieve_series(&relay).await;
    assert_eq!(uids, ["1.2.3.4.1"]);
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("failed 1 sub-operation"), "{errors:?}");
    assert_eq!(connections.load(Ordering::SeqCst), 1, "C-GET and its inventory, on one association");
    assert!(relay.learned_sop_classes().is_empty());
}

// ── Disabled services ─────────────────────────────────────────────────────

fn config_disabling(disabled: &[crate::config::DimseService]) -> Config {
    let mut cfg = test_config();
    cfg.frontend.scp.disabled_services = disabled.to_vec();
    cfg
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_service_is_not_negotiated_and_the_others_are() {
    use crate::config::DimseService::CGet;
    assert!(!proposal_is_accepted(config_disabling(&[CGet]), STUDY_ROOT_GET).await);
    assert!(proposal_is_accepted(config_disabling(&[CGet]), STUDY_ROOT_FIND).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn storage_classes_stay_negotiable_while_c_get_needs_them() {
    use crate::config::DimseService::{CGet, CStore};
    assert!(proposal_is_accepted(config_disabling(&[CStore]), CT_STORAGE).await);
    assert!(!proposal_is_accepted(config_disabling(&[CStore, CGet]), CT_STORAGE).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_c_store_with_the_service_off_is_refused_and_not_stored() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let pairs = [(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())];
        let mut assoc = establish_association_cstore(&scu_cfg(port), &pairs, None).unwrap();
        let pc_id = find_pc_for_abstract_syntax(&assoc, CT_STORAGE).expect("kept for C-GET");
        let outcome = execute_cstore(&mut assoc, pc_id, CT_STORAGE, "1.2.3.4.5", vec![0u8; 4].into(), 1, None);
        let _ = assoc.release();
        outcome
    });
    let (backend, store_calls) = test_backend(true, vec![], false, vec![]);
    serve_one(listener, &config_disabling(&[crate::config::DimseService::CStore]), &backend).await;

    let outcome = scu.join().unwrap();
    assert!(
        matches!(outcome, Err(crate::error::GatewayError::DimseStatus(STATUS_SOP_CLASS_NOT_SUPPORTED))),
        "{outcome:?}"
    );
    assert!(store_calls.lock().unwrap().is_empty());
}

/// Promiscuous acceptance lets a disabled service's context through; the
/// request itself is still refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_c_find_is_refused_even_when_negotiated() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let mut assoc = ClientAssociationOptions::new()
            .calling_ae_title("TEST-SCU")
            .called_ae_title("GATEWAY")
            .with_presentation_context(STUDY_ROOT_FIND, vec![IMPLICIT_VR_LE])
            .establish(format!("127.0.0.1:{port}"))
            .unwrap();
        let pc_id = pc_for(&assoc, STUDY_ROOT_FIND);
        let id = encode_identifier_dataset(&[(0x0008, 0x0052, encode_str("STUDY"))]);
        assoc.send(&Pdu::PData { data: vec![
            PDataValue {
                presentation_context_id: pc_id,
                value_type: PDataValueType::Command,
                is_last: true,
                data: command_set(C_FIND_RQ, STUDY_ROOT_FIND, 1, true),
            },
            PDataValue { presentation_context_id: pc_id, value_type: PDataValueType::Data, is_last: true, data: id },
        ]}).unwrap();
        let Ok(Pdu::PData { data }) = assoc.receive() else { panic!("expected a response") };
        let cmd_bytes = data.into_iter().find(|v| v.value_type == PDataValueType::Command).unwrap().data;
        let cmd = DimseCommand::parse(&cmd_bytes).unwrap();
        let _ = assoc.release();
        (cmd.command_field, cmd.status)
    });
    let (backend, _) = test_backend(true, vec![InMemDicomObject::new_empty()], false, vec![]);
    let mut cfg = config_disabling(&[crate::config::DimseService::CFind]);
    cfg.frontend.scp.accept_unknown_sop_classes = true;
    serve_one(listener, &cfg, &backend).await;
    assert_eq!(scu.join().unwrap(), (C_FIND_RSP, STATUS_SOP_CLASS_NOT_SUPPORTED));
}
