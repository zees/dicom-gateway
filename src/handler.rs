//! Per-connection DICOM association handler.
//!
//! [`handle_connection`] is an `async` function.  Blocking dicom-ul calls
//! (PDU receive/send, association negotiation) run inside
//! `tokio::task::block_in_place`; QIDO-RS queries are `.await`ed normally.
//! This requires the multi-threaded tokio runtime (the default).

use anyhow::{anyhow, Result};
use dicom_encoding::transfer_syntax::TransferSyntaxIndex; // needed for TransferSyntaxRegistry.get()
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
use dicom_ul::{
    association::{
        server::{ServerAssociation, ServerAssociationOptions},
        Association, // provides presentation_contexts(), peer_ae_title()
        SyncAssociation, // provides send(), receive()
    },
    pdu::{
        writer::write_pdu,
        AssociationRJ, AssociationRJResult, AssociationRJServiceProviderPresentationReason,
        AssociationRJSource, Pdu, PDataValue, PDataValueType,
    },
};
use std::net::TcpStream;
use tracing::{debug, error, info, warn};

use crate::{
    config::Config,
    dimse::{
        self, build_cfind_rsp_command, DimseCommand, EXPLICIT_VR_LE, IMPLICIT_VR_LE,
        PATIENT_ROOT_FIND, STATUS_FAILURE_CANNOT_UNDERSTAND, STATUS_PENDING, STATUS_SUCCESS,
        STUDY_ROOT_FIND,
    },
    mapping::{cfind_to_qido_params, qido_match_to_cfind_dataset, query_level},
    qido::QidoClient,
};

// ── Entry point ───────────────────────────────────────────────────────────────

/// Handle a single DICOM TCP connection.
///
/// Blocking dicom-ul operations run inside `block_in_place`; async QIDO-RS
/// queries are awaited.  Must be called from a task on the multi-thread runtime.
pub async fn handle_connection(
    socket: TcpStream,
    config: &Config,
    qido: &QidoClient,
) -> Result<()> {
    let peer = socket
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    info!(peer = %peer, "Accepted DICOM connection");

    let opts = ServerAssociationOptions::new()
        .ae_title(config.scp.ae_title.as_str())
        .with_abstract_syntax(STUDY_ROOT_FIND)
        .with_abstract_syntax(PATIENT_ROOT_FIND)
        .with_transfer_syntax(EXPLICIT_VR_LE)
        .with_transfer_syntax(IMPLICIT_VR_LE)
        .max_pdu_length(config.scp.max_pdu_length);

    let mut assoc = tokio::task::block_in_place(|| {
        opts.establish(socket)
            .map_err(|e| anyhow!("Association negotiation failed: {}", e))
    })?;

    info!(
        peer = %peer,
        peer_ae = assoc.peer_ae_title(),
        "Association established"
    );

    for pc in assoc.presentation_contexts() {
        debug!(
            ctx_id = pc.id,
            abstract_syntax = %pc.abstract_syntax,
            transfer_syntax = %pc.transfer_syntax,
            "Presentation context accepted"
        );
    }

    // ── Main receive loop ─────────────────────────────────────────────────────
    loop {
        let msg = tokio::task::block_in_place(|| receive_message(&mut assoc))?;

        match msg {
            AssocMessage::CFind {
                cmd,
                id_bytes,
                ctx_id,
                ts_uid,
            } => {
                debug!(
                    msg_id = cmd.message_id,
                    sop_class = %cmd.affected_sop_class,
                    ctx_id,
                    ts = %ts_uid,
                    has_dataset = cmd.has_dataset(),
                    "C-FIND-RQ received"
                );

                if let Err(e) =
                    handle_cfind(&mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, qido).await
                {
                    error!(error = %e, "C-FIND processing error; sending failure response");
                    let cmd_bytes = build_cfind_rsp_command(
                        &cmd.affected_sop_class,
                        cmd.message_id,
                        STATUS_FAILURE_CANNOT_UNDERSTAND,
                        false,
                    );
                    tokio::task::block_in_place(|| {
                        send_command(&mut assoc, ctx_id, cmd_bytes)
                    })
                    .ok();
                }
            }
            AssocMessage::Release => {
                info!(peer = %peer, "Association released");
                tokio::task::block_in_place(|| {
                    assoc
                        .release()
                        .map_err(|e| anyhow!("Release failed: {}", e))
                })?;
                break;
            }
            AssocMessage::Abort => {
                warn!(peer = %peer, "Association aborted by peer");
                break;
            }
            AssocMessage::Unknown(field) => {
                warn!(command_field = field, "Unsupported DIMSE command; ignoring");
            }
        }
    }

    Ok(())
}

// ── Message receiving ─────────────────────────────────────────────────────────

enum AssocMessage {
    CFind {
        cmd: DimseCommand,
        id_bytes: Vec<u8>,
        ctx_id: u8,
        ts_uid: String,
    },
    Release,
    Abort,
    Unknown(u16),
}

