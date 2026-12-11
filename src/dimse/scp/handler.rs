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
//! Per-connection DICOM association handler.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_ul::{
    association::{
        server::{Negotiation, ServerAssociation, ServerAssociationOptions},
        Association, CloseSocket, SyncAssociation,
    },
    pdu::{
        writer::write_pdu,
        AssociationRJ, AssociationRJResult, AssociationRJServiceProviderPresentationReason,
        AssociationRJSource, Pdu, RequestorRoles, UserIdentityType,
        UserVariableItem,
    },
};
use tokio::sync::OwnedSemaphorePermit;
use tracing::{debug, error, info, warn};

use crate::{
    backend::{Backend, InstanceData, Stored},
    pipeline::{ClosedGuard, ObserveCtx, PipelineRegistry},
    config::{BackendMode, Config, DimseService, ScpConfig},
    dimse::auth::{GatewayAccessControl, PresentedIdentity},
    limits::PeerSlot,
    perf::{AssocMeter, AssocOutcome, OpKind, OpMeter},
    tui::{ScpAssocGuard, ScpOp},
    tui::state::{
        AssocDetails, NegotiatedContext, RoleSelection, SubscriptionEvent, TransferEntry,
        TransferProtocol,
    },
};
use crate::codec::rle::RLE_LOSSLESS;
use crate::dimse::{
    build_cfind_rsp_command, build_cfind_rsp_command_with_comment, build_cget_rsp_command,
    build_cmove_rsp_command,
    build_cecho_rsp_command, build_cstore_rsp_command, is_supported_qr_model,
    C_CANCEL_RQ, EXPLICIT_VR_LE, IMPLICIT_VR_LE,
    PATIENT_ROOT_FIND, PATIENT_ROOT_GET, PATIENT_ROOT_MOVE,
    STATUS_FAILURE_CANNOT_UNDERSTAND, STATUS_SOP_CLASS_NOT_SUPPORTED, STATUS_SUCCESS,
    STORAGE_SOP_CLASSES,
    STUDY_ROOT_FIND, STUDY_ROOT_GET, STUDY_ROOT_MOVE,
    VERIFICATION_SOP_CLASS,
};

use super::cfind::handle_cfind;
use super::cget::handle_cget;
use super::cmove::handle_cmove;
use super::cstore::handle_cstore;
use super::echo::handle_cecho;
use super::pdu::{AssocMessage, audit_ids, extract_transfer_uids, receive_message, send_command};
use crate::audit::{
    context::{AuditContext, Parties},
    Actor, AlertKind, AuditScope, DataAction, ScopeTemplate,
};
use crate::audit::event::SharedScope;

// ── Entry point ───────────────────────────────────────────────────────────────

/// The slots a connection was admitted with: a permit from the global
/// `max_associations` pool and its peer's share.
///
/// Given back the moment the peer asks to release — before the A-RELEASE-RP
/// goes out — so a client that opens its next association as soon as the
/// release is confirmed never finds the old one still holding a slot. On
/// every other way out they are given back when the handler returns.
#[derive(Default)]
pub struct Admission {
    permit: Option<OwnedSemaphorePermit>,
    peer_slot: Option<PeerSlot>,
}

impl Admission {
    pub(crate) fn new(permit: OwnedSemaphorePermit, peer_slot: PeerSlot) -> Self {
        Self { permit: Some(permit), peer_slot: Some(peer_slot) }
    }

    fn release(&mut self) {
        self.permit = None;
        self.peer_slot = None;
    }
}

pub async fn handle_connection(
    socket: TcpStream,
    config: &Config,
    backend: &Backend,
    tls_config: Option<Arc<rustls::ServerConfig>>,
    pipelines: &PipelineRegistry,
    guard: ScpAssocGuard,
    admission: Admission,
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

    // Dropped on every way out of this function, which is what records the
    // association — a failed negotiation included.
    let mut assoc_meter = AssocMeter::start(
        Arc::clone(&guard.gateway_state().perf),
        guard.id,
        peer.clone(),
        backend.label(),
    );

    // Only the archive backend validates the presented JWT. In gateway mode the
    // token belongs to the backend target, so the association is accepted here
    // and the token relayed onward from what the access check recorded.
    let enforced_auth = config.auth.as_ref()
        .filter(|_| config.backend.mode == BackendMode::Archive)
        .map(|a| Arc::new(a.clone()));
    let access_ctrl = GatewayAccessControl::new(enforced_auth.clone());
    let presented = access_ctrl.presented_identity();

    let mut opts = ServerAssociationOptions::new()
        .ae_access_control(access_ctrl)
        .ae_title(config.frontend.scp.ae_title.as_str())
        .with_negotiation(GatewayRoleNegotiation)
        .max_pdu_length(config.frontend.scp.max_pdu_length);
    // dicom-ul picks, per context, the first syntax in the requestor's order
    // that is on this list; the list's own order does not matter.
    for ts in accepted_transfer_syntaxes(&config.frontend.scp) {
        opts = opts.with_transfer_syntax(ts);
    }

    for sop in accepted_abstract_syntaxes(&config.frontend.scp) {
        opts = opts.with_abstract_syntax(sop);
    }
    // `false` is dicom-ul's default too; set either way so the policy is
    // visible here. Q/R models and DIMSE commands the gateway does not
    // implement are refused in the receive loop instead.
    opts = opts.promiscuous(config.frontend.scp.accept_unknown_sop_classes);

    let audit = guard.gateway_state().audit().cloned();
    if let Some(tls) = tls_config {
        let mut assoc = tokio::task::block_in_place(|| {
            opts.tls_config(tls)
                .establish_tls(socket)
                .map_err(|e| anyhow!("TLS association negotiation failed: {}", e))
        })
        .inspect_err(|e| audit_refused(audit.as_deref(), &peer_ip, &presented, true, e))?;
        // Identity binding: the certificate, verified by the handshake, has
        // to name the AE title the token was issued for. Only known once the
        // association request is in, so a mismatch aborts what was accepted.
        let certificate_cn = assoc
            .inner_stream()
            .conn
            .peer_certificates()
            .and_then(|chain| chain.first())
            .and_then(|leaf| dicom_gateway::pki::common_name(leaf));
        if let Err(reason) = crate::auth::certificate_matches_token(
            enforced_auth.as_deref(),
            presented.subject().as_deref(),
            certificate_cn.as_deref(),
        ) {
            warn!(peer = %peer, calling_ae = %assoc.peer_ae_title().trim(), reason = %reason, "Association aborted");
            if let Some(audit) = &audit {
                let caller = Actor::dicom_node(assoc.peer_ae_title().trim(), Some(peer_ip.clone()), certificate_cn.clone());
                audit.peer_alert(AlertKind::NodeAuthentication, &peer_ip, caller, format!("association aborted: {reason}"));
            }
            let _ = tokio::task::block_in_place(|| assoc.abort());
            return Err(anyhow!("Association aborted: {reason}"));
        }
        guard.set_details(association_details(&assoc, true, &presented));
        let token = presented.jwt();
        // What the gateway verified about the caller, for the audit trail: the
        // validated token's subject, else the certificate the handshake checked.
        let verified = presented.subject().or(certificate_cn);
        return run_association(assoc, peer, peer_ip, config, backend, pipelines, guard, admission, token, verified, &mut assoc_meter).await;
    }

    let assoc = tokio::task::block_in_place(|| {
        opts.establish(socket)
            .map_err(|e| anyhow!("Association negotiation failed: {}", e))
    })
    .inspect_err(|e| audit_refused(audit.as_deref(), &peer_ip, &presented, false, e))?;
    guard.set_details(association_details(&assoc, false, &presented));
    let token = presented.jwt();
    let verified = presented.subject();
    run_association(assoc, peer, peer_ip, config, backend, pipelines, guard, admission, token, verified, &mut assoc_meter).await
}

