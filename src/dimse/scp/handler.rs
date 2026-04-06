//! Per-connection DICOM association handler.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use dicom_encoding::transfer_syntax::TransferSyntaxIndex;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
use dicom_ul::{
    association::{
        server::{ServerAssociation, ServerAssociationOptions},
        Association, CloseSocket, SyncAssociation,
    },
    pdu::{
        writer::write_pdu,
        AssociationRJ, AssociationRJResult, AssociationRJServiceProviderPresentationReason,
        AssociationRJSource, Pdu, PDataValue, PDataValueType,
    },
};
use tracing::{debug, error, info, warn};

use crate::{
    archive::store::{
        cfind_to_archive_filters, extract_instance_metadata, instance_row_to_cfind_dataset,
        requested_tags, series_row_to_cfind_dataset, study_row_to_cfind_dataset,
    },
    backend::Backend,
    config::Config,
    dicomweb::client::qido::QidoClient,
};
use crate::dimse::{
    build_cfind_rsp_command, build_cget_rsp_command, build_cstore_rq_command,
    build_cstore_rsp_command, build_cecho_rsp_command,
    C_FIND_RQ, C_GET_RQ, C_STORE_RQ, C_ECHO_RQ,
    DimseCommand, EXPLICIT_VR_LE, IMPLICIT_VR_LE, PATIENT_ROOT_FIND, PATIENT_ROOT_GET,
    STATUS_FAILURE_CANNOT_UNDERSTAND, STATUS_PENDING, STATUS_SUCCESS,
    STATUS_WARNING_SUBOP_INCOMPLETE, STORAGE_SOP_CLASSES, STUDY_ROOT_FIND, STUDY_ROOT_GET,
    VERIFICATION_SOP_CLASS,
};
use super::mapping::{cget_uids, cfind_to_qido_params, qido_match_to_cfind_dataset, query_level};

// ── Sub-op instance ───────────────────────────────────────────────────────────

struct SubopInstance {
    sop_class_uid: String,
    sop_instance_uid: String,
    object: InMemDicomObject,
}

// ── Entry point ───────────────────────────────────────────────────────────────

pub async fn handle_connection(
    socket: TcpStream,
    config: &Config,
    backend: &Backend,
    tls_config: Option<Arc<rustls::ServerConfig>>,
) -> Result<()> {
    let peer = socket
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let peer_ip = socket
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    info!(peer = %peer, "Accepted DICOM connection");

    let mut opts = ServerAssociationOptions::new()
        .ae_title(config.scp.ae_title.as_str())
        .with_abstract_syntax(STUDY_ROOT_FIND)
        .with_abstract_syntax(PATIENT_ROOT_FIND)
        .with_abstract_syntax(STUDY_ROOT_GET)
        .with_abstract_syntax(PATIENT_ROOT_GET)
        .with_abstract_syntax(VERIFICATION_SOP_CLASS)
        .with_transfer_syntax(EXPLICIT_VR_LE)
        .with_transfer_syntax(IMPLICIT_VR_LE)
        .max_pdu_length(config.scp.max_pdu_length);

    for sop in STORAGE_SOP_CLASSES {
        opts = opts.with_abstract_syntax(*sop);
    }

    if let Some(tls) = tls_config {
        let assoc = tokio::task::block_in_place(|| {
            opts.tls_config(tls)
                .establish_tls(socket)
                .map_err(|e| anyhow!("TLS association negotiation failed: {}", e))
        })?;
        return run_association(assoc, peer, peer_ip, config, backend).await;
    }

    let assoc = tokio::task::block_in_place(|| {
        opts.establish(socket)
            .map_err(|e| anyhow!("Association negotiation failed: {}", e))
    })?;
    run_association(assoc, peer, peer_ip, config, backend).await
}

