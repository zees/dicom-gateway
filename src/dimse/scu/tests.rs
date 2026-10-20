use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use dicom_ul::{
    association::server::ServerAssociationOptions,
    pdu::{
        writer::write_pdu, AssociationRJ, AssociationRJResult,
        AssociationRJServiceProviderPresentationReason, AssociationRJServiceUserReason,
        AssociationRJSource, PDataValue, PDataValueType, Pdu,
    },
};

use crate::config::{DimseClientConfig, RetrieveMethod};
use crate::dimse::{
    build_cecho_rsp_command, build_cfind_rsp_command, build_cget_rsp_command,
    build_cstore_rq_command, build_cstore_rsp_command, DimseCommand,
    STATUS_FAILURE_CANNOT_UNDERSTAND, STATUS_PENDING, STATUS_SUCCESS, VERIFICATION_SOP_CLASS,
};

use super::cfind::{execute_cfind, find_study_root_pc};
use super::cget::{execute_cget, find_study_root_get_pc};
use super::client::{
    establish_association, establish_association_cget, establish_association_cstore,
    establish_association_echo, EXPLICIT_VR_LE, IMPLICIT_VR_LE, STUDY_ROOT_FIND, STUDY_ROOT_GET,
};
use super::contexts::StorageContexts;
use super::cstore::{execute_cstore, find_pc_for_abstract_syntax};
use super::echo::execute_cecho;

const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";
const RT_DOSE_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.481.2";

fn mock_cfg(port: u16) -> DimseClientConfig {
    DimseClientConfig {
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
    }
}

fn cmd_pdu(pc_id: u8, data: Vec<u8>) -> Pdu {
    Pdu::PData {
        data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Command,
            is_last: true,
            data,
        }],
    }
}

/// Receive a request, asserting that its command and identifier came as two
/// PDVs of one P-DATA-TF. Returns the context and the command.
fn one_pdu_request(assoc: &mut dicom_ul::ServerAssociation<TcpStream>) -> (u8, DimseCommand) {
    let Pdu::PData { data } = assoc.receive().expect("request") else { panic!("expected PData") };
    let kinds: Vec<PDataValueType> = data.iter().map(|v| v.value_type.clone()).collect();
    assert_eq!(kinds, [PDataValueType::Command, PDataValueType::Data], "command and identifier in one PDU");
    (data[0].presentation_context_id, DimseCommand::parse(&data[0].data).unwrap())
}

fn data_pdu(pc_id: u8, data: Vec<u8>) -> Pdu {
    Pdu::PData {
        data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Data,
            is_last: true,
            data,
        }],
    }
}

// ── C-ECHO ───────────────────────────────────────────────────────────────────

#[test]
fn cecho_succeeds() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(VERIFICATION_SOP_CLASS)
            .establish(stream)
            .expect("SCP establish");

        let pdu = assoc.receive().expect("C-ECHO-RQ");
        let (pc_id, cmd_bytes) = if let Pdu::PData { data } = pdu {
            let v = data.into_iter().find(|v| v.value_type == PDataValueType::Command).unwrap();
            (v.presentation_context_id, v.data)
        } else {
            panic!("expected PData");
        };
        let cmd = DimseCommand::parse(&cmd_bytes).unwrap();
        let rsp = build_cecho_rsp_command(&cmd.affected_sop_class, cmd.message_id, STATUS_SUCCESS);
        assoc.send(&cmd_pdu(pc_id, rsp)).expect("C-ECHO-RSP");

        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let mut assoc = establish_association_echo(&mock_cfg(addr.port()), None).expect("SCU echo assoc");
    execute_cecho(&mut assoc, 1).expect("C-ECHO");
    assoc.release().expect("release");
    scp.join().expect("SCP panic");
}

// ── Association rejection ────────────────────────────────────────────────────

/// Answer a connection with A-ASSOCIATE-RJ, as an SCP at its limit does.
fn reject(mut stream: TcpStream, result: AssociationRJResult, source: AssociationRJSource) {
    let mut rq = [0u8; 16384];
    let _ = stream.read(&mut rq); // the A-ASSOCIATE-RQ
    write_pdu(&mut stream, &Pdu::AssociationRJ(AssociationRJ { result, source })).expect("A-ASSOCIATE-RJ");
}

fn limit_exceeded() -> AssociationRJSource {
    AssociationRJSource::ServiceProviderPresentation(
        AssociationRJServiceProviderPresentationReason::LocalLimitExceeded,
    )
}

#[test]
fn association_rejected_at_the_limit_is_retried_until_accepted() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            reject(stream, AssociationRJResult::Transient, limit_exceeded());
        }
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_FIND)
            .establish(stream)
            .expect("SCP establish");
        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let assoc = establish_association(&mock_cfg(addr.port()), None)
        .expect("accepted on the third attempt");
    let _ = assoc.release();
    scp.join().expect("SCP panic");
}