/// Accumulate P-DATA PDVs until we have a complete DIMSE message (command +
/// optional dataset), then dispatch on the command field.
/// Runs synchronously — call inside `block_in_place`.
fn receive_message(assoc: &mut ServerAssociation<TcpStream>) -> Result<AssocMessage> {
    let mut cmd_bytes: Vec<u8> = Vec::new();
    let mut data_bytes: Vec<u8> = Vec::new();
    let mut ctx_id: u8 = 0;
    let mut cmd_complete = false;
    let mut data_complete = false;

    loop {
        if cmd_complete {
            let cmd = DimseCommand::parse(&cmd_bytes)?;
            if !cmd.has_dataset() || data_complete {
                let ts_uid = resolve_ts(assoc, ctx_id);
                return Ok(dispatch(cmd, data_bytes, ctx_id, ts_uid));
            }
        }

        let pdu = SyncAssociation::<TcpStream>::receive(assoc)
            .map_err(|e| anyhow!("PDU receive error: {}", e))?;

        match pdu {
            Pdu::PData { data } => {
                for pdv in data {
                    log_pdv(&pdv);
                    match pdv.value_type {
                        PDataValueType::Command => {
                            ctx_id = pdv.presentation_context_id;
                            cmd_bytes.extend_from_slice(&pdv.data);
                            if pdv.is_last {
                                cmd_complete = true;
                            }
                        }
                        PDataValueType::Data => {
                            data_bytes.extend_from_slice(&pdv.data);
                            if pdv.is_last {
                                data_complete = true;
                            }
                        }
                    }
                }
            }
            Pdu::ReleaseRQ => return Ok(AssocMessage::Release),
            Pdu::AbortRQ { .. } => return Ok(AssocMessage::Abort),
            other => {
                debug!("Ignoring unexpected PDU type during message receive: {:?}", other);
            }
        }
    }
}

fn dispatch(cmd: DimseCommand, data_bytes: Vec<u8>, ctx_id: u8, ts_uid: String) -> AssocMessage {
    match cmd.command_field {
        dimse::C_FIND_RQ => AssocMessage::CFind {
            cmd,
            id_bytes: data_bytes,
            ctx_id,
            ts_uid,
        },
        other => AssocMessage::Unknown(other),
    }
}

fn resolve_ts(assoc: &ServerAssociation<TcpStream>, ctx_id: u8) -> String {
    assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.id == ctx_id)
        .map(|pc| pc.transfer_syntax.clone())
        .unwrap_or_else(|| EXPLICIT_VR_LE.to_string())
}

fn log_pdv(pdv: &PDataValue) {
    debug!(
        ctx_id = pdv.presentation_context_id,
        value_type = ?pdv.value_type,
        is_last = pdv.is_last,
        bytes = pdv.data.len(),
        "P-DATA PDV"
    );
}

// ── C-FIND handler ────────────────────────────────────────────────────────────

async fn handle_cfind(
    assoc: &mut ServerAssociation<TcpStream>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    qido: &QidoClient,
) -> Result<()> {
    // ── 1. Parse the identifier dataset ───────────────────────────────────────
    let identifier = tokio::task::block_in_place(|| decode_dataset(id_bytes, ts_uid))?;

    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    info!(msg_id = cmd.message_id, level = %level, "Processing C-FIND-RQ");

    for elem in identifier.iter() {
        let tag = elem.header().tag;
        if let Ok(val) = elem.value().to_str() {
            if !val.trim().is_empty() {
                debug!(tag = %tag, value = %val, "C-FIND identifier attribute (with value)");
            } else {
                debug!(tag = %tag, "C-FIND identifier attribute (empty – requested)");
            }
        }
    }

    // ── 2. Map to QIDO-RS filter parameters ───────────────────────────────────
    let filters = cfind_to_qido_params(&identifier);

    // ── 3. Execute QIDO-RS query (async) ──────────────────────────────────────
    let matches = match level.as_str() {
        "STUDY" | "PATIENT" => qido.query_studies(&filters).await?,
        "SERIES" => qido.query_series(&filters).await?,
        "IMAGE" => qido.query_instances(&filters).await?,
        other => {
            warn!(level = other, "Unknown QueryRetrieveLevel; defaulting to STUDY");
            qido.query_studies(&filters).await?
        }
    };

    let resp_level = match level.as_str() {
        "PATIENT" => "STUDY",
        "IMAGE" => "IMAGE",
        other => other,
    };

    // ── 4. Send C-FIND-RSP pending for each match ─────────────────────────────
    let total = matches.len();
    for (i, m) in matches.iter().enumerate() {
        let dataset = qido_match_to_cfind_dataset(m, resp_level)?;

        let (cmd_bytes, data_bytes) = tokio::task::block_in_place(|| {
            let data_bytes = encode_dataset(&dataset, ts_uid)?;
            let cmd_bytes = build_cfind_rsp_command(
                &cmd.affected_sop_class,
                cmd.message_id,
                STATUS_PENDING,
                true,
            );
            Ok::<_, anyhow::Error>((cmd_bytes, data_bytes))
        })?;

        debug!(
            msg_id = cmd.message_id,
            match_index = i,
            of_total = total,
            bytes = data_bytes.len(),
            "Sending C-FIND-RSP pending"
        );

        tokio::task::block_in_place(|| send_command(assoc, ctx_id, cmd_bytes))?;
        tokio::task::block_in_place(|| send_data(assoc, ctx_id, data_bytes))?;
    }

    // ── 5. Send C-FIND-RSP success (final) ────────────────────────────────────
    info!(msg_id = cmd.message_id, matches = total, "Sending C-FIND-RSP success (final)");

    let cmd_bytes = build_cfind_rsp_command(
        &cmd.affected_sop_class,
        cmd.message_id,
        STATUS_SUCCESS,
        false,
    );
    tokio::task::block_in_place(|| send_command(assoc, ctx_id, cmd_bytes))?;

    Ok(())
}