async fn run_association<S>(
    mut assoc: ServerAssociation<S>,
    peer: String,
    peer_ip: String,
    config: &Config,
    backend: &Backend,
) -> Result<()>
where
    S: Read + Write + CloseSocket + Send + 'static,
    ServerAssociation<S>: SyncAssociation<S>,
{
    info!(peer = %peer, peer_ae = assoc.peer_ae_title(), "Association established");
    debug!(
        acceptor_max_pdu = assoc.acceptor_max_pdu_length(),
        requestor_max_pdu = assoc.requestor_max_pdu_length(),
        "PDU length negotiation"
    );

    for pc in assoc.presentation_contexts() {
        use dicom_ul::pdu::PresentationContextResultReason;
        if pc.reason == PresentationContextResultReason::Acceptance {
            debug!(ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
                   transfer_syntax = %pc.transfer_syntax, "Presentation context accepted");
        } else {
            debug!(ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
                   reason = ?pc.reason, "Presentation context rejected");
        }
    }

    // ── AET / IP filtering (archive mode only) ────────────────────────────────
    if let Backend::LocalArchive(_) = backend {
        if let Some(arc_cfg) = &config.archive {
            if !arc_cfg.accept_any_aet {
                let peer_aet = assoc.peer_ae_title().trim().to_string();
                let allowed = arc_cfg.allowed_callers.iter().any(|c| {
                    let aet_ok = c.aet.as_deref().map_or(true, |a| a.trim() == peer_aet.as_str());
                    let ip_ok  = c.ip.as_deref().map_or(true, |i| i.trim() == peer_ip.as_str());
                    aet_ok && ip_ok
                });
                if !allowed {
                    warn!(peer_aet = %peer_aet, peer_ip = %peer_ip,
                          "Caller not in allowed list; aborting association");
                    let _ = tokio::task::block_in_place(|| assoc.abort());
                    return Ok(());
                }
            }
        }
    }

    // ── Main receive loop ─────────────────────────────────────────────────────
    loop {
        let msg = match tokio::task::block_in_place(|| receive_message(&mut assoc)) {
            Ok(m) => m,
            Err(e) => {
                error!(error = %e, "Error receiving DIMSE message; aborting association");
                let _ = tokio::task::block_in_place(|| assoc.abort());
                break;
            }
        };

        match msg {
            AssocMessage::CFind { cmd, id_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       ctx_id, ts = %ts_uid, "C-FIND-RQ received");
                if let Err(e) = handle_cfind(&mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, backend).await {
                    error!(error = %e, "C-FIND processing error");
                    let rsp = build_cfind_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id,
                        STATUS_FAILURE_CANNOT_UNDERSTAND, false,
                    );
                    let _ = tokio::task::block_in_place(|| send_command(&mut assoc, ctx_id, rsp));
                }
            }
            AssocMessage::CGet { cmd, id_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       ctx_id, ts = %ts_uid, "C-GET-RQ received");
                if let Err(e) = handle_cget(&mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, backend).await {
                    error!(error = %e, "C-GET processing error");
                    let rsp = build_cget_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id,
                        STATUS_FAILURE_CANNOT_UNDERSTAND, 0, 0, 0, 0,
                    );
                    let _ = tokio::task::block_in_place(|| send_command(&mut assoc, ctx_id, rsp));
                }
            }
            AssocMessage::CEcho { cmd, ctx_id } => {
                debug!(msg_id = cmd.message_id, "C-ECHO-RQ received");
                if let Err(e) = handle_cecho(&mut assoc, &cmd, ctx_id) {
                    error!(error = %e, "C-ECHO processing error");
                }
            }
            AssocMessage::CStore { cmd, data_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       ctx_id, ts = %ts_uid, "C-STORE-RQ received");
                let status = match handle_cstore(&cmd, &data_bytes, &ts_uid, backend).await {
                    Ok(()) => STATUS_SUCCESS,
                    Err(e) => {
                        error!(error = %e, "C-STORE processing error");
                        STATUS_FAILURE_CANNOT_UNDERSTAND
                    }
                };
                let rsp = build_cstore_rsp_command(
                    &cmd.affected_sop_class, cmd.message_id, status, &cmd.affected_sop_instance,
                );
                if let Err(e) = tokio::task::block_in_place(|| send_command(&mut assoc, ctx_id, rsp)) {
                    error!(error = %e, "Failed to send C-STORE-RSP");
                }
            }
            AssocMessage::Release => {
                info!(peer = %peer, "Association released");
                if let Err(e) = tokio::task::block_in_place(|| {
                    assoc.send(&Pdu::ReleaseRP).map_err(|e| anyhow!("Release response failed: {}", e))
                }) {
                    warn!(error = %e, "Could not send A-RELEASE-RP (peer likely closed connection first)");
                }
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
    CFind  { cmd: DimseCommand, id_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CGet   { cmd: DimseCommand, id_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CStore { cmd: DimseCommand, data_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CEcho  { cmd: DimseCommand, ctx_id: u8 },
    Release,
    Abort,
    Unknown(u16),
}

fn receive_message<S>(assoc: &mut ServerAssociation<S>) -> Result<AssocMessage>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let mut cmd_bytes: Vec<u8> = Vec::new();
    let mut data_bytes: Vec<u8> = Vec::new();
    let mut ctx_id: u8 = 0;
    let mut cmd_complete = false;
    let mut data_complete = false;

    loop {
        if cmd_complete {
            let cmd = DimseCommand::parse(&cmd_bytes)?;
            if !cmd.has_dataset() || data_complete {
                if cmd.command_field == C_ECHO_RQ {
                    return Ok(AssocMessage::CEcho { cmd, ctx_id });
                }
                let ts_uid = resolve_ts(assoc, ctx_id);
                return Ok(dispatch(cmd, data_bytes, ctx_id, ts_uid));
            }
        }

        let pdu = assoc.receive()
            .map_err(|e| anyhow!("PDU receive error: {}", e))?;

        match pdu {
            Pdu::PData { data } => {
                for pdv in data {
                    log_pdv(&pdv);
                    match pdv.value_type {
                        PDataValueType::Command => {
                            ctx_id = pdv.presentation_context_id;
                            cmd_bytes.extend_from_slice(&pdv.data);
                            if pdv.is_last { cmd_complete = true; }
                        }
                        PDataValueType::Data => {
                            data_bytes.extend_from_slice(&pdv.data);
                            if pdv.is_last { data_complete = true; }
                        }
                    }
                }
            }
            Pdu::ReleaseRQ => return Ok(AssocMessage::Release),
            Pdu::AbortRQ { .. } => return Ok(AssocMessage::Abort),
            other => {
                debug!("Ignoring unexpected PDU during message receive: {:?}", other);
            }
        }
    }
}

fn dispatch(cmd: DimseCommand, data_bytes: Vec<u8>, ctx_id: u8, ts_uid: String) -> AssocMessage {
    match cmd.command_field {
        C_FIND_RQ  => AssocMessage::CFind  { cmd, id_bytes: data_bytes, ctx_id, ts_uid },
        C_GET_RQ   => AssocMessage::CGet   { cmd, id_bytes: data_bytes, ctx_id, ts_uid },
        C_STORE_RQ => AssocMessage::CStore { cmd, data_bytes, ctx_id, ts_uid },
        other      => AssocMessage::Unknown(other),
    }
}

// ── C-ECHO ────────────────────────────────────────────────────────────────────

fn handle_cecho<S>(assoc: &mut ServerAssociation<S>, cmd: &DimseCommand, ctx_id: u8) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let rsp = build_cecho_rsp_command(&cmd.affected_sop_class, cmd.message_id);
    send_command(assoc, ctx_id, rsp)?;
    info!(msg_id = cmd.message_id, "C-ECHO-RSP sent");
    Ok(())
}

// ── C-STORE ───────────────────────────────────────────────────────────────────

async fn handle_cstore(
    cmd: &DimseCommand,
    data_bytes: &[u8],
    ts_uid: &str,
    backend: &Backend,
) -> Result<()> {
    match backend {
        Backend::DicomWeb { stow, .. } => {
            stow.store_instance(data_bytes).await?;
            info!(msg_id = cmd.message_id, "C-STORE forwarded to STOW-RS");
        }
        Backend::Dimse { .. } => {
            return Err(anyhow!("DIMSE SCU backend is not supported for DIMSE SCP frontend"));
        }
        Backend::LocalArchive(store) => {
            let obj = tokio::task::block_in_place(|| decode_dataset(data_bytes, ts_uid))?;
            let meta = extract_instance_metadata(&obj)?;
            tokio::task::block_in_place(|| store.store_instance(data_bytes, ts_uid, &meta))?;
            info!(msg_id = cmd.message_id, sop = %meta.sop_instance_uid, "C-STORE archived");
        }
    }
    Ok(())
}

// ── C-FIND ────────────────────────────────────────────────────────────────────

async fn handle_cfind<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    backend: &Backend,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let identifier = tokio::task::block_in_place(|| decode_dataset(id_bytes, ts_uid))?;
    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    info!(msg_id = cmd.message_id, level = %level, "Processing C-FIND-RQ");

    for elem in identifier.iter() {
        let tag = elem.header().tag;
        if let Ok(val) = elem.value().to_str() {
            if !val.trim().is_empty() {
                debug!(tag = %tag, value = %val, "C-FIND identifier attribute (with value)");
            } else {
                debug!(tag = %tag, "C-FIND identifier attribute (empty)");
            }
        }
    }

    let matches: Vec<InMemDicomObject> = match backend {
        Backend::DicomWeb { qido, .. } => cfind_dicomweb(&identifier, &level, qido).await?,
        Backend::Dimse { .. } => {
            return Err(anyhow!("DIMSE SCU backend is not supported for DIMSE SCP frontend"));
        }
        Backend::LocalArchive(store) => {
            let filters = cfind_to_archive_filters(&identifier);
            let req = requested_tags(&identifier);
            tokio::task::block_in_place(|| {
                match level.as_str() {
                    "STUDY" | "PATIENT" => store
                        .find_studies(&filters)
                        .and_then(|rows| rows.iter().map(|r| study_row_to_cfind_dataset(r, &req)).collect()),
                    "SERIES" => store
                        .find_series(&filters)
                        .and_then(|rows| rows.iter().map(|r| series_row_to_cfind_dataset(r, &req)).collect()),
                    "IMAGE" => store
                        .find_instances(&filters)
                        .and_then(|rows| rows.iter().map(|r| instance_row_to_cfind_dataset(r, &req)).collect()),
                    other => {
                        warn!(level = other, "Unknown QR level; defaulting to STUDY");
                        store
                            .find_studies(&filters)
                            .and_then(|rows| rows.iter().map(|r| study_row_to_cfind_dataset(r, &req)).collect())
                    }
                }
            })?
        }
    };

    let total = matches.len();
    for (i, dataset) in matches.iter().enumerate() {
        let (cmd_bytes, data_bytes) = tokio::task::block_in_place(|| {
            let data_bytes = encode_dataset(dataset, ts_uid)?;
            let cmd_bytes = build_cfind_rsp_command(
                &cmd.affected_sop_class, cmd.message_id, STATUS_PENDING, true,
            );
            Ok::<_, anyhow::Error>((cmd_bytes, data_bytes))
        })?;

        debug!(msg_id = cmd.message_id, match_index = i, of_total = total,
               bytes = data_bytes.len(), "Sending C-FIND-RSP pending");
        tokio::task::block_in_place(|| send_command(assoc, ctx_id, cmd_bytes))?;
        tokio::task::block_in_place(|| send_data(assoc, ctx_id, data_bytes))?;
    }

    info!(msg_id = cmd.message_id, matches = total, "Sending C-FIND-RSP success");
    let cmd_bytes = build_cfind_rsp_command(
        &cmd.affected_sop_class, cmd.message_id, STATUS_SUCCESS, false,
    );
    tokio::task::block_in_place(|| send_command(assoc, ctx_id, cmd_bytes))?;
    Ok(())
}