#[test]
fn a_peer_that_hangs_up_is_not_reported_as_a_tls_mismatch() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut rq = [0u8; 16384];
        let _ = stream.read(&mut rq); // the A-ASSOCIATE-RQ, then close without answering
    });

    let err = match establish_association(&mock_cfg(addr.port()), None) {
        Ok(_) => panic!("no association without an answer"),
        Err(e) => e,
    };
    scp.join().expect("SCP panic");
    assert!(!err.to_string().contains("TLS not enabled"), "{err}");
}

#[test]
fn permanent_rejection_is_not_retried() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        reject(
            stream,
            AssociationRJResult::Permanent,
            AssociationRJSource::ServiceUser(AssociationRJServiceUserReason::NoReasonGiven),
        );
        listener
    });

    assert!(establish_association(&mock_cfg(addr.port()), None).is_err());
    let listener = scp.join().expect("SCP panic");
    // A retry would already be knocking after the first 10 ms pause.
    std::thread::sleep(Duration::from_millis(100));
    listener.set_nonblocking(true).unwrap();
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "a permanent rejection must not be retried"
    );
}

// ── C-FIND ───────────────────────────────────────────────────────────────────

#[test]
fn cfind_returns_two_pending_datasets() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_FIND)
            .establish(stream)
            .expect("SCP establish");

        let (pc_id, _) = one_pdu_request(&mut assoc);

        // Two PENDING responses, command and data in separate PDUs (packed:
        // cfind_reads_packed_responses_on_an_explicit_context).
        for _ in 0..2 {
            let cmd = build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_PENDING, true);
            assoc.send(&cmd_pdu(pc_id, cmd)).expect("PENDING cmd");
            assoc.send(&data_pdu(pc_id, vec![])).expect("PENDING data");
        }

        let cmd = build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_SUCCESS, false);
        assoc.send(&cmd_pdu(pc_id, cmd)).expect("SUCCESS cmd");

        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let mut assoc = establish_association(&mock_cfg(addr.port()), None).expect("SCU cfind assoc");
    let pc_id = find_study_root_pc(&assoc).expect("C-FIND PC");
    let results = execute_cfind(&mut assoc, pc_id, 1, vec![]).expect("C-FIND");
    assert_eq!(results.len(), 2);
    assoc.release().expect("release");
    scp.join().expect("SCP panic");
}

#[test]
fn cfind_failure_propagated_as_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_FIND)
            .establish(stream)
            .expect("SCP establish");

        let (pc_id, _) = one_pdu_request(&mut assoc);

        let cmd = build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_FAILURE_CANNOT_UNDERSTAND, false);
        assoc.send(&cmd_pdu(pc_id, cmd)).expect("FAILURE cmd");

        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let mut assoc = establish_association(&mock_cfg(addr.port()), None).expect("SCU cfind assoc");
    let pc_id = find_study_root_pc(&assoc).expect("C-FIND PC");
    assert!(execute_cfind(&mut assoc, pc_id, 1, vec![]).is_err());
    let _ = assoc.release();
    scp.join().expect("SCP panic");
}

fn pdv(pc_id: u8, value_type: PDataValueType, data: Vec<u8>) -> PDataValue {
    PDataValue { presentation_context_id: pc_id, value_type, is_last: true, data }
}

/// An SCP that accepts Study Root FIND with Explicit VR LE only, as a PACS
/// preferring it does: reads the C-FIND-RQ and returns the identifier as the
/// SCP decodes it, plus the context to answer on.
fn accept_explicit_cfind(
    stream: TcpStream,
) -> (dicom_ul::ServerAssociation<TcpStream>, u8, dicom_object::InMemDicomObject) {
    let mut assoc = ServerAssociationOptions::new()
        .accept_called_ae_title()
        .ae_title("TEST-SCP")
        .with_abstract_syntax(STUDY_ROOT_FIND)
        .with_transfer_syntax(EXPLICIT_VR_LE)
        .establish(stream)
        .expect("SCP establish");
    let mut pc_id = 0;
    let mut identifier = Vec::new();
    while identifier.is_empty() {
        let Pdu::PData { data } = assoc.receive().expect("C-FIND-RQ") else { panic!("expected PData") };
        for item in data {
            pc_id = item.presentation_context_id;
            if item.value_type == PDataValueType::Data {
                identifier = item.data;
            }
        }
    }
    let decoded = crate::dimse::scp::pdu::decode_dataset(&identifier, EXPLICIT_VR_LE)
        .expect("identifier must be Explicit VR LE on an Explicit context");
    (assoc, pc_id, decoded)
}

fn query_level(obj: &dicom_object::InMemDicomObject) -> String {
    obj.element(dicom_core::Tag(0x0008, 0x0052)).unwrap().to_str().unwrap().trim().to_string()
}