/// Record why an association from `peer_ip` was not established (plan 43):
/// a refused token or AE title is the use of a restricted function, a
/// refused TLS handshake a node authentication failure. Anything else is a
/// protocol error, not a security event.
fn audit_refused(
    audit: Option<&AuditContext>,
    peer_ip: &str,
    presented: &PresentedIdentity,
    tls: bool,
    error: &anyhow::Error,
) {
    let Some(audit) = audit else { return };
    if let Some((calling_ae, reason)) = presented.refusal() {
        let caller = Actor::dicom_node(&calling_ae, Some(peer_ip.to_string()), None);
        audit.peer_alert(AlertKind::UseOfRestrictedFunction, peer_ip, caller, format!("association refused: {reason}"));
        return;
    }
    let tls_refused = tls
        && error.chain().any(|cause| {
            cause.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::InvalidData)
                || cause.downcast_ref::<rustls::Error>().is_some()
        });
    if tls_refused {
        let caller = Actor::http_client(peer_ip.to_string(), None);
        audit.peer_alert(AlertKind::NodeAuthentication, peer_ip, caller, format!("TLS handshake refused: {error:#}"));
    }
}

/// Role negotiation handler for the C-GET SCP association.
///
/// Confirms (echoes) whatever SCU/SCP roles the requestor proposed for each SOP
/// class. This is required so C-GET SCUs (e.g. pynetdicom >= 2.0) get their SCP
/// role confirmed in the Association-AC for the storage sub-operation SOP classes.
/// It is the parsed, native (dicom-ul >= 0.10) equivalent of the raw 0x54
/// role-selection echo that the former `dicom-ul-patched` fork carried.
#[derive(Debug, Default, Copy, Clone)]
struct GatewayRoleNegotiation;

impl Negotiation for GatewayRoleNegotiation {
    fn negotiate_roles(
        &self,
        _sop_class_uid: &str,
        scu_role: bool,
        scp_role: bool,
    ) -> Option<RequestorRoles> {
        Some(RequestorRoles {
            scu: scu_role,
            scp: scp_role,
        })
    }
}

