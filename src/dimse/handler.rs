//! Per-connection DICOM association handler.
//!
//! [`handle_connection`] is an `async` function.  Blocking dicom-ul calls
//! (PDU receive/send, association negotiation) run inside
//! `tokio::task::block_in_place`; QIDO-RS/WADO-RS queries are `.await`ed normally.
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
    dicomweb::{qido::QidoClient, wado::{WadoClient, WadoInstance}, stow::StowClient},
};
use super::{
    build_cfind_rsp_command, build_cget_rsp_command, build_cstore_rq_command, build_cecho_rsp_command,
    C_FIND_RQ, C_GET_RQ, C_STORE_RQ, C_ECHO_RQ,
    DimseCommand, EXPLICIT_VR_LE, IMPLICIT_VR_LE, PATIENT_ROOT_FIND, PATIENT_ROOT_GET,
    STATUS_FAILURE_CANNOT_UNDERSTAND, STATUS_PENDING, STATUS_SUCCESS,
    STATUS_WARNING_SUBOP_INCOMPLETE, STORAGE_SOP_CLASSES, STUDY_ROOT_FIND, STUDY_ROOT_GET,
    VERIFICATION_SOP_CLASS,
};
use super::mapping::{cget_uids, cfind_to_qido_params, qido_match_to_cfind_dataset, query_level};

// ── Entry point ───────────────────────────────────────────────────────────────