#[test]
fn cfind_reads_packed_responses_on_an_explicit_context() {
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let (mut assoc, pc_id, query) = accept_explicit_cfind(stream);

        // Command and identifier in one P-DATA-TF, as dcm4che sends them.
        for name in ["DOE^JOHN", "ROE^JANE"] {
            let mut found = dicom_object::InMemDicomObject::new_empty();
            found.put(DataElement::new(Tag(0x0010, 0x0010), VR::PN, PrimitiveValue::from(name)));
            let id = crate::dimse::scp::pdu::encode_dataset(&found, EXPLICIT_VR_LE).unwrap();
            let cmd = build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_PENDING, true);
            assoc.send(&Pdu::PData { data: vec![
                pdv(pc_id, PDataValueType::Command, cmd),
                pdv(pc_id, PDataValueType::Data, id),
            ] }).expect("PENDING");
        }
        let cmd = build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_SUCCESS, false);
        assoc.send(&cmd_pdu(pc_id, cmd)).expect("SUCCESS cmd");

        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
        query
    });

    let mut assoc = establish_association(&mock_cfg(addr.port()), None).expect("SCU cfind assoc");
    let pc_id = find_study_root_pc(&assoc).expect("C-FIND PC");
    let identifier = super::encode::encode_identifier_dataset(&[
        (0x0008, 0x0052, super::encode::encode_str("STUDY")),
        (0x0010, 0x0010, super::encode::encode_empty()),
    ]);
    let results = execute_cfind(&mut assoc, pc_id, 1, identifier).expect("C-FIND");
    assoc.release().expect("release");
    let query = scp.join().expect("SCP panic");

    assert_eq!(query_level(&query), "STUDY");
    let names: Vec<String> = results
        .iter()
        .map(|r| r.element(Tag(0x0010, 0x0010)).unwrap().to_str().unwrap().trim().to_string())
        .collect();
    assert_eq!(names, ["DOE^JOHN", "ROE^JANE"]);
}

#[test]
fn a_refused_cfind_carries_the_error_comment_as_a_bad_query() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let (mut assoc, pc_id, _) = accept_explicit_cfind(stream);
        let cmd = crate::dimse::build_cfind_rsp_command_with_comment(
            STUDY_ROOT_FIND, 1, STATUS_FAILURE_CANNOT_UNDERSTAND, false,
            Some("(300C,0060) needs SeriesInstanceUID"),
        );
        assoc.send(&cmd_pdu(pc_id, cmd)).expect("FAILURE cmd");
        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let mut assoc = establish_association(&mock_cfg(addr.port()), None).expect("SCU cfind assoc");
    let pc_id = find_study_root_pc(&assoc).expect("C-FIND PC");
    let identifier = super::encode::encode_identifier_dataset(&[
        (0x0008, 0x0052, super::encode::encode_str("IMAGE")),
    ]);
    let err = execute_cfind(&mut assoc, pc_id, 1, identifier).expect_err("refused");
    let _ = assoc.release();
    scp.join().expect("SCP panic");
    assert!(
        matches!(&err, crate::error::GatewayError::BadQuery(m) if m == "(300C,0060) needs SeriesInstanceUID"),
        "{err:?}"
    );
}

// ── C-FIND cut at a page (C-CANCEL) ──────────────────────────────────────────

/// One pending C-FIND-RSP with a patient name, command and identifier packed.
fn send_match(assoc: &mut dicom_ul::ServerAssociation<TcpStream>, pc_id: u8, message_id: u16, name: &str) {
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    let mut found = dicom_object::InMemDicomObject::new_empty();
    found.put(DataElement::new(Tag(0x0010, 0x0010), VR::PN, PrimitiveValue::from(name)));
    let id = crate::dimse::scp::pdu::encode_dataset(&found, IMPLICIT_VR_LE).unwrap();
    let cmd = build_cfind_rsp_command(STUDY_ROOT_FIND, message_id, STATUS_PENDING, true);
    assoc.send(&Pdu::PData { data: vec![
        pdv(pc_id, PDataValueType::Command, cmd),
        pdv(pc_id, PDataValueType::Data, id),
    ] }).expect("PENDING");
}

/// Receive a C-CANCEL-RQ and return the Message ID it cancels.
fn cancel_request(assoc: &mut dicom_ul::ServerAssociation<TcpStream>) -> u16 {
    let Pdu::PData { data } = assoc.receive().expect("C-CANCEL-RQ") else { panic!("expected PData") };
    assert_eq!(data.len(), 1, "a C-CANCEL-RQ has no data set");
    let cmd = DimseCommand::parse(&data[0].data).unwrap();
    assert_eq!(cmd.command_field, crate::dimse::C_CANCEL_RQ);
    cmd.message_id_resp
}

fn study_query() -> super::encode::Identifier<'static> {
    super::encode::Identifier::Implicit(super::encode::encode_identifier_dataset(&[
        (0x0008, 0x0052, super::encode::encode_str("STUDY")),
        (0x0010, 0x0010, super::encode::encode_empty()),
    ]))
}