/// What the association negotiated, for the admin UI's association detail.
///
/// The peer's implementation class UID and version name are not among it:
/// dicom-ul keeps only the gateway's own A-ASSOCIATE-AC items, so the role
/// selections below are the ones the gateway confirmed — all it was offered.
fn association_details<S>(
    assoc: &ServerAssociation<S>,
    tls: bool,
    presented: &PresentedIdentity,
) -> AssocDetails
where
    S: Read + Write + CloseSocket,
{
    use dicom_ul::pdu::PresentationContextResultReason as Reason;

    let contexts = assoc
        .presentation_contexts()
        .iter()
        .map(|pc| NegotiatedContext {
            id: pc.id,
            abstract_syntax: pc.abstract_syntax.trim_end_matches('\0').to_string(),
            transfer_syntax: (pc.reason == Reason::Acceptance)
                .then(|| pc.transfer_syntax.trim_end_matches('\0').to_string()),
            result: match pc.reason {
                Reason::Acceptance => "accepted",
                Reason::UserRejection => "user_rejection",
                Reason::NoReason => "no_reason",
                Reason::AbstractSyntaxNotSupported => "abstract_syntax_not_supported",
                Reason::TransferSyntaxesNotSupported => "transfer_syntaxes_not_supported",
            },
        })
        .collect();
    let roles = assoc
        .user_variables()
        .iter()
        .filter_map(|item| match item {
            UserVariableItem::ScuScpRoleSelectionSubItem(uid, roles) => Some(RoleSelection {
                sop_class_uid: uid.trim_end_matches('\0').to_string(),
                scu: roles.scu,
                scp: roles.scp,
            }),
            _ => None,
        })
        .collect();
    let user_identity = presented.get().map(|id| match id.identity_type() {
        UserIdentityType::Username => "username",
        UserIdentityType::UsernamePassword => "username and passcode",
        UserIdentityType::KerberosServiceTicket => "Kerberos service ticket",
        UserIdentityType::SamlAssertion => "SAML assertion",
        UserIdentityType::Jwt => "JWT",
        _ => "other",
    });

    AssocDetails {
        called_aet: assoc.called_ae_title().trim().to_string(),
        tls,
        requestor_max_pdu: assoc.requestor_max_pdu_length(),
        acceptor_max_pdu: assoc.acceptor_max_pdu_length(),
        user_identity,
        contexts,
        roles,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_association<S>(
    mut assoc: ServerAssociation<S>,
    peer: String,
    peer_ip: String,
    config: &Config,
    backend: &Backend,
    pipelines: &PipelineRegistry,
    guard: ScpAssocGuard,
    mut admission: Admission,
    token: Option<String>,
    verified: Option<String>,
    assoc_meter: &mut AssocMeter,
) -> Result<()>
where
    S: Read + Write + CloseSocket + Send + 'static,
    ServerAssociation<S>: SyncAssociation<S>,
{
    guard.set_aet(assoc.peer_ae_title().trim());
    assoc_meter.established(assoc.peer_ae_title().trim());
    info!(peer = %peer, peer_ae = assoc.peer_ae_title(), "Association established");
    debug!(
        acceptor_max_pdu = assoc.acceptor_max_pdu_length(),
        requestor_max_pdu = assoc.requestor_max_pdu_length(),
        "PDU length negotiation"
    );

    log_negotiation(&assoc, &peer, &peer_ip, config, &guard);

    // ── AET / IP filtering (archive mode only) ────────────────────────────────
    if let Backend::LocalArchive(_) = backend
        && let Some(arc_cfg) = &config.archive
            && !arc_cfg.accept_any_aet {
                let peer_aet = assoc.peer_ae_title().trim().to_string();
                let allowed = arc_cfg.allowed_callers.iter().any(|c| {
                    let aet_ok = c.aet.as_deref().is_none_or(|a| a.trim() == peer_aet.as_str());
                    let ip_ok  = c.ip.as_deref().is_none_or(|i| i.trim() == peer_ip.as_str());
                    aet_ok && ip_ok
                });
                if !allowed {
                    warn!(peer_aet = %peer_aet, peer_ip = %peer_ip,
                          "Caller not in allowed list; aborting association");
                    if let Some(audit) = guard.gateway_state().audit() {
                        let caller = Actor::dicom_node(&peer_aet, Some(peer_ip.clone()), verified.clone());
                        let detail = "association aborted: caller not in [archive] allowed_callers".to_string();
                        audit.peer_alert(AlertKind::UseOfRestrictedFunction, &peer_ip, caller, detail);
                    }
                    assoc_meter.set_outcome(AssocOutcome::Refused);
                    let _ = tokio::task::block_in_place(|| assoc.abort());
                    return Ok(());
                }
            }

    // ── Scripted pipeline (plan 33), chosen by the called AE title ────────────
    let pipeline = pipelines.for_called_aet(assoc.called_ae_title());
    let calling_aet = assoc.peer_ae_title().trim().to_string();
    if let Some(p) = &pipeline {
        info!(peer = %peer, pipeline = %p.ae_title, "Association runs through a pipeline");
    }
    // Tells the pipeline the association is over, however this returns.
    let _closed = ClosedGuard {
        pipeline: pipeline.clone(),
        assoc_id: guard.id,
        calling_aet: calling_aet.clone(),
        token: token.clone(),
    };

    // ── Audit (plan 43): who takes part; transfers get one record per study
    // and leg for the whole association, queries one each ─────────────────
    let parties = guard.gateway_state().audit().map(|ctx| {
        let caller = Actor::dicom_node(&calling_aet, Some(peer_ip.clone()), verified.clone());
        Parties::new(ctx, caller, backend.audit_node(), backend.audit_credential(token.as_deref()))
    });
    let transfer_audit = parties.as_ref().map(Parties::inbound);
    // What the pipeline's on_receive rewrote, with the pipeline as the actor.
    let pipeline_audit = match (&pipeline, guard.gateway_state().audit()) {
        (Some(p), Some(ctx)) if p.has_on_receive() => {
            let template = ScopeTemplate::Accessed { actor: Actor::pipeline(&p.ae_title), action: DataAction::Update };
            Some(SharedScope::new(AuditScope::new(&ctx.sink, template)))
        }
        _ => None,
    };

    // ── Main receive loop ─────────────────────────────────────────────────────
    loop {
        let (msg, started) = match tokio::task::block_in_place(|| receive_message(&mut assoc)) {
            Ok(m) => m,
            Err(e) if is_idle_timeout(&e) => {
                // The socket read timeout fired: no inbound data for the whole
                // idle window. Reclaim the association slot rather than let a
                // silent peer hold it indefinitely.
                info!(peer = %peer, "Association idle timeout; closing");
                assoc_meter.set_outcome(AssocOutcome::IdleTimeout);
                let _ = tokio::task::block_in_place(|| assoc.abort());
                break;
            }
            Err(e) => {
                error!(error = %e, "Error receiving DIMSE message; aborting association");
                assoc_meter.set_outcome(AssocOutcome::Aborted);
                let _ = tokio::task::block_in_place(|| assoc.abort());
                break;
            }
        };

        // The operation's clock started at its first PDU; everything until the
        // whole message was in hand is receiving.
        let meter = OpMeter::started_at(started);
        meter.add_receive(meter.elapsed());

        match msg {
            AssocMessage::CFind { cmd, id_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       ctx_id, ts = %ts_uid, "C-FIND-RQ received");
                if !is_supported_qr_model(&cmd.affected_sop_class) {
                    let rsp = build_cfind_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id, STATUS_SOP_CLASS_NOT_SUPPORTED, false,
                    );
                    refuse_unsupported_model(&mut assoc, ctx_id, &cmd.affected_sop_class, rsp, &meter);
                    assoc_meter.record(&meter, OpKind::CFind, STATUS_SOP_CLASS_NOT_SUPPORTED);
                    continue;
                }
                if !config.frontend.scp.service_enabled(DimseService::CFind) {
                    let rsp = build_cfind_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id, STATUS_SOP_CLASS_NOT_SUPPORTED, false,
                    );
                    refuse_disabled_service(&mut assoc, ctx_id, DimseService::CFind, rsp, &meter);
                    assoc_meter.record(&meter, OpKind::CFind, STATUS_SOP_CLASS_NOT_SUPPORTED);
                    continue;
                }
                guard.set_op(ScpOp::CFind);
                let status = match handle_cfind(
                    &mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, backend, token.as_deref(), &meter,
                    parties.as_ref(),
                ).await {
                    Ok(()) => STATUS_SUCCESS,
                    Err(e) => {
                        error!(error = %format!("{e:#}"), "C-FIND processing error");
                        // A refused query says why; other failures keep no comment.
                        let rsp = build_cfind_rsp_command_with_comment(
                            &cmd.affected_sop_class, cmd.message_id,
                            STATUS_FAILURE_CANNOT_UNDERSTAND, false,
                            crate::error::GatewayError::bad_query(&e),
                        );
                        let _ = tokio::task::block_in_place(|| meter.delivery(|| send_command(&mut assoc, ctx_id, rsp)));
                        STATUS_FAILURE_CANNOT_UNDERSTAND
                    }
                };
                guard.set_op(ScpOp::Idle);
                assoc_meter.record(&meter, OpKind::CFind, status);
            }
            AssocMessage::CGet { cmd, id_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       ctx_id, ts = %ts_uid, "C-GET-RQ received");
                if !is_supported_qr_model(&cmd.affected_sop_class) {
                    let rsp = build_cget_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id, STATUS_SOP_CLASS_NOT_SUPPORTED, 0, 0, 0, 0,
                    );
                    refuse_unsupported_model(&mut assoc, ctx_id, &cmd.affected_sop_class, rsp, &meter);
                    assoc_meter.record(&meter, OpKind::CGet, STATUS_SOP_CLASS_NOT_SUPPORTED);
                    continue;
                }
                if !config.frontend.scp.service_enabled(DimseService::CGet) {
                    let rsp = build_cget_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id, STATUS_SOP_CLASS_NOT_SUPPORTED, 0, 0, 0, 0,
                    );
                    refuse_disabled_service(&mut assoc, ctx_id, DimseService::CGet, rsp, &meter);
                    assoc_meter.record(&meter, OpKind::CGet, STATUS_SOP_CLASS_NOT_SUPPORTED);
                    continue;
                }
                guard.set_op(ScpOp::CGet);
                let (peer_addr, peer_aet) = guard.peer_info();
                let status = match handle_cget(
                    &mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, backend,
                    guard.gateway_state(), &peer_aet, &peer_addr, token.as_deref(), &meter,
                    parties.as_ref().map(|p| p.outbound(None)),
                ).await {
                    Ok(status) => status,
                    Err(e) => {
                        error!(error = %e, "C-GET processing error");
                        let rsp = crate::dimse::build_cget_rsp_command_with(
                            &cmd.affected_sop_class, cmd.message_id,
                            STATUS_FAILURE_CANNOT_UNDERSTAND, [0; 4], false, Some(&e.to_string()),
                        );
                        let _ = tokio::task::block_in_place(|| meter.delivery(|| send_command(&mut assoc, ctx_id, rsp)));
                        STATUS_FAILURE_CANNOT_UNDERSTAND
                    }
                };
                guard.set_op(ScpOp::Idle);
                assoc_meter.record(&meter, OpKind::CGet, status);
            }
            AssocMessage::CMove { cmd, id_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       destination = %cmd.move_destination, ctx_id, ts = %ts_uid, "C-MOVE-RQ received");
                if !is_supported_qr_model(&cmd.affected_sop_class) {
                    let rsp = build_cmove_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id, STATUS_SOP_CLASS_NOT_SUPPORTED, 0, 0, 0, 0,
                    );
                    refuse_unsupported_model(&mut assoc, ctx_id, &cmd.affected_sop_class, rsp, &meter);
                    assoc_meter.record(&meter, OpKind::CMove, STATUS_SOP_CLASS_NOT_SUPPORTED);
                    continue;
                }
                if !config.frontend.scp.service_enabled(DimseService::CMove) {
                    let rsp = build_cmove_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id, STATUS_SOP_CLASS_NOT_SUPPORTED, 0, 0, 0, 0,
                    );
                    refuse_disabled_service(&mut assoc, ctx_id, DimseService::CMove, rsp, &meter);
                    assoc_meter.record(&meter, OpKind::CMove, STATUS_SOP_CLASS_NOT_SUPPORTED);
                    continue;
                }
                guard.set_op(ScpOp::CMove);
                let status = match handle_cmove(
                    &mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, backend, config, &peer_ip,
                    guard.gateway_state(), token.as_deref(), &meter, parties.as_ref(),
                ).await {
                    Ok(status) => status,
                    Err(e) => {
                        error!(error = %e, "C-MOVE processing error");
                        let rsp = build_cmove_rsp_command(
                            &cmd.affected_sop_class, cmd.message_id,
                            STATUS_FAILURE_CANNOT_UNDERSTAND, 0, 0, 0, 0,
                        );
                        let _ = tokio::task::block_in_place(|| meter.delivery(|| send_command(&mut assoc, ctx_id, rsp)));
                        STATUS_FAILURE_CANNOT_UNDERSTAND
                    }
                };
                guard.set_op(ScpOp::Idle);
                assoc_meter.record(&meter, OpKind::CMove, status);
            }
            AssocMessage::CEcho { cmd, ctx_id } => {
                debug!(msg_id = cmd.message_id, "C-ECHO-RQ received");
                if !config.frontend.scp.service_enabled(DimseService::CEcho) {
                    let rsp = build_cecho_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id, STATUS_SOP_CLASS_NOT_SUPPORTED,
                    );
                    refuse_disabled_service(&mut assoc, ctx_id, DimseService::CEcho, rsp, &meter);
                    assoc_meter.record(&meter, OpKind::CEcho, STATUS_SOP_CLASS_NOT_SUPPORTED);
                    continue;
                }
                guard.set_op(ScpOp::CEcho);
                let status = match handle_cecho(&mut assoc, &cmd, ctx_id, backend, &meter).await {
                    Ok(status) => status,
                    Err(e) => {
                        error!(error = %e, "C-ECHO processing error");
                        STATUS_FAILURE_CANNOT_UNDERSTAND
                    }
                };
                guard.set_op(ScpOp::Idle);
                assoc_meter.record(&meter, OpKind::CEcho, status);
            }
            AssocMessage::CStore { cmd, data_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       ctx_id, ts = %ts_uid, "C-STORE-RQ received");
                // Reached with C-STORE off when C-GET keeps the storage
                // classes negotiable, or under accept_unknown_sop_classes.
                if !config.frontend.scp.service_enabled(DimseService::CStore) {
                    let rsp = build_cstore_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id, STATUS_SOP_CLASS_NOT_SUPPORTED,
                        &cmd.affected_sop_instance,
                    );
                    refuse_disabled_service(&mut assoc, ctx_id, DimseService::CStore, rsp, &meter);
                    assoc_meter.record(&meter, OpKind::CStore, STATUS_SOP_CLASS_NOT_SUPPORTED);
                    continue;
                }
                guard.set_op(ScpOp::CStore);
                // Bytes: the clone below shares the buffer with the backend
                // store — no copy of the instance payload.
                let data_bytes = bytes::Bytes::from(data_bytes);
                let pipe_ctx = ObserveCtx { assoc_id: guard.id, calling_aet: &calling_aet, token: token.as_deref() };
                let as_instance = |bytes: &bytes::Bytes| InstanceData {
                    sop_class_uid: cmd.affected_sop_class.clone(),
                    sop_instance_uid: cmd.affected_sop_instance.clone(),
                    transfer_syntax: ts_uid.clone(),
                    payload: bytes.clone().into(),
                };
                // A pipeline's on_receive may change what is forwarded; a
                // script error fails this C-STORE.
                let received = match &pipeline {
                    Some(p) if p.has_on_receive() => tokio::task::block_in_place(|| meter.script(|| {
                        p.receive(&as_instance(&data_bytes), &pipe_ctx)?
                            .map(|changed| changed.payload.bytes().map_err(anyhow::Error::from))
                            .transpose()
                    })),
                    _ => Ok(None),
                };
                let reached_backend = received.is_ok();
                let rewritten = matches!(received, Ok(Some(_)));
                let (data_bytes, store_result) = match received {
                    Ok(changed) => {
                        let data_bytes = changed.unwrap_or(data_bytes);
                        let result = meter.backend(
                            handle_cstore(&cmd, data_bytes.clone(), &ts_uid, backend, token.as_deref()),
                        ).await;
                        (data_bytes, result)
                    }
                    Err(e) => (data_bytes, Err(anyhow!("pipeline on_receive: {e}"))),
                };
                let size = data_bytes.len() as u64;
                guard.set_op(ScpOp::Idle);
                let status = match &store_result {
                    Ok(_) => STATUS_SUCCESS,
                    Err(e) => {
                        error!(error = %e, "C-STORE processing error");
                        STATUS_FAILURE_CANNOT_UNDERSTAND
                    }
                };
                // Send C-STORE-RSP before any recording work so the peer is not blocked.
                let rsp = build_cstore_rsp_command(
                    &cmd.affected_sop_class, cmd.message_id, status, &cmd.affected_sop_instance,
                );
                if let Err(e) = tokio::task::block_in_place(|| meter.delivery(|| send_command(&mut assoc, ctx_id, rsp))) {
                    error!(error = %e, "Failed to send C-STORE-RSP");
                }
                if store_result.is_ok() {
                    meter.instance(&cmd.affected_sop_class, &cmd.affected_sop_instance);
                    meter.bytes(size);
                }
                // The response is out: on_stored never delays this one, but
                // it holds up the next request, so it counts as the
                // operation's script time.
                if let (Some(p), Ok(_)) = (&pipeline, &store_result)
                    && p.has_on_stored()
                {
                    tokio::task::block_in_place(|| meter.script(|| p.stored(&as_instance(&data_bytes), &pipe_ctx)));
                }
                assoc_meter.record(&meter, OpKind::CStore, status);
                // Off the loop, like the transfer log below: reading the
                // patient and study out of the dataset waits for no one.
                if let Some(audit) = transfer_audit.clone() {
                    let (data, ts, class, ok) =
                        (data_bytes.clone(), ts_uid.clone(), cmd.affected_sop_class.clone(), store_result.is_ok());
                    let rewrite = pipeline_audit.clone().filter(|_| rewritten);
                    tokio::spawn(async move {
                        let ids = audit_ids(&data, &ts);
                        audit.add(&ids, &class, Some(ok), reached_backend.then_some(ok));
                        if let Some(rewrite) = rewrite.filter(|_| !ids.study_uid.is_empty()) {
                            rewrite.add(&ids.study_uid, &class, ids.patient.as_ref(), ids.accession.as_deref(), true);
                        }
                    });
                }
                // Fire-and-forget: record transfer after response is sent.
                // UID extraction happens inside the task (it owns data_bytes)
                // so the association loop can receive the next message at once.
                if let Ok(stored) = store_result {
                    let bs = Arc::clone(guard.gateway_state());
                    let (peer_addr, peer_aet) = guard.peer_info();
                    let sop_instance_uid = cmd.affected_sop_instance.clone();
                    let sop_class_uid    = cmd.affected_sop_class.clone();
                    tokio::spawn(async move {
                        let (final_study, final_series) = extract_transfer_uids(&data_bytes, &ts_uid);
                        // A dropped duplicate changed nothing: no change-feed
                        // entry, no subscription notification.
                        if stored == Stored::New {
                            bs.emit_subscription_event(SubscriptionEvent {
                                study_uid:  final_study.clone(),
                                series_uid: final_series.clone(),
                                sop_uid:    sop_instance_uid.clone(),
                                patient_update: false,
                            });
                        }
                        bs.push_incoming(TransferEntry {
                            seq: 0, // numbered on push
                            sop_instance_uid,
                            sop_class_uid,
                            study_instance_uid: final_study,
                            series_instance_uid: final_series,
                            peer_aet,
                            peer_addr,
                            incoming: true,
                            protocol: TransferProtocol::Dimse,
                            time: std::time::SystemTime::now(),
                        });
                    });
                }
            }
            AssocMessage::Release => {
                info!(peer = %peer, "Association released");
                assoc_meter.set_outcome(AssocOutcome::Released);
                admission.release();
                if let Err(e) = tokio::task::block_in_place(|| {
                    assoc.send(&Pdu::ReleaseRP).map_err(|e| anyhow!("Release response failed: {}", e))
                }) {
                    warn!(error = %e, "Could not send A-RELEASE-RP (peer likely closed connection first)");
                }
                break;
            }
            AssocMessage::Abort => {
                warn!(peer = %peer, "Association aborted by peer");
                assoc_meter.set_outcome(AssocOutcome::PeerAborted);
                break;
            }
            AssocMessage::Unknown(C_CANCEL_RQ) => {
                // Arrived after the operation it cancels had already finished;
                // PS3.7 has the SCP ignore it.
                debug!(peer = %peer, "C-CANCEL-RQ for no pending operation; ignoring");
            }
            AssocMessage::Unknown(field) => {
                // DIMSE-N (MPPS, Storage Commitment, …) and anything else the
                // gateway does not implement. Silence would leave the peer
                // blocked until its read timeout; an abort is immediate.
                warn!(peer = %peer, command_field = %format!("{field:04X}H"),
                      "Unsupported DIMSE command; aborting association");
                assoc_meter.set_outcome(AssocOutcome::Aborted);
                let _ = tokio::task::block_in_place(|| assoc.abort());
                break;
            }
        }
    }

    if let Some(audit) = &transfer_audit {
        audit.complete();
    }
    if let Some(audit) = &pipeline_audit {
        audit.mark_complete();
    }
    Ok(())
}