async fn cfind_dicomweb(
    identifier: &InMemDicomObject,
    level: &str,
    qido: &QidoClient,
) -> Result<Vec<InMemDicomObject>> {
    let filters = cfind_to_qido_params(identifier);
    let resp_level = match level { "PATIENT" => "STUDY", "IMAGE" => "IMAGE", other => other };
    let qido_matches = match level {
        "STUDY" | "PATIENT" => qido.query_studies(&filters).await?,
        "SERIES"            => qido.query_series(&filters).await?,
        "IMAGE"             => qido.query_instances(&filters).await?,
        other => {
            warn!(level = other, "Unknown QR level; defaulting to STUDY");
            qido.query_studies(&filters).await?
        }
    };
    qido_matches.iter().map(|m| qido_match_to_cfind_dataset(m, resp_level)).collect()
}

// ── C-GET ─────────────────────────────────────────────────────────────────────

async fn handle_cget<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    backend: &Backend,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let identifier = tokio::task::block_in_place(|| decode_dataset(id_bytes, ts_uid))?;
    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    info!(msg_id = cmd.message_id, level = %level, "Processing C-GET-RQ");

    let (study_uid, series_uid, sop_uid) = cget_uids(&identifier);
    let study_uid = study_uid.ok_or_else(|| anyhow!("C-GET-RQ missing StudyInstanceUID"))?;

    let mut completed: u16 = 0;
    let mut failed: u16 = 0;
    let mut warnings: u16 = 0;
    let mut next_msg_id: u16 = cmd.message_id.wrapping_add(1);

    match backend {
        Backend::Dimse { .. } => {
            return Err(anyhow!("DIMSE SCU backend is not supported for DIMSE SCP frontend"));
        }
        Backend::DicomWeb { wado, .. } => {
            let mut rx = match level.as_str() {
                "STUDY" | "PATIENT" => wado.retrieve_study(&study_uid).await?,
                "SERIES" => {
                    let s = series_uid.ok_or_else(|| anyhow!("C-GET SERIES missing SeriesInstanceUID"))?;
                    wado.retrieve_series(&study_uid, &s).await?
                }
                "IMAGE" => {
                    let s = series_uid.ok_or_else(|| anyhow!("C-GET IMAGE missing SeriesInstanceUID"))?;
                    let i = sop_uid.ok_or_else(|| anyhow!("C-GET IMAGE missing SOPInstanceUID"))?;
                    wado.retrieve_instance(&study_uid, &s, &i).await?
                }
                other => {
                    warn!(level = other, "Unknown QR level for C-GET; defaulting to STUDY");
                    wado.retrieve_study(&study_uid).await?
                }
            };

            while let Some(result) = rx.recv().await {
                let subop_opt = match result {
                    Err(e) => { error!(error = %e, "WADO-RS instance error"); failed += 1; None }
                    Ok(wi) => Some(SubopInstance {
                        sop_class_uid: wi.sop_class_uid,
                        sop_instance_uid: wi.sop_instance_uid,
                        object: wi.object,
                    }),
                };
                if let Some(subop) = subop_opt {
                    match tokio::task::block_in_place(|| do_cstore_subop(assoc, &subop, &mut next_msg_id)) {
                        Ok(status) => update_counters(status, &mut completed, &mut failed, &mut warnings),
                        Err(e) => { error!(error = %e, "C-STORE sub-op failed"); failed += 1; }
                    }
                }
                let rsp = build_cget_rsp_command(
                    &cmd.affected_sop_class, cmd.message_id, STATUS_PENDING,
                    0, completed, failed, warnings,
                );
                tokio::task::block_in_place(|| send_command(assoc, ctx_id, rsp))?;
            }
        }

        Backend::LocalArchive(store) => {
            let stored = tokio::task::block_in_place(|| {
                match level.as_str() {
                    "STUDY" | "PATIENT" => store.get_instances_for_study(&study_uid),
                    "SERIES" => {
                        let s = series_uid.ok_or_else(|| anyhow!("C-GET SERIES missing SeriesInstanceUID"))?;
                        store.get_instances_for_series(&s)
                    }
                    "IMAGE" => {
                        let s = sop_uid.ok_or_else(|| anyhow!("C-GET IMAGE missing SOPInstanceUID"))?;
                        store.get_instance(&s)
                    }
                    other => {
                        warn!(level = other, "Unknown QR level for archive C-GET; defaulting to STUDY");
                        store.get_instances_for_study(&study_uid)
                    }
                }
            })?;

            for si in &stored {
                let subop_result = tokio::task::block_in_place(|| {
                    let raw = std::fs::read(&si.file_path)
                        .with_context(|| format!("Cannot read {}", si.file_path.display()))?;
                    Ok::<(Vec<u8>, String), anyhow::Error>((raw, si.transfer_syntax.clone()))
                });

                match subop_result {
                    Err(e) => { error!(error = %e, "Failed to load archived instance"); failed += 1; }
                    Ok((raw, stored_ts)) => {
                        match tokio::task::block_in_place(|| {
                            do_cstore_subop_raw(assoc, &si.sop_class_uid, &si.sop_instance_uid, raw, &stored_ts, &mut next_msg_id)
                        }) {
                            Ok(status) => update_counters(status, &mut completed, &mut failed, &mut warnings),
                            Err(e) => { error!(error = %e, "C-STORE sub-op failed"); failed += 1; }
                        }
                    }
                }

                let rsp = build_cget_rsp_command(
                    &cmd.affected_sop_class, cmd.message_id, STATUS_PENDING,
                    0, completed, failed, warnings,
                );
                tokio::task::block_in_place(|| send_command(assoc, ctx_id, rsp))?;
            }
        }
    }

    let final_status = if failed == 0 && warnings == 0 {
        STATUS_SUCCESS
    } else if completed == 0 {
        STATUS_FAILURE_CANNOT_UNDERSTAND
    } else {
        STATUS_WARNING_SUBOP_INCOMPLETE
    };

    info!(msg_id = cmd.message_id, completed, failed, warnings, "Sending C-GET-RSP final");
    let rsp = build_cget_rsp_command(
        &cmd.affected_sop_class, cmd.message_id, final_status,
        0, completed, failed, warnings,
    );
    tokio::task::block_in_place(|| send_command(assoc, ctx_id, rsp))?;
    Ok(())
}