/// A PACS that honours C-CANCEL: the search stops at its page, and the
/// association is clean for the next one.
#[test]
fn a_cfind_is_cancelled_once_it_has_its_page() {
    use super::cfind::{execute_cfind_with, FindExchange};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_FIND)
            .establish(stream)
            .expect("SCP establish");
        let (pc_id, rq) = one_pdu_request(&mut assoc);
        send_match(&mut assoc, pc_id, rq.message_id, "A^ONE");
        send_match(&mut assoc, pc_id, rq.message_id, "B^TWO");
        assert_eq!(cancel_request(&mut assoc), rq.message_id, "the cancel names the search");
        let cmd = build_cfind_rsp_command(STUDY_ROOT_FIND, rq.message_id, 0xFE00, false);
        assoc.send(&cmd_pdu(pc_id, cmd)).expect("CANCEL");

        // The next search on the same association.
        let (pc_id, rq2) = one_pdu_request(&mut assoc);
        assert_eq!(rq2.message_id, rq.message_id + 1);
        send_match(&mut assoc, pc_id, rq2.message_id, "C^THREE");
        let cmd = build_cfind_rsp_command(STUDY_ROOT_FIND, rq2.message_id, STATUS_SUCCESS, false);
        assoc.send(&cmd_pdu(pc_id, cmd)).expect("SUCCESS");
        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let mut assoc = establish_association(&mock_cfg(addr.port()), None).expect("SCU cfind assoc");
    let pc_id = find_study_root_pc(&assoc).expect("C-FIND PC");
    let mut exchange = FindExchange::default();
    let page = execute_cfind_with(&mut assoc, pc_id, 1, study_query(), Some(2), &mut exchange).expect("C-FIND");
    assert_eq!(page.len(), 2);
    assert!(exchange.answered && !exchange.cancel_unconfirmed, "{exchange:?}");

    let mut exchange = FindExchange::default();
    let all = execute_cfind_with(&mut assoc, pc_id, 2, study_query(), None, &mut exchange).expect("second C-FIND");
    assert_eq!(all.len(), 1);
    assoc.release().expect("release");
    scp.join().expect("SCP panic");
}

/// A PACS that ignores C-CANCEL sends every match: the page is still the
/// first ones, the rest is read and dropped, and the association ends
/// cleanly.
#[test]
fn a_cfind_whose_cancel_is_ignored_still_returns_its_page() {
    use super::cfind::{execute_cfind_with, FindExchange};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_FIND)
            .establish(stream)
            .expect("SCP establish");
        let (pc_id, rq) = one_pdu_request(&mut assoc);
        for i in 0..5 {
            send_match(&mut assoc, pc_id, rq.message_id, &format!("P^{i}"));
        }
        let cmd = build_cfind_rsp_command(STUDY_ROOT_FIND, rq.message_id, STATUS_SUCCESS, false);
        assoc.send(&cmd_pdu(pc_id, cmd)).expect("SUCCESS");
        assert_eq!(cancel_request(&mut assoc), rq.message_id);
        match assoc.receive() {
            Ok(Pdu::ReleaseRQ) => { let _ = assoc.send(&Pdu::ReleaseRP); }
            other => panic!("expected A-RELEASE-RQ, got {other:?}"),
        }
    });

    let mut assoc = establish_association(&mock_cfg(addr.port()), None).expect("SCU cfind assoc");
    let pc_id = find_study_root_pc(&assoc).expect("C-FIND PC");
    let mut exchange = FindExchange::default();
    let page = execute_cfind_with(&mut assoc, pc_id, 1, study_query(), Some(2), &mut exchange).expect("C-FIND");
    let names: Vec<String> = page
        .iter()
        .map(|r| r.element(dicom_core::Tag(0x0010, 0x0010)).unwrap().to_str().unwrap().trim().to_string())
        .collect();
    assert_eq!(names, ["P^0", "P^1"]);
    assert!(exchange.cancel_unconfirmed, "an ignored cancel is not taken for a confirmed one");
    assoc.release().expect("release: nothing left unread");
    scp.join().expect("SCP panic");
}