/// Log what negotiation accepted and refused, and record each refusal for the
/// SOP Classes tab.
///
/// The log cannot name the transfer syntaxes the peer proposed for a refused
/// context: dicom-ul's negotiated contexts keep only the result, and a
/// refused one carries the placeholder `1.2.840.10008.1.2`. Naming them would
/// need a dicom-ul change.
fn log_negotiation<S>(
    assoc: &ServerAssociation<S>,
    peer: &str,
    peer_ip: &str,
    config: &Config,
    guard: &ScpAssocGuard,
) where
    S: Read + Write + CloseSocket,
{
    use crate::tui::sop_classes::RefusalReason;
    use dicom_ul::pdu::PresentationContextResultReason as Reason;

    let scp = &config.frontend.scp;
    let calling_ae = assoc.peer_ae_title().trim();
    let contexts = assoc.presentation_contexts();
    let mut any_accepted = false;
    let mut syntax_refused = false;
    for pc in contexts {
        if pc.reason == Reason::Acceptance {
            any_accepted = true;
            if scp.accept_unknown_sop_classes && !is_listed_abstract_syntax(&pc.abstract_syntax, scp) {
                // What promiscuous acceptance let through — the UIDs an
                // operator would pin into `extra_sop_classes`.
                info!(peer = %peer, ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
                      "Accepted unlisted abstract syntax {}", pc.abstract_syntax);
            } else {
                debug!(ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
                       transfer_syntax = %pc.transfer_syntax, "Presentation context accepted");
            }
            continue;
        }
        let reason = match pc.reason {
            Reason::AbstractSyntaxNotSupported => Some(RefusalReason::AbstractSyntaxNotSupported),
            Reason::TransferSyntaxesNotSupported => {
                syntax_refused = true;
                Some(RefusalReason::TransferSyntaxesNotSupported)
            }
            _ => None,
        };
        if let Some(reason) = reason {
            guard.gateway_state().sop_classes.record_refused(calling_ae, peer_ip, &pc.abstract_syntax, reason);
        }
        let reason_label = match pc.reason {
            Reason::AbstractSyntaxNotSupported => "abstract_syntax_not_supported",
            Reason::TransferSyntaxesNotSupported => "transfer_syntaxes_not_supported",
            Reason::UserRejection => "user_rejection",
            Reason::NoReason => "no_reason",
            Reason::Acceptance => unreachable!(),
        };
        info!(peer = %peer, calling_ae, ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
              reason = reason_label, "Presentation context rejected");
    }

    if !any_accepted {
        let accepts = syntax_refused.then(|| {
            accepted_transfer_syntaxes(scp).iter().map(|ts| transfer_syntax_name(ts)).collect::<Vec<_>>().join(", ")
        });
        match accepts {
            Some(accepts) => warn!(
                peer = %peer, calling_ae, proposed = contexts.len(),
                "No presentation context accepted; the SCP accepts {accepts} \
                 (see [frontend.scp] compressed_transfer_syntaxes)"
            ),
            None => warn!(peer = %peer, calling_ae, proposed = contexts.len(),
                          "No presentation context accepted"),
        }
    }
}