/// Handle a single DICOM TCP connection.
///
/// Blocking dicom-ul operations run inside `block_in_place`; async QIDO-RS /
/// WADO-RS calls are awaited.  Must be called from a task on the multi-thread runtime.
pub async fn handle_connection(
    socket: TcpStream,
    config: &Config,
    qido: &QidoClient,
    wado: &WadoClient,
    stow: &StowClient,
) -> Result<()> {
    let peer = socket
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    info!(peer = %peer, "Accepted DICOM connection");

    let mut opts = ServerAssociationOptions::new()
        .ae_title(config.scp.ae_title.as_str())
        .with_abstract_syntax(STUDY_ROOT_FIND)
        .with_abstract_syntax(PATIENT_ROOT_FIND)
        .with_abstract_syntax(STUDY_ROOT_GET)
        .with_abstract_syntax(PATIENT_ROOT_GET)
        .with_abstract_syntax(VERIFICATION_SOP_CLASS) // Accept Verification SOP Class for C-ECHO
        .with_transfer_syntax(EXPLICIT_VR_LE)
        .with_transfer_syntax(IMPLICIT_VR_LE)
        .max_pdu_length(config.scp.max_pdu_length);

    // Accept storage SOP classes so the SCU can propose them for C-STORE sub-ops
    for sop in STORAGE_SOP_CLASSES {
        opts = opts.with_abstract_syntax(*sop);
    }

    let mut assoc = tokio::task::block_in_place(|| {
        opts.establish(socket)
            .map_err(|e| anyhow!("Association negotiation failed: {}", e))
    })?;

    info!(
        peer = %peer,
        peer_ae = assoc.peer_ae_title(),
        "Association established"
    );

    debug!(
        acceptor_max_pdu = assoc.acceptor_max_pdu_length(),
        requestor_max_pdu = assoc.requestor_max_pdu_length(),
        "PDU length negotiation"
    );

    for pc in assoc.presentation_contexts() {
        use dicom_ul::pdu::PresentationContextResultReason;
        if pc.reason == PresentationContextResultReason::Acceptance {
            debug!(
                ctx_id = pc.id,
                abstract_syntax = %pc.abstract_syntax,
                transfer_syntax = %pc.transfer_syntax,
                "Presentation context accepted"
            );
        } else {
            debug!(
                ctx_id = pc.id,
                abstract_syntax = %pc.abstract_syntax,
                reason = ?pc.reason,
                "Presentation context rejected"
            );
        }
    }

    // ── Main receive loop ─────────────────────────────────────────────────────
    loop {
        let msg = match tokio::task::block_in_place(|| receive_message(&mut assoc)) {
            Ok(m) => m,
            Err(e) => {
                error!(error = %e, "Error receiving DIMSE message; aborting association");
                // Try to abort association gracefully
                let _ = tokio::task::block_in_place(|| assoc.abort());
                break;
            }
        };

        match msg {
            AssocMessage::CFind { cmd, id_bytes, ctx_id, ts_uid } => {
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
                    if let Err(e2) = tokio::task::block_in_place(|| {
                        send_command(&mut assoc, ctx_id, cmd_bytes)
                    }) {
                        error!(error = %e2, "Failed to send C-FIND failure response");
                    }
                }
            }
            AssocMessage::CGet { cmd, id_bytes, ctx_id, ts_uid } => {
                debug!(
                    msg_id = cmd.message_id,
                    sop_class = %cmd.affected_sop_class,
                    ctx_id,
                    ts = %ts_uid,
                    "C-GET-RQ received"
                );
                if let Err(e) =
                    handle_cget(&mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, wado).await
                {
                    error!(error = %e, "C-GET processing error; sending failure response");
                    let cmd_bytes = build_cget_rsp_command(
                        &cmd.affected_sop_class,
                        cmd.message_id,
                        STATUS_FAILURE_CANNOT_UNDERSTAND,
                        0, 0, 0, 0,
                    );
                    if let Err(e2) = tokio::task::block_in_place(|| {
                        send_command(&mut assoc, ctx_id, cmd_bytes)
                    }) {
                        error!(error = %e2, "Failed to send C-GET failure response");
                    }
                }
            }
            AssocMessage::CEcho { cmd, ctx_id } => {
                debug!(msg_id = cmd.message_id, "C-ECHO-RQ received");
                if let Err(e) = handle_cecho(&mut assoc, &cmd, ctx_id).await {
                    error!(error = %e, "C-ECHO processing error; sending failure response");
                }
            }
            AssocMessage::Release => {
                info!(peer = %peer, "Association released");
                if let Err(e) = tokio::task::block_in_place(|| {
                    assoc
                        .send(&Pdu::ReleaseRP)
                        .map_err(|e| anyhow!("Release response failed: {}", e))
                }) {
                    error!(error = %e, "Error sending association release response");
                }
                break;
            }
            AssocMessage::Abort => {
                warn!(peer = %peer, "Association aborted by peer");
                break;
            }
            AssocMessage::CStore { cmd, data_bytes, ctx_id, ts_uid } => {
                debug!(
                    msg_id = cmd.message_id,
                    sop_class = %cmd.affected_sop_class,
                    ctx_id,
                    ts = %ts_uid,
                    has_dataset = cmd.has_dataset(),
                    "C-STORE-RQ received"
                );
                if let Err(e) = handle_cstore(&cmd, &data_bytes, &ts_uid, stow).await {
                    error!(error = %e, "C-STORE processing error");
                }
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
    CFind { cmd: DimseCommand, id_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CGet  { cmd: DimseCommand, id_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CStore { cmd: DimseCommand, data_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CEcho { cmd: DimseCommand, ctx_id: u8 },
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
                // Special handling for C-ECHO (Verification SOP Class)
                if cmd.command_field == C_ECHO_RQ {
                    return Ok(AssocMessage::CEcho { cmd, ctx_id });
                }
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
        C_FIND_RQ => AssocMessage::CFind { cmd, id_bytes: data_bytes, ctx_id, ts_uid },
        C_GET_RQ  => AssocMessage::CGet  { cmd, id_bytes: data_bytes, ctx_id, ts_uid },
        C_STORE_RQ => AssocMessage::CStore { cmd, data_bytes, ctx_id, ts_uid },
        // C-ECHO is handled in receive_message for proper context
        other     => AssocMessage::Unknown(other),
    }
}

// ── C-ECHO handler ──────────────────────────────────────────────────────────

async fn handle_cecho(
    assoc: &mut ServerAssociation<TcpStream>,
    cmd: &DimseCommand,
    ctx_id: u8,
) -> Result<()> {
    let rsp = build_cecho_rsp_command(&cmd.affected_sop_class, cmd.message_id);
    send_command(assoc, ctx_id, rsp)?;
    info!(msg_id = cmd.message_id, "C-ECHO-RSP sent (Verification Success)");
    Ok(())
}

// ── C-STORE handler ─────────────────────────────────────────────────────────

async fn handle_cstore(
    cmd: &DimseCommand,
    data_bytes: &[u8],
    _ts_uid: &str,
    stow: &StowClient,
) -> Result<()> {
    // Forward the dataset to STOW-RS
    stow.store_instance(data_bytes).await?;
    info!(msg_id = cmd.message_id, "C-STORE dataset forwarded to STOW-RS");
    Ok(())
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

// ── C-GET handler ─────────────────────────────────────────────────────────────

async fn handle_cget(
    assoc: &mut ServerAssociation<TcpStream>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    wado: &WadoClient,
) -> Result<()> {
    // ── 1. Parse the identifier dataset ───────────────────────────────────────
    let identifier = tokio::task::block_in_place(|| decode_dataset(id_bytes, ts_uid))?;
    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    info!(msg_id = cmd.message_id, level = %level, "Processing C-GET-RQ");

    // ── 2. Extract UIDs ────────────────────────────────────────────────────────
    let (study_uid, series_uid, sop_uid) = cget_uids(&identifier);
    let study_uid =
        study_uid.ok_or_else(|| anyhow!("C-GET-RQ missing StudyInstanceUID"))?;

    // ── 3. Start streaming instances from WADO-RS (async) ─────────────────────
    // The WADO-RS response is parsed incrementally: each instance is sent over
    // the channel as soon as its multipart boundary arrives, so C-STORE sub-ops
    // can begin before the full response has been downloaded.
    let mut rx = match level.as_str() {
        "STUDY" | "PATIENT" => wado.retrieve_study(&study_uid).await?,
        "SERIES" => {
            let series = series_uid
                .ok_or_else(|| anyhow!("C-GET-RQ SERIES level missing SeriesInstanceUID"))?;
            wado.retrieve_series(&study_uid, &series).await?
        }
        "IMAGE" => {
            let series = series_uid
                .ok_or_else(|| anyhow!("C-GET-RQ IMAGE level missing SeriesInstanceUID"))?;
            let sop = sop_uid
                .ok_or_else(|| anyhow!("C-GET-RQ IMAGE level missing SOPInstanceUID"))?;
            wado.retrieve_instance(&study_uid, &series, &sop).await?
        }
        other => {
            warn!(level = other, "Unknown QueryRetrieveLevel for C-GET; defaulting to STUDY");
            wado.retrieve_study(&study_uid).await?
        }
    };

    let mut completed: u16 = 0;
    let mut failed: u16 = 0;
    let mut warnings: u16 = 0;
    let mut next_msg_id: u16 = cmd.message_id.wrapping_add(1);

    // ── 4. For each instance: C-STORE sub-op + C-GET-RSP pending ──────────────
    while let Some(instance_result) = rx.recv().await {
        let instance = match instance_result {
            Ok(i) => i,
            Err(e) => {
                error!(error = %e, "WADO-RS instance error; failing sub-op");
                failed += 1;
                let rsp = build_cget_rsp_command(
                    &cmd.affected_sop_class,
                    cmd.message_id,
                    STATUS_PENDING,
                    0,
                    completed,
                    failed,
                    warnings,
                );
                tokio::task::block_in_place(|| send_command(assoc, ctx_id, rsp))?;
                continue;
            }
        };

        // 4a. Find a presentation context accepted for this SOP class
        let pc_opt = tokio::task::block_in_place(|| {
            find_presentation_context(assoc, &instance.sop_class_uid)
        });

        let (store_ctx_id, store_ts) = match pc_opt {
            Some(pair) => pair,
            None => {
                warn!(
                    sop_class = %instance.sop_class_uid,
                    "No presentation context for SOP class; failing sub-op"
                );
                failed += 1;
                let rsp = build_cget_rsp_command(
                    &cmd.affected_sop_class,
                    cmd.message_id,
                    STATUS_PENDING,
                    0,
                    completed,
                    failed,
                    warnings,
                );
                tokio::task::block_in_place(|| send_command(assoc, ctx_id, rsp))?;
                continue;
            }
        };

        // 4b. Encode dataset in the negotiated transfer syntax
        let dataset_bytes =
            tokio::task::block_in_place(|| encode_dataset(&instance.object, &store_ts))?;

        // 4c. Send C-STORE-RQ command + dataset (fragmented to respect max PDU size)
        let store_cmd = build_cstore_rq_command(
            &instance.sop_class_uid,
            next_msg_id,
            &instance.sop_instance_uid,
        );
        next_msg_id = next_msg_id.wrapping_add(1);

        // Respect the SCU's advertised receive limit, not our own.
        let send_max_pdu = assoc.requestor_max_pdu_length();

        debug!(
            sop_instance = %instance.sop_instance_uid,
            ctx_id = store_ctx_id,
            ts = %store_ts,
            bytes = dataset_bytes.len(),
            send_max_pdu,
            "Sending C-STORE-RQ"
        );
        tokio::task::block_in_place(|| send_command(assoc, store_ctx_id, store_cmd))?;
        tokio::task::block_in_place(|| {
            send_data_chunked(assoc, store_ctx_id, dataset_bytes, send_max_pdu as usize)
        })?;

        // 4d. Receive C-STORE-RSP and update counters
        let store_status = tokio::task::block_in_place(|| receive_cstore_rsp(assoc))?;
        debug!(store_status, "C-STORE-RSP received");

        if store_status == 0x0000 {
            completed += 1;
        } else if store_status & 0xF000 == 0xB000 {
            // Warning range 0xB000–0xBFFF: counts as completed with a warning
            completed += 1;
            warnings += 1;
        } else {
            failed += 1;
        }

        // 4e. Send C-GET-RSP pending with updated counts.
        // The remaining count is 0 because total is not known upfront when streaming.
        let rsp = build_cget_rsp_command(
            &cmd.affected_sop_class,
            cmd.message_id,
            STATUS_PENDING,
            0,
            completed,
            failed,
            warnings,
        );
        tokio::task::block_in_place(|| send_command(assoc, ctx_id, rsp))?;
    }

    // ── 5. Send final C-GET-RSP ────────────────────────────────────────────────
    let final_status = if failed == 0 && warnings == 0 {
        STATUS_SUCCESS
    } else if completed == 0 {
        STATUS_FAILURE_CANNOT_UNDERSTAND
    } else {
        STATUS_WARNING_SUBOP_INCOMPLETE
    };

    info!(
        msg_id = cmd.message_id,
        completed,
        failed,
        warnings,
        total = completed + failed + warnings,
        "Sending C-GET-RSP final"
    );
    let rsp = build_cget_rsp_command(
        &cmd.affected_sop_class,
        cmd.message_id,
        final_status,
        0,
        completed,
        failed,
        warnings,
    );
    tokio::task::block_in_place(|| send_command(assoc, ctx_id, rsp))?;

    Ok(())
}

/// Find the first **accepted** presentation context for `sop_class_uid`.
/// Returns `(ctx_id, transfer_syntax)` or `None`.
fn find_presentation_context(
    assoc: &ServerAssociation<TcpStream>,
    sop_class_uid: &str,
) -> Option<(u8, String)> {
    use dicom_ul::pdu::PresentationContextResultReason;
    assoc
        .presentation_contexts()
        .iter()
        .find(|pc| {
            pc.abstract_syntax == sop_class_uid
                && pc.reason == PresentationContextResultReason::Acceptance
        })
        .map(|pc| (pc.id, pc.transfer_syntax.clone()))
}

/// Receive a C-STORE-RSP and return its status code.
/// Runs synchronously — call inside `block_in_place`.
fn receive_cstore_rsp(assoc: &mut ServerAssociation<TcpStream>) -> Result<u16> {
    let mut cmd_bytes: Vec<u8> = Vec::new();
    let mut cmd_complete = false;

    loop {
        if cmd_complete {
            let cmd = DimseCommand::parse(&cmd_bytes)?;
            return Ok(cmd.status);
        }

        let pdu = SyncAssociation::<TcpStream>::receive(assoc)
            .map_err(|e| anyhow!("PDU receive error waiting for C-STORE-RSP: {}", e))?;

        match pdu {
            Pdu::PData { data } => {
                for pdv in data {
                    if pdv.value_type == PDataValueType::Command {
                        cmd_bytes.extend_from_slice(&pdv.data);
                        if pdv.is_last {
                            cmd_complete = true;
                        }
                    }
                    // C-STORE-RSP carries no dataset; ignore any stray data PDVs
                }
            }
            other => {
                return Err(anyhow!(
                    "Unexpected PDU while waiting for C-STORE-RSP: {:?}",
                    other
                ));
            }
        }
    }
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

/// Send a dataset as multiple P-DATA PDUs, each within `max_pdu_length` bytes.
///
/// A P-DATA-TF PDU has a 6-byte header and each PDV item a 6-byte header,
/// so the usable payload per PDU is `max_pdu_length − 12`.
fn send_data_chunked(
    assoc: &mut ServerAssociation<TcpStream>,
    ctx_id: u8,
    data: Vec<u8>,
    max_pdu_length: usize,
) -> Result<()> {
    let chunk_size = max_pdu_length.saturating_sub(12).max(512);
    let total = data.len();

    if total == 0 {
        return send_data(assoc, ctx_id, vec![]);
    }

    let mut offset = 0usize;
    while offset < total {
        let end = (offset + chunk_size).min(total);
        let is_last = end == total;
        let chunk = data[offset..end].to_vec();
        offset = end;

        SyncAssociation::<TcpStream>::send(
            assoc,
            &Pdu::PData {
                data: vec![PDataValue {
                    presentation_context_id: ctx_id,
                    value_type: PDataValueType::Data,
                    is_last,
                    data: chunk,
                }],
            },
        )
        .map_err(|e| anyhow!("Failed to send data PDV chunk: {}", e))?;
    }

    debug!(ctx_id, total_bytes = total, "Sent chunked data PDVs");
    Ok(())
}

// ── Association rejection ─────────────────────────────────────────────────────

/// Reject an incoming DICOM association with A-ASSOCIATE-RJ (local-limit-exceeded).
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