/// A UID-list identifier too large for the acceptor's maximum PDU goes in a
/// PDU of its own instead of failing to encode.
#[test]
fn an_identifier_beyond_the_acceptor_pdu_limit_goes_in_a_second_pdu() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_FIND)
            .max_pdu_length(16_384)
            .establish(stream)
            .expect("SCP establish");
        let Pdu::PData { data } = assoc.receive().expect("command") else { panic!("expected PData") };
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].value_type, PDataValueType::Command);
        let pc_id = data[0].presentation_context_id;
        let mut identifier = Vec::new();
        loop {
            let Pdu::PData { data } = assoc.receive().expect("identifier") else { panic!("expected PData") };
            let last = data.iter().any(|v| v.is_last);
            identifier.extend(data.into_iter().flat_map(|v| v.data));
            if last {
                break;
            }
        }
        assert!(identifier.len() > 16_384);
        let cmd = build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_SUCCESS, false);
        assoc.send(&cmd_pdu(pc_id, cmd)).expect("SUCCESS");
        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let mut assoc = establish_association(&mock_cfg(addr.port()), None).expect("SCU cfind assoc");
    let pc_id = find_study_root_pc(&assoc).expect("C-FIND PC");
    let uids: Vec<String> = (0..2000).map(|i| format!("1.2.826.0.1.3680043.2.1234.{i}")).collect();
    let identifier = super::encode::encode_identifier_dataset(&[
        (0x0008, 0x0018, super::encode::encode_uid(&uids.join("\\"))),
        (0x0008, 0x0052, super::encode::encode_str("IMAGE")),
    ]);
    let results = execute_cfind(&mut assoc, pc_id, 1, identifier).expect("C-FIND");
    assert!(results.is_empty());
    assoc.release().expect("release");
    scp.join().expect("SCP panic");
}

// ── C-MOVE ───────────────────────────────────────────────────────────────────

#[test]
fn a_cmove_aborted_before_its_final_response_fails() {
    use super::client::{establish_association_cmove, STUDY_ROOT_MOVE};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_MOVE)
            .establish(stream)
            .expect("SCP establish");
        let Pdu::PData { data } = assoc.receive().expect("C-MOVE-RQ") else { panic!("expected PData") };
        let pc_id = data[0].presentation_context_id;
        let pending = crate::dimse::build_cmove_rsp_command(STUDY_ROOT_MOVE, 1, STATUS_PENDING, 1, 1, 0, 0);
        assoc.send(&cmd_pdu(pc_id, pending)).expect("PENDING");
        let _ = assoc.abort();
    });

    let mut assoc = establish_association_cmove(&mock_cfg(addr.port()), None).expect("SCU cmove assoc");
    let pc_id = super::cmove::find_study_root_move_pc(&assoc).expect("C-MOVE PC");
    let identifier = super::encode::encode_identifier_dataset(&[
        (0x0008, 0x0052, super::encode::encode_str("STUDY")),
        (0x0020, 0x000D, super::encode::encode_uid("1.2.3")),
    ]);
    let outcome = super::cmove::drive_cmove_rsp_loop(&mut assoc, pc_id, 1, identifier, "DEST");
    scp.join().expect("SCP panic");
    assert!(outcome.is_err(), "an aborted move must not pass for a complete one: {outcome:?}");
}

// ── C-GET ────────────────────────────────────────────────────────────────────

#[test]
fn cget_receives_cstore_sub_operations() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_GET)
            .with_abstract_syntax(CT_STORAGE)
            .establish(stream)
            .expect("SCP establish");

        let ctxs = assoc.presentation_contexts().to_vec();
        let get_pc_id = ctxs.iter()
            .find(|pc| pc.abstract_syntax == STUDY_ROOT_GET)
            .map(|pc| pc.id)
            .expect("C-GET PC");
        let ct_pc_id = ctxs.iter()
            .find(|pc| pc.abstract_syntax == CT_STORAGE)
            .map(|pc| pc.id)
            .expect("CT storage PC");

        let _ = one_pdu_request(&mut assoc);

        // Send 2 C-STORE-RQ sub-operations; command and data in separate PDUs
        // so that execute_cget's collect_pdata(Command) / collect_pdata(Data) each get their own PDU.
        for i in 0u16..2 {
            let sop_uid = format!("1.2.3.{}", i);
            let store_cmd = build_cstore_rq_command(CT_STORAGE, i + 10, &sop_uid);
            assoc.send(&cmd_pdu(ct_pc_id, store_cmd)).expect("C-STORE-RQ cmd");
            assoc.send(&data_pdu(ct_pc_id, vec![0u8; 4])).expect("C-STORE-RQ data");
            let _ = assoc.receive().expect("C-STORE-RSP");
        }

        // Final C-GET-RSP SUCCESS
        let get_rsp = build_cget_rsp_command(STUDY_ROOT_GET, 1, STATUS_SUCCESS, 0, 2, 0, 0);
        assoc.send(&cmd_pdu(get_pc_id, get_rsp)).expect("C-GET-RSP");

        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let mut assoc = establish_association_cget(&mock_cfg(addr.port()), &StorageContexts::built_in(), None).expect("SCU cget assoc");
    let pc_id = find_study_root_get_pc(&assoc).expect("C-GET PC");
    let results = execute_cget(&mut assoc, pc_id, 1, vec![]).expect("C-GET");
    assert_eq!(results.len(), 2);
    let _ = assoc.release(); // SCP may close first
    scp.join().expect("SCP panic");
}