/// Send one C-STORE sub-op command+data, receive C-STORE-RSP.
/// Must be called inside block_in_place.
fn do_cstore_subop<S>(
    assoc: &mut ServerAssociation<S>,
    subop: &SubopInstance,
    next_msg_id: &mut u16,
) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let (store_ctx_id, store_ts) = find_presentation_context(assoc, &subop.sop_class_uid)
        .ok_or_else(|| anyhow!("No presentation context for SOP class {}", subop.sop_class_uid))?;

    let dataset_bytes = encode_dataset(&subop.object, &store_ts)?;
    let msg_id = *next_msg_id;
    *next_msg_id = next_msg_id.wrapping_add(1);

    let store_cmd = build_cstore_rq_command(&subop.sop_class_uid, msg_id, &subop.sop_instance_uid);
    let send_max_pdu = assoc.requestor_max_pdu_length();

    debug!(sop_instance = %subop.sop_instance_uid, ctx_id = store_ctx_id,
           ts = %store_ts, bytes = dataset_bytes.len(), "Sending C-STORE-RQ");

    send_command(assoc, store_ctx_id, store_cmd)?;
    send_data_chunked(assoc, store_ctx_id, dataset_bytes, send_max_pdu as usize)?;

    let status = receive_cstore_rsp(assoc)?;
    debug!(status, "C-STORE-RSP received");
    Ok(status)
}