// ── PDU sending helpers ───────────────────────────────────────────────────────

fn send_command(assoc: &mut ServerAssociation<TcpStream>, ctx_id: u8, data: Vec<u8>) -> Result<()> {
    let bytes = data.len();
    SyncAssociation::<TcpStream>::send(
        assoc,
        &Pdu::PData {
            data: vec![PDataValue {
                presentation_context_id: ctx_id,
                value_type: PDataValueType::Command,
                is_last: true,
                data,
            }],
        },
    )
    .map_err(|e| anyhow!("Failed to send command PDV: {}", e))?;
    debug!(ctx_id, bytes, "Sent command PDV");
    Ok(())
}

fn send_data(assoc: &mut ServerAssociation<TcpStream>, ctx_id: u8, data: Vec<u8>) -> Result<()> {
    let bytes = data.len();
    SyncAssociation::<TcpStream>::send(
        assoc,
        &Pdu::PData {
            data: vec![PDataValue {
                presentation_context_id: ctx_id,
                value_type: PDataValueType::Data,
                is_last: true,
                data,
            }],
        },
    )
    .map_err(|e| anyhow!("Failed to send data PDV: {}", e))?;
    debug!(ctx_id, bytes, "Sent data PDV");
    Ok(())
}

// ── Association rejection ─────────────────────────────────────────────────────

/// Reject an incoming DICOM association with A-ASSOCIATE-RJ (local-limit-exceeded).
///
/// Reads the A-ASSOCIATE-RQ so the client sees a proper protocol exchange,
/// then sends back a rejection PDU before closing the socket.
pub fn reject_connection(mut socket: TcpStream) {
    let peer = socket
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    let rj = AssociationRJ {
        result: AssociationRJResult::Transient,
        source: AssociationRJSource::ServiceProviderPresentation(
            AssociationRJServiceProviderPresentationReason::LocalLimitExceeded,
        ),
    };

    if let Err(e) = write_pdu(&mut socket, &Pdu::AssociationRJ(rj)) {
        warn!(peer = %peer, error = %e, "Failed to send A-ASSOCIATE-RJ");
    } else {
        info!(peer = %peer, "Association rejected: local limit exceeded");
    }
}

// ── Transfer syntax helpers ───────────────────────────────────────────────────

fn decode_dataset(data: &[u8], ts_uid: &str) -> Result<InMemDicomObject> {
    let cursor = std::io::Cursor::new(data);
    match TransferSyntaxRegistry.get(ts_uid) {
        Some(ts) => InMemDicomObject::read_dataset_with_ts(cursor, ts)
            .map_err(|e| anyhow!("Failed to decode dataset (TS={}): {}", ts_uid, e)),
        None => {
            warn!(ts_uid, "Unknown transfer syntax; falling back to Explicit VR LE");
            let fallback = TransferSyntaxRegistry
                .get(EXPLICIT_VR_LE)
                .ok_or_else(|| anyhow!("Explicit VR LE TS not in registry"))?;
            InMemDicomObject::read_dataset_with_ts(cursor, fallback)
                .map_err(|e| anyhow!("Failed to decode dataset (fallback TS): {}", e))
        }
    }
}

fn encode_dataset(obj: &InMemDicomObject, ts_uid: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    match TransferSyntaxRegistry.get(ts_uid) {
        Some(ts) => obj
            .write_dataset_with_ts(&mut buf, ts)
            .map_err(|e| anyhow!("Failed to encode dataset (TS={}): {}", ts_uid, e))?,
        None => {
            warn!(ts_uid, "Unknown transfer syntax; encoding with Explicit VR LE");
            let fallback = TransferSyntaxRegistry
                .get(EXPLICIT_VR_LE)
                .ok_or_else(|| anyhow!("Explicit VR LE TS not in registry"))?;
            obj.write_dataset_with_ts(&mut buf, fallback)
                .map_err(|e| anyhow!("Failed to encode dataset (fallback TS): {}", e))?;
        }
    }
    Ok(buf)
}