/// Instances of classes beyond the common image types — key objects, raw
/// data, registrations — need a context too, or the PACS cannot send them.
#[test]
fn cget_association_offers_every_storage_class_the_gateway_accepts() {
    const KO: &str = "1.2.840.10008.5.1.4.1.1.88.59";
    const RAW: &str = "1.2.840.10008.5.1.4.1.1.66";
    const REG: &str = "1.2.840.10008.5.1.4.1.1.66.1";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_GET)
            .with_abstract_syntax(KO)
            .with_abstract_syntax(RAW)
            .with_abstract_syntax(REG)
            .establish(stream)
            .expect("SCP establish");
        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let assoc = establish_association_cget(&mock_cfg(addr.port()), &StorageContexts::built_in(), None).expect("SCU cget assoc");
    for class in [KO, RAW, REG] {
        assert!(
            assoc.presentation_contexts().iter().any(|pc| pc.abstract_syntax == class),
            "no context for {class}"
        );
    }
    let _ = assoc.release();
    scp.join().expect("SCP panic");
}

/// A PACS that finishes with a warning reports how many sub-operations it
/// failed; the C-GET hands that count back instead of swallowing it.
#[test]
fn cget_returns_the_sub_operations_the_pacs_failed() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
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
        let _ = one_pdu_request(&mut assoc);
        assoc.send(&cmd_pdu(ct_pc, build_cstore_rq_command(CT_STORAGE, 10, "1.2.3.0"))).unwrap();
        assoc.send(&data_pdu(ct_pc, vec![0u8; 4])).unwrap();
        let _ = assoc.receive().expect("C-STORE-RSP");
        // One sent, two failed at the PACS.
        let rsp = build_cget_rsp_command(STUDY_ROOT_GET, 1, 0xB000, 0, 1, 2, 0);
        assoc.send(&cmd_pdu(get_pc, rsp)).expect("C-GET-RSP");
        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let mut assoc = establish_association_cget(&mock_cfg(addr.port()), &StorageContexts::built_in(), None).expect("SCU cget assoc");
    let pc_id = find_study_root_get_pc(&assoc).expect("C-GET PC");
    let mut received = 0;
    let failed = super::cget::execute_cget_with(&mut assoc, pc_id, 1, vec![], &mut |_| {
        received += 1;
        true
    })
    .expect("C-GET")
    .failed;
    assert_eq!((received, failed), (1, 2));
    let _ = assoc.release();
    scp.join().expect("SCP panic");
}

/// An SCP that supports both syntaxes takes the first one offered, so the
/// offer decides what arrives: RT objects Implicit VR LE (nothing to
/// transcode, and no Explicit VR length limit to trip over), images Explicit.
#[test]
fn cget_association_negotiates_rt_implicit_and_images_explicit() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_GET)
            .with_abstract_syntax(CT_STORAGE)
            .with_abstract_syntax(RT_DOSE_STORAGE)
            .with_transfer_syntax(EXPLICIT_VR_LE)
            .with_transfer_syntax(IMPLICIT_VR_LE)
            .establish(stream)
            .expect("SCP establish");
        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let assoc = establish_association_cget(&mock_cfg(addr.port()), &StorageContexts::built_in(), None).expect("SCU cget assoc");
    let negotiated = |sop_class: &str| {
        assoc.presentation_contexts()
            .iter()
            .find(|pc| pc.abstract_syntax == sop_class)
            .map(|pc| pc.transfer_syntax.clone())
    };
    assert_eq!(negotiated(RT_DOSE_STORAGE).as_deref(), Some(IMPLICIT_VR_LE));
    assert_eq!(negotiated(CT_STORAGE).as_deref(), Some(EXPLICIT_VR_LE));
    let _ = assoc.release();
    scp.join().expect("SCP panic");
}