/// Send one C-STORE sub-op using raw bytes, transcoding only if the stored
/// transfer syntax differs from the negotiated one.
/// Must be called inside block_in_place.
fn do_cstore_subop_raw<S>(
    assoc: &mut ServerAssociation<S>,
    sop_class_uid: &str,
    sop_instance_uid: &str,
    raw: Vec<u8>,
    stored_ts: &str,
    next_msg_id: &mut u16,
) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let (store_ctx_id, negotiated_ts) = find_presentation_context(assoc, sop_class_uid)
        .ok_or_else(|| anyhow!("No presentation context for SOP class {}", sop_class_uid))?;

    let dataset_bytes = if stored_ts == negotiated_ts {
        raw
    } else {
        let object = decode_dataset(&raw, stored_ts)?;
        encode_dataset(&object, &negotiated_ts)?
    };

    let msg_id = *next_msg_id;
    *next_msg_id = next_msg_id.wrapping_add(1);

    let store_cmd = build_cstore_rq_command(sop_class_uid, msg_id, sop_instance_uid);
    let send_max_pdu = assoc.requestor_max_pdu_length();

    debug!(sop_instance = %sop_instance_uid, ctx_id = store_ctx_id,
           ts = %negotiated_ts, bytes = dataset_bytes.len(), "Sending C-STORE-RQ");

    send_command(assoc, store_ctx_id, store_cmd)?;
    send_data_chunked(assoc, store_ctx_id, dataset_bytes, send_max_pdu as usize)?;

    let status = receive_cstore_rsp(assoc)?;
    debug!(status, "C-STORE-RSP received");
    Ok(status)
}