/// A transfer syntax's name for the log, or its UID when it has none here.
fn transfer_syntax_name(uid: &str) -> String {
    match uid {
        EXPLICIT_VR_LE => "Explicit VR LE".to_string(),
        IMPLICIT_VR_LE => "Implicit VR LE".to_string(),
        RLE_LOSSLESS => "RLE Lossless".to_string(),
        other => other.to_string(),
    }
}

/// The transfer syntaxes the SCP accepts: the native two, then the
/// configured compressed ones.
fn accepted_transfer_syntaxes(scp: &ScpConfig) -> Vec<&str> {
    let mut uids = vec![EXPLICIT_VR_LE, IMPLICIT_VR_LE];
    uids.extend(scp.compressed_transfer_syntaxes.iter().map(|s| s.trim()));
    uids
}

/// The abstract syntaxes the SCP accepts: those of its enabled services.
///
/// The storage classes serve C-GET as well as C-STORE — a C-GET's
/// sub-operations travel on them — so they stay while either is enabled.
fn accepted_abstract_syntaxes(scp: &ScpConfig) -> Vec<&str> {
    let on = |service| scp.service_enabled(service);
    let mut uids = Vec::new();
    if on(DimseService::CEcho) {
        uids.push(VERIFICATION_SOP_CLASS);
    }
    if on(DimseService::CFind) {
        uids.extend([STUDY_ROOT_FIND, PATIENT_ROOT_FIND]);
    }
    if on(DimseService::CGet) {
        uids.extend([STUDY_ROOT_GET, PATIENT_ROOT_GET]);
    }
    if on(DimseService::CMove) {
        uids.extend([STUDY_ROOT_MOVE, PATIENT_ROOT_MOVE]);
    }
    if on(DimseService::CStore) || on(DimseService::CGet) {
        uids.extend(STORAGE_SOP_CLASSES.iter().copied());
        uids.extend(scp.extra_sop_classes.iter().map(|s| s.trim()));
    }
    uids
}

/// Whether `uid` is on the SCP's own list — the built-in abstract syntaxes plus
/// `extra_sop_classes` — rather than accepted only by `accept_unknown_sop_classes`.
fn is_listed_abstract_syntax(uid: &str, scp: &ScpConfig) -> bool {
    uid == VERIFICATION_SOP_CLASS
        || is_supported_qr_model(uid)
        || STORAGE_SOP_CLASSES.contains(&uid)
        || scp.extra_sop_classes.iter().any(|s| s.trim() == uid)
}

/// Answer a request for a service switched off in `disabled_services` with
/// 0122H, as an SCP that does not implement it would.
fn refuse_disabled_service<S>(
    assoc: &mut ServerAssociation<S>,
    ctx_id: u8,
    service: DimseService,
    rsp: Vec<u8>,
    meter: &OpMeter,
) where
    S: Read + Write + CloseSocket + Send + 'static,
    ServerAssociation<S>: SyncAssociation<S>,
{
    info!(service = service.label(), "Request for a disabled service; refusing with 0122H");
    if let Err(e) = tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, rsp))) {
        warn!(error = %e, "Failed to send SOP-class-not-supported response");
    }
}

/// Answer a C-FIND/C-GET/C-MOVE on an information model the SCP does not
/// implement (e.g. Modality Worklist) with the prepared 0122H response.
fn refuse_unsupported_model<S>(
    assoc: &mut ServerAssociation<S>,
    ctx_id: u8,
    sop_class: &str,
    rsp: Vec<u8>,
    meter: &OpMeter,
) where
    S: Read + Write + CloseSocket + Send + 'static,
    ServerAssociation<S>: SyncAssociation<S>,
{
    warn!(sop_class, "Query/Retrieve request on an unsupported information model; refusing");
    if let Err(e) = tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, rsp))) {
        warn!(error = %e, "Failed to send SOP-class-not-supported response");
    }
}

// ── Connection rejection ──────────────────────────────────────────────────────

/// Whether `err` was caused by the socket read timeout expiring.
///
/// A read timeout surfaces as `TimedOut` on Windows and `WouldBlock` on Unix;
/// both mean "no inbound data within the idle window", not a protocol fault.
/// dicom-ul wraps the `io::Error` in its snafu error types, so walk the chain.
fn is_idle_timeout(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| {
                matches!(
                    io_err.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                )
            })
    })
}