/// Reproducer: PACS packs Command + Data PDVs in a single P-DATA-TF.
/// This is valid per DICOM PS3.8 but the old collect_pdata silently dropped
/// the non-matching PDV, causing the next read to return wrong data.
#[test]
fn cget_mixed_pdv_pdata_produces_correct_data() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let test_data: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE];
    let expected_data = test_data.clone();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_GET)
            .with_abstract_syntax(CT_STORAGE)
            .establish(stream)
            .expect("SCP establish");

        let ctxs = assoc.presentation_contexts().to_vec();
        let get_pc_id = ctxs.iter()
            .find(|pc| pc.abstract_syntax == STUDY_ROOT_GET)
            .map(|pc| pc.id)
            .expect("C-GET PC");
        let ct_pc_id = ctxs.iter()
            .find(|pc| pc.abstract_syntax == CT_STORAGE)
            .map(|pc| pc.id)
            .expect("CT storage PC");

        let _ = one_pdu_request(&mut assoc);

        // Send C-STORE-RQ with Command AND Data in a SINGLE P-DATA-TF — valid per DICOM PS3.8.
        let sop_uid = "1.2.3.999";
        let store_cmd = build_cstore_rq_command(CT_STORAGE, 10, sop_uid);
        assoc.send(&Pdu::PData {
            data: vec![
                PDataValue {
                    presentation_context_id: ct_pc_id,
                    value_type: PDataValueType::Command,
                    is_last: true,
                    data: store_cmd,
                },
                PDataValue {
                    presentation_context_id: ct_pc_id,
                    value_type: PDataValueType::Data,
                    is_last: true,
                    data: test_data,
                },
            ],
        }).expect("combined C-STORE-RQ");

        let _ = assoc.receive().expect("C-STORE-RSP");

        let get_rsp = build_cget_rsp_command(STUDY_ROOT_GET, 1, STATUS_SUCCESS, 0, 1, 0, 0);
        assoc.send(&Pdu::PData {
            data: vec![PDataValue {
                presentation_context_id: get_pc_id,
                value_type: PDataValueType::Command,
                is_last: true,
                data: get_rsp,
            }],
        }).expect("C-GET-RSP");

        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let mut assoc = establish_association_cget(&mock_cfg(addr.port()), &StorageContexts::built_in(), None).expect("SCU cget assoc");
    let pc_id = find_study_root_get_pc(&assoc).expect("C-GET PC");
    let results = execute_cget(&mut assoc, pc_id, 1, vec![]).expect("C-GET");
    assert_eq!(results.len(), 1, "Expected 1 instance");
    assert_eq!(
        results[0].dataset_bytes, expected_data,
        "Dataset mismatch — collect_pdata likely dropped the Data PDV from the combined P-DATA-TF"
    );
    let _ = assoc.release();
    scp.join().expect("SCP panic");
}

// ── C-STORE ──────────────────────────────────────────────────────────────────

#[test]
fn cstore_succeeds() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(CT_STORAGE)
            .establish(stream)
            .expect("SCP establish");

        // execute_cstore combines command + data in one PDU for small payloads
        let pdu = assoc.receive().expect("C-STORE-RQ");
        let (pc_id, cmd_bytes) = if let Pdu::PData { ref data } = pdu {
            let v = data.iter().find(|v| v.value_type == PDataValueType::Command).unwrap();
            (v.presentation_context_id, v.data.clone())
        } else {
            panic!("expected PData for C-STORE-RQ");
        };
        let cmd = DimseCommand::parse(&cmd_bytes).unwrap();
        let rsp = build_cstore_rsp_command(
            &cmd.affected_sop_class,
            cmd.message_id,
            STATUS_SUCCESS,
            &cmd.affected_sop_instance,
        );
        assoc.send(&cmd_pdu(pc_id, rsp)).expect("C-STORE-RSP");

        let _ = assoc.receive(); // ReleaseRQ
        let _ = assoc.send(&Pdu::ReleaseRP);
    });

    let sop_class = CT_STORAGE.to_string();
    let ts = "1.2.840.10008.1.2".to_string();
    let sop_classes = vec![(sop_class.clone(), ts)];
    let mut assoc = establish_association_cstore(&mock_cfg(addr.port()), &sop_classes, None)
        .expect("SCU cstore assoc");
    let pc_id = find_pc_for_abstract_syntax(&assoc, &sop_class).expect("CT storage PC");
    execute_cstore(&mut assoc, pc_id, &sop_class, "1.2.3.4.5", vec![0u8; 4].into(), 1, None)
        .expect("C-STORE");
    assoc.release().expect("release");
    scp.join().expect("SCP panic");
}

// ── C-GET final status ───────────────────────────────────────────────────────