fn update_counters(status: u16, completed: &mut u16, failed: &mut u16, warnings: &mut u16) {
    if status == 0x0000 {
        *completed += 1;
    } else if status & 0xF000 == 0xB000 {
        *completed += 1;
        *warnings += 1;
    } else {
        *failed += 1;
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn resolve_ts<S: Read + Write + CloseSocket>(assoc: &ServerAssociation<S>, ctx_id: u8) -> String {
    assoc.presentation_contexts().iter()
        .find(|pc| pc.id == ctx_id)
        .map(|pc| pc.transfer_syntax.clone())
        .unwrap_or_else(|| EXPLICIT_VR_LE.to_string())
}

fn log_pdv(pdv: &PDataValue) {
    debug!(ctx_id = pdv.presentation_context_id, value_type = ?pdv.value_type,
           is_last = pdv.is_last, bytes = pdv.data.len(), "P-DATA PDV");
}

fn find_presentation_context<S: Read + Write + CloseSocket>(assoc: &ServerAssociation<S>, sop_class_uid: &str) -> Option<(u8, String)> {
    use dicom_ul::pdu::PresentationContextResultReason;
    assoc.presentation_contexts().iter()
        .find(|pc| pc.abstract_syntax == sop_class_uid && pc.reason == PresentationContextResultReason::Acceptance)
        .map(|pc| (pc.id, pc.transfer_syntax.clone()))
}

fn receive_cstore_rsp<S>(assoc: &mut ServerAssociation<S>) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let mut cmd_bytes: Vec<u8> = Vec::new();
    let mut cmd_complete = false;
    loop {
        if cmd_complete {
            return Ok(DimseCommand::parse(&cmd_bytes)?.status);
        }
        let pdu = assoc.receive()
            .map_err(|e| anyhow!("PDU receive error waiting for C-STORE-RSP: {}", e))?;
        match pdu {
            Pdu::PData { data } => {
                for pdv in data {
                    if pdv.value_type == PDataValueType::Command {
                        cmd_bytes.extend_from_slice(&pdv.data);
                        if pdv.is_last { cmd_complete = true; }
                    }
                }
            }
            other => return Err(anyhow!("Unexpected PDU waiting for C-STORE-RSP: {:?}", other)),
        }
    }
}

pub fn reject_connection(mut socket: TcpStream) {
    let peer = socket.peer_addr().map(|a| a.to_string()).unwrap_or_else(|_| "unknown".to_string());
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

fn send_command<S>(assoc: &mut ServerAssociation<S>, ctx_id: u8, data: Vec<u8>) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let bytes = data.len();
    assoc.send(&Pdu::PData { data: vec![PDataValue {
        presentation_context_id: ctx_id, value_type: PDataValueType::Command,
        is_last: true, data,
    }] }).map_err(|e| anyhow!("Failed to send command PDV: {}", e))?;
    debug!(ctx_id, bytes, "Sent command PDV");
    Ok(())
}

fn send_data<S>(assoc: &mut ServerAssociation<S>, ctx_id: u8, data: Vec<u8>) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let bytes = data.len();
    assoc.send(&Pdu::PData { data: vec![PDataValue {
        presentation_context_id: ctx_id, value_type: PDataValueType::Data,
        is_last: true, data,
    }] }).map_err(|e| anyhow!("Failed to send data PDV: {}", e))?;
    debug!(ctx_id, bytes, "Sent data PDV");
    Ok(())
}