/// Turn a connection away at the association limit. The meter is recorded
/// once the A-ASSOCIATE-RJ is out, so these show up in the Performance tab
/// rather than only in the log.
pub fn reject_connection(mut socket: TcpStream, mut assoc_meter: AssocMeter) {
    assoc_meter.set_outcome(AssocOutcome::LimitReached);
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

#[cfg(test)]
mod tests {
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

    fn test_backend(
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

    pub(super) fn scu_cfg(port: u16) -> DimseClientConfig {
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
            assoc.release().unwrap();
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
            assoc.release().unwrap();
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
            assoc.release().unwrap();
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
            assoc.release().unwrap();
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
            assoc.release().unwrap();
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
            assoc.release().unwrap();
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
            assoc.release().unwrap();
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
            assoc.release().unwrap();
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
            assoc.release().unwrap();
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
            assoc.release().unwrap();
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

    // ── Plan 49: rejected contexts visible; RLE Lossless opt-in ─────────────────

    const SEG_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.66.4";
    const RLE: &str = "1.2.840.10008.1.2.5";
    const EXPLICIT: &str = "1.2.840.10008.1.2.1";

    /// The default: RLE accepted.
    fn config_with_rle() -> Config {
        test_config()
    }

    /// `compressed_transfer_syntaxes = []`: native syntaxes only.
    fn config_native_only() -> Config {
        let mut cfg = test_config();
        cfg.frontend.scp.compressed_transfer_syntaxes.clear();
        cfg
    }

    /// Propose `contexts` next to Verification and report, per proposed
    /// class, the result and the accepted transfer syntax. Also returns the
    /// gateway, for what it recorded.
    async fn negotiate(
        cfg: Config,
        contexts: Vec<(&'static str, Vec<&'static str>)>,
    ) -> (Vec<(String, dicom_ul::pdu::PresentationContextResultReason, String)>, Arc<GatewayState>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let scu = std::thread::spawn(move || {
            let mut opts = ClientAssociationOptions::new()
                .calling_ae_title("TEST-SCU")
                .called_ae_title("GATEWAY")
                .with_presentation_context(VERIFICATION_SOP_CLASS, vec![IMPLICIT_VR_LE]);
            for (class, syntaxes) in contexts {
                opts = opts.with_presentation_context(class, syntaxes);
            }
            let assoc = opts.establish(format!("127.0.0.1:{port}")).unwrap();
            let result = assoc.presentation_contexts().iter()
                .filter(|pc| pc.abstract_syntax != VERIFICATION_SOP_CLASS)
                .map(|pc| (pc.abstract_syntax.clone(), pc.reason.clone(), pc.transfer_syntax.trim_end_matches('\0').to_string()))
                .collect();
            let _ = assoc.release();
            result
        });
        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
        let (backend, _) = test_backend(true, vec![], false, vec![]);
        let gateway = test_gateway();
        let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
        handle_connection(stream, &cfg, &backend, None, &PipelineRegistry::default(), guard, Admission::default())
            .await.unwrap();
        (scu.join().unwrap(), gateway)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_rle_only_proposal_is_refused_when_turned_off_and_recorded_with_its_reason() {
        use crate::tui::sop_classes::RefusalReason;
        use dicom_ul::pdu::PresentationContextResultReason as Reason;

        let (result, gateway) = negotiate(
            config_native_only(),
            vec![(SEG_STORAGE, vec![RLE]), (PRIVATE_STORAGE, vec![IMPLICIT_VR_LE])],
        ).await;
        // The requester's view holds no accepted context for either.
        assert!(!result.iter().any(|(_, reason, _)| *reason == Reason::Acceptance), "{result:?}");

        let refused = gateway.sop_classes.refused();
        let recorded = |class: &str| refused.iter().find(|r| r.sop_class_uid == class).map(|r| r.reason);
        assert_eq!(recorded(SEG_STORAGE), Some(RefusalReason::TransferSyntaxesNotSupported));
        assert_eq!(recorded(PRIVATE_STORAGE), Some(RefusalReason::AbstractSyntaxNotSupported));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rle_is_accepted_by_default_in_the_requestors_order() {
        use dicom_ul::pdu::PresentationContextResultReason as Reason;

        let (result, gateway) = negotiate(
            config_with_rle(),
            vec![(SEG_STORAGE, vec![RLE]), (CT_STORAGE, vec![RLE, EXPLICIT]), (MR_STORAGE, vec![EXPLICIT, RLE])],
        ).await;
        let accepted = |class: &str| {
            let (_, reason, ts) = result.iter().find(|(c, ..)| c == class).unwrap();
            assert_eq!(*reason, Reason::Acceptance, "{class}");
            ts.clone()
        };
        assert_eq!(accepted(SEG_STORAGE), RLE);
        assert_eq!(accepted(CT_STORAGE), RLE, "the requestor's first choice");
        assert_eq!(accepted(MR_STORAGE), EXPLICIT, "the requestor's first choice");
        assert!(gateway.sop_classes.refused().is_empty());
    }

    #[test]
    fn the_accepted_transfer_syntaxes_add_the_configured_ones() {
        assert_eq!(super::accepted_transfer_syntaxes(&test_config().frontend.scp), [EXPLICIT, IMPLICIT_VR_LE, RLE]);
        assert_eq!(super::accepted_transfer_syntaxes(&config_native_only().frontend.scp), [EXPLICIT, IMPLICIT_VR_LE]);
    }

    /// A 3 × 5 binary SEG with three frames — frames 2 and 3 start mid-byte
    /// in native packing — as native bit-packed pixel data and as an RLE
    /// dataset.
    fn binary_seg() -> (Vec<u8>, Vec<u8>) {
        use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
        use crate::dimse::scp::pdu::{encode_dataset, transcode_dataset};

        let (rows, columns, frames) = (3u16, 5u16, 3usize);
        let bits = frames * (rows * columns) as usize;
        let mut native = vec![0u8; bits.div_ceil(8)];
        for i in (0..bits).filter(|i| i % 3 == 0 || i % 7 == 1) {
            native[i / 8] |= 1 << (i % 8);
        }
        let mut obj = InMemDicomObject::new_empty();
        for (tag, value) in [
            (Tag(0x0008, 0x0016), SEG_STORAGE),
            (Tag(0x0008, 0x0018), "1.2.3.4.49"),
            (Tag(0x0020, 0x000D), "1.2.3"),
            (Tag(0x0020, 0x000E), "1.2.3.4"),
        ] {
            obj.put(DataElement::new(tag, VR::UI, PrimitiveValue::from(value)));
        }
        for (tag, value) in [
            (Tag(0x0028, 0x0002), 1u16), (Tag(0x0028, 0x0010), rows), (Tag(0x0028, 0x0011), columns),
            (Tag(0x0028, 0x0100), 1), (Tag(0x0028, 0x0101), 1), (Tag(0x0028, 0x0102), 0),
        ] {
            obj.put(DataElement::new(tag, VR::US, PrimitiveValue::from(value)));
        }
        obj.put(DataElement::new(Tag(0x0028, 0x0004), VR::CS, PrimitiveValue::from("MONOCHROME2")));
        obj.put(DataElement::new(Tag(0x0028, 0x0008), VR::IS, PrimitiveValue::from(frames.to_string())));
        let mut padded = native.clone();
        if padded.len() % 2 == 1 {
            padded.push(0);
        }
        obj.put(DataElement::new(Tag(0x7FE0, 0x0010), VR::OB, PrimitiveValue::from(padded)));
        let explicit = encode_dataset(&obj, EXPLICIT).unwrap();
        let rle = transcode_dataset(explicit.into(), EXPLICIT, RLE).unwrap().to_vec();
        (native, rle)
    }

    /// C-GET study 1.2.3 proposing SEG with `syntaxes`; the instances received.
    fn cget_seg(port: u16, syntaxes: Vec<&'static str>) -> Vec<(String, Vec<u8>)> {
        let mut assoc = ClientAssociationOptions::new()
            .calling_ae_title("TEST-SCU")
            .called_ae_title("GATEWAY")
            .with_presentation_context(STUDY_ROOT_GET, vec![IMPLICIT_VR_LE])
            .with_presentation_context(SEG_STORAGE, syntaxes)
            .with_role_selection(SEG_STORAGE, false, true)
            .establish(format!("127.0.0.1:{port}"))
            .unwrap();
        let pc_id = find_study_root_get_pc(&assoc).unwrap();
        let mut received = Vec::new();
        let outcome = execute_cget_with(&mut assoc, pc_id, 1, cget_study_identifier(), &mut |result| {
            received.push((result.transfer_syntax_uid.trim_end_matches('\0').to_string(), result.dataset_bytes));
            true
        }).unwrap();
        assert_eq!((outcome.status, outcome.failed), (0x0000, 0), "{outcome:?}");
        let _ = assoc.release();
        received
    }

    /// The reported issue end to end: an RLE-only C-STORE of a binary SEG is
    /// stored as received, then retrieved as RLE unchanged, or decoded
    /// bit-exact for a requester that takes only native syntaxes.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_rle_binary_seg_is_stored_and_retrieved_rle_or_native() {
        use crate::dimse::scp::pdu::decode_dataset;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let store = tokio::task::spawn_blocking(move || crate::archive::ArchiveStore::open(path))
            .await.unwrap().unwrap();
        let backend = Backend::LocalArchive(Arc::new(store));
        let cfg = config_with_rle();
        let (native, rle) = binary_seg();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = rle.clone();
        let scu = std::thread::spawn(move || {
            let mut assoc = ClientAssociationOptions::new()
                .calling_ae_title("TEST-SCU")
                .called_ae_title("GATEWAY")
                .with_presentation_context(SEG_STORAGE, vec![RLE])
                .establish(format!("127.0.0.1:{port}"))
                .unwrap();
            let pc_id = find_pc_for_abstract_syntax(&assoc, SEG_STORAGE).expect("RLE context accepted");
            execute_cstore(&mut assoc, pc_id, SEG_STORAGE, "1.2.3.4.49", sent.into(), 1, None).unwrap();
            assoc.release().unwrap();
        });
        serve_one(listener, &cfg, &backend).await;
        scu.join().unwrap();

        // RLE requested: the stored bytes, untouched.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let scu = std::thread::spawn(move || cget_seg(port, vec![RLE, EXPLICIT]));
        serve_one(listener, &cfg, &backend).await;
        let received = scu.join().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].0, RLE);
        assert_eq!(received[0].1, rle, "stored and served as received");

        // Native only: decoded, the three frames joined at the bit level.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let scu = std::thread::spawn(move || cget_seg(port, vec![IMPLICIT_VR_LE]));
        serve_one(listener, &cfg, &backend).await;
        let received = scu.join().unwrap();
        assert_eq!(received[0].0, IMPLICIT_VR_LE);
        let obj = decode_dataset(&received[0].1, IMPLICIT_VR_LE).unwrap();
        let mut pixels = obj.element(dicom_core::Tag(0x7FE0, 0x0010)).unwrap().to_bytes().unwrap().into_owned();
        if native.len() % 2 == 1 {
            assert_eq!(pixels.pop(), Some(0));
        }
        assert_eq!(pixels, native);
    }

    /// Phase 4: a requester preferring RLE gets a natively stored instance
    /// RLE-encoded rather than a failed sub-operation.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_native_instance_is_rle_encoded_for_a_requester_preferring_rle() {
        use crate::dimse::scp::pdu::{decode_dataset, transcode_dataset};

        let (native, rle) = binary_seg();
        let explicit = transcode_dataset(rle.into(), RLE, EXPLICIT).unwrap();
        let (backend, _) = test_backend(true, vec![], false, vec![InstanceData {
            sop_class_uid: SEG_STORAGE.to_string(),
            sop_instance_uid: "1.2.3.4.49".to_string(),
            transfer_syntax: EXPLICIT.to_string(),
            payload: explicit.into(),
        }]);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let scu = std::thread::spawn(move || cget_seg(port, vec![RLE, EXPLICIT]));
        serve_one(listener, &config_with_rle(), &backend).await;
        let received = scu.join().unwrap();
        assert_eq!(received[0].0, RLE);
        let back = transcode_dataset(received[0].1.clone().into(), RLE, EXPLICIT).unwrap();
        let obj = decode_dataset(&back, EXPLICIT).unwrap();
        let mut pixels = obj.element(dicom_core::Tag(0x7FE0, 0x0010)).unwrap().to_bytes().unwrap().into_owned();
        if native.len() % 2 == 1 {
            pixels.pop();
        }
        assert_eq!(pixels, native);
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
}

#[cfg(test)]
mod presented_identity_tests {
    use std::net::TcpListener;

    use dicom_ul::association::server::ServerAssociationOptions;

    use crate::dimse::auth::GatewayAccessControl;
    use crate::dimse::scu::client::establish_association_echo;
    use crate::dimse::VERIFICATION_SOP_CLASS;

    // The established association's `user_variables()` are the gateway's own
    // A-ASSOCIATE-AC items, so a token read from there was always `None`.
    #[test]
    fn a_presented_jwt_is_available_after_establishment() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let scu = std::thread::spawn(move || {
            let assoc =
                establish_association_echo(&super::tests::scu_cfg(port), Some("aaa.bbb.ccc")).unwrap();
            let _ = assoc.release();
        });

        let (socket, _) = listener.accept().unwrap();
        let access = GatewayAccessControl::new(None);
        let presented = access.presented_identity();
        let assoc = ServerAssociationOptions::new()
            .ae_access_control(access)
            .with_abstract_syntax(VERIFICATION_SOP_CLASS)
            .establish(socket)
            .unwrap();

        assert_eq!(presented.jwt().as_deref(), Some("aaa.bbb.ccc"));
        let details = super::association_details(&assoc, false, &presented);
        assert_eq!(details.user_identity, Some("JWT"));
        drop(assoc);
        let _ = scu.join();
    }

    /// Try one association calling as `TEST-SCU` with a token issued to
    /// `token_for`; whether the gateway accepted it.
    fn associate(token_for: &str, bind_identity: bool) -> (bool, Option<String>) {
        let (accepted, subject, _) = associate_recording(token_for, bind_identity);
        (accepted, subject)
    }

    /// [`associate`], plus the refusal the access check recorded for the
    /// audit trail.
    fn associate_recording(token_for: &str, bind_identity: bool) -> (bool, Option<String>, Option<(String, String)>) {
        use crate::config::{AuthConfig, ClientAuthConfig};
        let key = crate::auth::generate_secret_key();
        let token = crate::auth::generate_token(&key, token_for, None).unwrap();
        let auth = AuthConfig {
            secret_key: key,
            clients: vec![ClientAuthConfig {
                ae_title: token_for.to_string(),
                token_hash: crate::auth::hash_token(&token),
                ..Default::default()
            }],
            bind_identity,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let scu = std::thread::spawn(move || {
            if let Ok(assoc) = establish_association_echo(&super::tests::scu_cfg(port), Some(&token)) {
                let _ = assoc.release();
            }
        });
        let (socket, _) = listener.accept().unwrap();
        let access = GatewayAccessControl::new(Some(std::sync::Arc::new(auth)));
        let presented = access.presented_identity();
        let accepted = ServerAssociationOptions::new()
            .ae_access_control(access)
            .with_abstract_syntax(VERIFICATION_SOP_CLASS)
            .establish(socket)
            .is_ok();
        let _ = scu.join();
        (accepted, presented.subject(), presented.refusal())
    }

    #[test]
    fn a_refused_association_says_why_for_the_audit_trail() {
        let (accepted, _, refusal) = associate_recording("CT1", true);
        assert!(!accepted);
        let (calling, reason) = refusal.expect("refusal recorded");
        assert_eq!(calling, "TEST-SCU");
        assert!(reason.contains("not the one the token was issued for"), "{reason}");
        assert_eq!(associate_recording("TEST-SCU", true).2, None, "an accepted association records none");
    }

    #[test]
    fn a_token_opens_associations_only_for_its_own_ae_title() {
        assert_eq!(associate("TEST-SCU", true), (true, Some("TEST-SCU".to_string())));
        assert_eq!(associate("CT1", true), (false, None), "TEST-SCU calling with CT1's token");
    }

    #[test]
    fn without_binding_any_registered_token_is_accepted() {
        assert_eq!(associate("CT1", false), (true, Some("CT1".to_string())));
    }
}

/// Plan 33: an association to a pipeline's AE title runs through its script,
/// one to any other AE title does not.
#[cfg(test)]
mod pipeline_tests {
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_object::InMemDicomObject;
    use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;

    use super::{handle_connection, Admission};
    use crate::backend::{Backend, InstanceData};
    use crate::config::{Config, PipelineConfig};
    use crate::dimse::scu::client::establish_association_cstore;
    use crate::dimse::scu::cstore::{execute_cstore, find_pc_for_abstract_syntax};
    use crate::dimse::IMPLICIT_VR_LE;
    use crate::pipeline::PipelineRegistry;

    const CT: &str = "1.2.840.10008.5.1.4.1.1.2";
    const SC: &str = "1.2.840.10008.5.1.4.1.1.7";

    /// Suffix the series description, and per association and per patient
    /// (after 1 s of quiet) emit a secondary capture.
    const SCRIPT: &str = r#"
        fn on_receive(ctx, ds) {
            ds.set("SeriesDescription", ds.get("SeriesDescription") + " [GW]");
            ds
        }
        fn on_stored(ctx, ds) {
            ctx.assoc_push("seen", ds.sop_instance_uid);
            ctx.collect(ds.get("PatientID"), ds.sop_instance_uid, 1);
        }
        fn summary(uid, text) {
            let ds = new_dataset();
            ds.set("SOPClassUID", "1.2.840.10008.5.1.4.1.1.7");
            ds.set("SOPInstanceUID", uid);
            ds.set("StudyInstanceUID", "1.2.3");
            ds.set("SeriesDescription", text);
            ds
        }
        fn on_association_closed(ctx) {
            ctx.emit(summary("1.2.3.90", `association: ${ctx.assoc_items("seen").len()}`));
        }
        fn on_settled(ctx, key, items) {
            ctx.emit(summary("1.2.3.91", `settled ${key}: ${items.len()}`));
        }
    "#;

    fn ct() -> Vec<u8> {
        let mut obj = InMemDicomObject::new_empty();
        for (tag, value) in [
            (Tag(0x0008, 0x0016), CT),
            (Tag(0x0008, 0x0018), "1.2.3.10"),
            (Tag(0x0010, 0x0020), "P1"),
            (Tag(0x0020, 0x000D), "1.2.3"),
            (Tag(0x0020, 0x000E), "1.2.3.4"),
            (Tag(0x0008, 0x103E), "CHEST"),
        ] {
            let vr = if tag.group() == 0x0010 || tag.element() == 0x103E { VR::LO } else { VR::UI };
            obj.put(DataElement::new(tag, vr, PrimitiveValue::from(value)));
        }
        let mut bytes = Vec::new();
        obj.write_dataset_with_ts(&mut bytes, &IMPLICIT_VR_LITTLE_ENDIAN.erased()).unwrap();
        bytes
    }

    fn series_description(instance: &InstanceData) -> String {
        let bytes = instance.payload.bytes().unwrap();
        let obj = InMemDicomObject::read_dataset_with_ts(&bytes[..], &IMPLICIT_VR_LITTLE_ENDIAN.erased())
            .or_else(|_| InMemDicomObject::read_dataset_with_ts(
                &bytes[..], &dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN.erased()))
            .unwrap();
        obj.element(Tag(0x0008, 0x103E)).unwrap().to_str().unwrap().trim().to_string()
    }

    /// Send one CT to `called_aet`; what reached the backend 2 s later.
    async fn send_to(called_aet: &'static str) -> Vec<InstanceData> {
        send_audited_to(called_aet, None).await
    }

    /// [`send_to`], recording audit events into `audit` when given.
    async fn send_audited_to(called_aet: &'static str, audit: Option<crate::audit::AuditSink>) -> Vec<InstanceData> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hooks.rhai"), SCRIPT).unwrap();
        let mut cfg: Config = toml::from_str("").unwrap();
        cfg.frontend.scp.pipelines = vec![PipelineConfig {
            ae_title: "SCRIPTED".to_string(),
            script: dir.path().join("hooks.rhai"),
            files: None,
            params: Default::default(),
        }];

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let scu = std::thread::spawn(move || {
            let mut scu = super::tests::scu_cfg(port);
            scu.called_ae_title = called_aet.to_string();
            let pairs = [(CT.to_string(), IMPLICIT_VR_LE.to_string())];
            let mut assoc = establish_association_cstore(&scu, &pairs, None).unwrap();
            let pc = find_pc_for_abstract_syntax(&assoc, CT).unwrap();
            execute_cstore(&mut assoc, pc, CT, "1.2.3.10", ct().into(), 1, None).unwrap();
            assoc.release().unwrap();
        });

        let store_calls = Arc::new(Mutex::new(Vec::new()));
        let backend = Arc::new(Backend::Test {
            echo_ok: true,
            find_result: Default::default(),
            find_fail: false,
            retrieve_result: Default::default(),
            store_calls: Arc::clone(&store_calls),
            retrieve_stream: Default::default(),
            retrieve_options: Default::default(),
            inventory: None,
        });
        let gateway = crate::pipeline::test_support::gateway();
        if let Some(sink) = audit {
            let gateway_actor = crate::audit::Actor::dicom_node("GATEWAY", None, None);
            gateway.set_audit(Arc::new(crate::audit::context::AuditContext::new(sink, gateway_actor)));
        }
        let pipelines = PipelineRegistry::build(&cfg.frontend.scp, Arc::clone(&backend), Arc::clone(&gateway)).unwrap();
        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
        let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
        handle_connection(stream, &cfg, &backend, None, &pipelines, guard, Admission::default()).await.unwrap();
        scu.join().unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
        store_calls.lock().unwrap().clone()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pipeline_ae_title_runs_the_script_and_the_main_one_does_not() {
        let stored = send_to("SCRIPTED").await;
        let summary: Vec<_> = stored.iter().map(|i| (i.sop_class_uid.as_str(), series_description(i))).collect();
        assert_eq!(summary, [
            (CT, "CHEST [GW]".to_string()),
            (SC, "association: 1".to_string()),
            (SC, "settled P1: 1".to_string()),
        ]);

        let plain = send_to("GATEWAY").await;
        assert_eq!(plain.len(), 1, "forwarded only");
        assert_eq!(series_description(&plain[0]), "CHEST", "unchanged");
    }

    /// What the script rewrote is an update by the pipeline; what it emitted
    /// is created by the pipeline.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pipelines_rewrites_and_new_instances_are_audited() {
        use crate::audit::{AuditEvent, DataAction, EventKind};
        let (sink, mut rx) = crate::audit::AuditSink::channel(64);
        send_audited_to("SCRIPTED", Some(sink)).await;
        let events: Vec<AuditEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let accessed: Vec<(DataAction, String, u32)> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::InstancesAccessed { action, actor, studies, .. } => {
                    Some((*action, actor.user_id.clone(), studies[0].sop_classes.values().sum()))
                }
                _ => None,
            })
            .collect();
        assert!(accessed.contains(&(DataAction::Update, "pipeline SCRIPTED".to_string(), 1)), "{accessed:?}");
        assert!(
            accessed.iter().any(|(action, who, _)| *action == DataAction::Create && who == "pipeline SCRIPTED"),
            "{accessed:?}"
        );
    }
}