/// Serve one C-GET that ends with `status` and `failed`, optionally followed
/// by an identifier naming the failed instance; returns the SCU's outcome.
/// The release afterwards only succeeds if the identifier was read.
fn cget_final_status(status: u16, failed: u16, with_identifier: bool) -> super::cget::CGetOutcome {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scp = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .accept_called_ae_title()
            .ae_title("TEST-SCP")
            .with_abstract_syntax(STUDY_ROOT_GET)
            .with_abstract_syntax(CT_STORAGE)
            .establish(stream)
            .expect("SCP establish");
        let get_pc = assoc.presentation_contexts().iter()
            .find(|pc| pc.abstract_syntax == STUDY_ROOT_GET).unwrap().id;
        let _ = one_pdu_request(&mut assoc);
        let mut rsp = build_cget_rsp_command(STUDY_ROOT_GET, 1, status, 0, 0, failed, 0);
        if with_identifier {
            // CommandDataSetType (0000,0800): 0101H → 0000H, a dataset follows.
            let marker = [0x00, 0x00, 0x00, 0x08, 0x02, 0x00, 0x00, 0x00, 0x01, 0x01];
            let at = rsp.windows(marker.len()).position(|w| w == marker).expect("CommandDataSetType");
            rsp[at + 8] = 0x00;
            rsp[at + 9] = 0x00;
        }
        assoc.send(&cmd_pdu(get_pc, rsp)).expect("C-GET-RSP");
        if with_identifier {
            let identifier = super::encode::encode_identifier_dataset(&[
                (0x0008, 0x0058, super::encode::encode_uid("1.2.3.4.5")),
            ]);
            assoc.send(&data_pdu(get_pc, identifier)).expect("identifier");
        }
        match assoc.receive() {
            Ok(Pdu::ReleaseRQ) => { let _ = assoc.send(&Pdu::ReleaseRP); }
            other => panic!("expected A-RELEASE-RQ, got {other:?}"),
        }
    });

    let mut assoc = establish_association_cget(&mock_cfg(addr.port()), &StorageContexts::built_in(), None)
        .expect("SCU cget assoc");
    let pc_id = find_study_root_get_pc(&assoc).expect("C-GET PC");
    let outcome = super::cget::execute_cget_with(&mut assoc, pc_id, 1, vec![], &mut |_| true)
        .expect("a failure status is an outcome, not an error");
    assoc.release().expect("release: nothing left unread");
    scp.join().expect("SCP panic");
    outcome
}

#[test]
fn the_failed_count_is_read_from_every_final_status() {
    for status in [0xB000, 0xA702, 0xC000] {
        for with_identifier in [false, true] {
            let outcome = cget_final_status(status, 3, with_identifier);
            assert_eq!((outcome.status, outcome.failed, outcome.received), (status, 3, 0),
                       "status {status:04X}, identifier {with_identifier}");
            assert_eq!(outcome.completed(), status == 0xB000);
        }
    }
}

#[test]
fn cget_contexts_never_exceed_the_association_limit() {
    let mut contexts = StorageContexts::built_in();
    for i in 0..100 {
        contexts.add_class(&format!("1.2.826.0.1.3680043.2.1234.9.{i}"));
    }
    assert_eq!(contexts.total(), super::contexts::MAX_PRESENTATION_CONTEXTS);
    assert!(!contexts.left_out().is_empty());
}

// ── Maximum PDU length ───────────────────────────────────────────────────────

/// Accept one association as a promiscuous SCP and report the maximum PDU
/// length the requestor asked to receive.
fn accepted_max_pdu(listener: TcpListener) -> u32 {
    let (stream, _) = listener.accept().expect("accept");
    let mut opts = ServerAssociationOptions::new()
        .ae_title("TEST-SCP")
        .accept_any()
        .promiscuous(true);
    for syntax in [
        VERIFICATION_SOP_CLASS,
        STUDY_ROOT_FIND,
        STUDY_ROOT_GET,
        super::client::STUDY_ROOT_MOVE,
        CT_STORAGE,
    ] {
        opts = opts.with_abstract_syntax(syntax);
    }
    let assoc = opts.establish(stream).expect("SCP establish");
    let max_pdu = assoc.requestor_max_pdu_length();
    drop(assoc);
    max_pdu
}

/// Every association the backend opens asks for `dimse_client.max_pdu_length`.
///
/// On a C-GET the *requestor's* maximum is what bounds the C-STORE PDUs the
/// PACS sends back, so leaving it at dicom-ul's 32762 cost a round trip per
/// fragment of every instance — eight times what the gateway's own SCP accepts.
#[test]
fn every_outbound_association_asks_for_the_configured_max_pdu() {
    type Open = Box<dyn Fn(&DimseClientConfig) -> Result<dicom_ul::ClientAssociation<TcpStream>, crate::error::GatewayError>>;
    let pairs = vec![(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())];
    let openers: Vec<(&str, Open)> = vec![
        ("C-ECHO", Box::new(|cfg| establish_association_echo(cfg, None))),
        ("C-FIND", Box::new(|cfg| establish_association(cfg, None))),
        ("C-GET", Box::new(|cfg| {
            let mut storage = StorageContexts::new(1);
            storage.add_class(CT_STORAGE);
            establish_association_cget(cfg, &storage, None)
        })),
        ("C-MOVE", Box::new(|cfg| super::client::establish_association_cmove(cfg, None))),
        ("C-STORE", Box::new(move |cfg| establish_association_cstore(cfg, &pairs, None))),
    ];

    for (name, open) in openers {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let scp = std::thread::spawn(move || accepted_max_pdu(listener));

        let mut cfg = mock_cfg(port);
        cfg.max_pdu_length = 131_072;
        let assoc = open(&cfg).unwrap_or_else(|e| panic!("{name} association: {e}"));
        assert_eq!(assoc.requestor_max_pdu_length(), 131_072, "{name}: what the SCU asked for");
        let _ = assoc.abort();
        assert_eq!(scp.join().expect("SCP panic"), 131_072, "{name}: what the PACS was told");
    }
}