fn send_data_chunked<S>(
    assoc: &mut ServerAssociation<S>,
    ctx_id: u8,
    data: Vec<u8>,
    max_pdu_length: usize,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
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
        assoc.send(&Pdu::PData { data: vec![PDataValue {
            presentation_context_id: ctx_id, value_type: PDataValueType::Data,
            is_last, data: chunk,
        }] }).map_err(|e| anyhow!("Failed to send data PDV chunk: {}", e))?;
    }
    debug!(ctx_id, total_bytes = total, "Sent chunked data PDVs");
    Ok(())
}

fn decode_dataset(data: &[u8], ts_uid: &str) -> Result<InMemDicomObject> {
    let cursor = std::io::Cursor::new(data);
    match TransferSyntaxRegistry.get(ts_uid) {
        Some(ts) => InMemDicomObject::read_dataset_with_ts(cursor, ts)
            .map_err(|e| anyhow!("Failed to decode dataset (TS={}): {}", ts_uid, e)),
        None => {
            warn!(ts_uid, "Unknown TS; falling back to Explicit VR LE");
            let fallback = TransferSyntaxRegistry.get(EXPLICIT_VR_LE)
                .ok_or_else(|| anyhow!("Explicit VR LE TS not in registry"))?;
            InMemDicomObject::read_dataset_with_ts(cursor, fallback)
                .map_err(|e| anyhow!("Failed to decode dataset (fallback TS): {}", e))
        }
    }
}

fn encode_dataset(obj: &InMemDicomObject, ts_uid: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    match TransferSyntaxRegistry.get(ts_uid) {
        Some(ts) => obj.write_dataset_with_ts(&mut buf, ts)
            .map_err(|e| anyhow!("Failed to encode dataset (TS={}): {}", ts_uid, e))?,
        None => {
            warn!(ts_uid, "Unknown TS; encoding with Explicit VR LE");
            let fallback = TransferSyntaxRegistry.get(EXPLICIT_VR_LE)
                .ok_or_else(|| anyhow!("Explicit VR LE TS not in registry"))?;
            obj.write_dataset_with_ts(&mut buf, fallback)
                .map_err(|e| anyhow!("Failed to encode dataset (fallback TS): {}", e))?;
        }
    }
    Ok(buf)
}
