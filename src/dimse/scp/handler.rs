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
//! Per-connection DICOM handler: admission, access control and negotiation. The established
//! association runs in `association.rs`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_ul::{
    association::{
        server::{Negotiation, ServerAssociation, ServerAssociationOptions},
        Association, CloseSocket,
    },
    pdu::{
        writer::write_pdu,
        AssociationRJ, AssociationRJResult, AssociationRJServiceProviderPresentationReason,
        AssociationRJSource, Pdu, RequestorRoles, UserIdentityType,
        UserVariableItem,
    },
};
use tokio::sync::OwnedSemaphorePermit;
use tracing::{info, warn};

use crate::audit::{context::AuditContext, Actor, AlertKind};
use crate::backend::Backend;
use crate::config::{BackendMode, Config, DimseService, ScpConfig};
use crate::dimse::auth::{GatewayAccessControl, PresentedIdentity};
use crate::dimse::{
    EXPLICIT_VR_LE, IMPLICIT_VR_LE,
    PATIENT_ROOT_FIND, PATIENT_ROOT_GET, PATIENT_ROOT_MOVE,
    STORAGE_SOP_CLASSES,
    STUDY_ROOT_FIND, STUDY_ROOT_GET, STUDY_ROOT_MOVE,
    VERIFICATION_SOP_CLASS,
};
use crate::limits::PeerSlot;
use crate::perf::{AssocMeter, AssocOutcome};
use crate::pipeline::PipelineRegistry;
use crate::tui::state::{AssocDetails, NegotiatedContext, RoleSelection};
use crate::tui::ScpAssocGuard;

use super::association::run_association;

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

    pub(super) fn release(&mut self) {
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

    // dicom-ul's TLS sniff (`accept_tls`) loops forever, at a full core, when a
    // plain connection ends before a whole PDU, and the process then ignores
    // SIGTERM (#11). Hand it only a connection that has sent something: one that
    // closes or stays silent past the idle timeout is dropped here.
    let wait = config.frontend.scp.idle_timeout().unwrap_or(Duration::from_secs(300));
    if !tokio::task::block_in_place(|| sends_first_byte(&socket, wait)) {
        info!(peer = %peer, "Connection closed or silent before sending anything; dropped");
        return Ok(());
    }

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
        .with_transfer_syntax(EXPLICIT_VR_LE)
        .with_transfer_syntax(IMPLICIT_VR_LE)
        .max_pdu_length(config.frontend.scp.max_pdu_length);

    for sop in accepted_abstract_syntaxes(&config.frontend.scp) {
        opts = opts.with_abstract_syntax(sop);
    }
    // `false` is dicom-ul's default too; set either way so the policy is
    // visible here. Q/R models and DIMSE commands the gateway does not
    // implement are refused in the receive loop instead.
    opts = opts.promiscuous(config.frontend.scp.accept_unknown_sop_classes);
    // dicom-ul's establish() sets the socket's read and write timeouts to
    // these options, replacing what run.rs set on the socket. Without them an
    // established association whose peer goes silent, or stops reading, is
    // never reclaimed, and a shutdown waiting on it waits for the limit.
    // A write times out only after no progress at all for this
    // long, so a slow transfer that is moving is not cut.
    if let Some(idle) = config.frontend.scp.idle_timeout() {
        opts = opts.read_timeout(idle).write_timeout(idle);
    }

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

/// Whether the peer sends at least one byte within `wait`. Peeks, so nothing is
/// consumed. False when the peer closes first, stays silent, or the socket
/// errors (#11). The socket's previous read timeout is restored.
fn sends_first_byte(socket: &TcpStream, wait: Duration) -> bool {
    let previous = socket.read_timeout().ok().flatten();
    if socket.set_read_timeout(Some(wait)).is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    let sent = matches!(socket.peek(&mut byte), Ok(n) if n > 0);
    let _ = socket.set_read_timeout(previous);
    sent
}

#[cfg(test)]
mod first_byte_tests {
    use super::sends_first_byte;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn a_peer_that_closes_without_sending_is_refused() {
        let (client, server) = pair();
        drop(client);
        assert!(!sends_first_byte(&server, Duration::from_secs(5)));
    }

    #[test]
    fn a_peer_that_sends_is_handed_on_and_nothing_is_consumed() {
        let (mut client, server) = pair();
        client.write_all(&[0x01, 0x00]).unwrap();
        assert!(sends_first_byte(&server, Duration::from_secs(5)));
        let mut buf = [0u8; 2];
        assert_eq!(server.peek(&mut buf).unwrap(), 2, "the peek must not consume the PDU's first bytes");
    }

    #[test]
    fn a_silent_peer_is_refused_after_the_wait_and_the_timeout_is_restored() {
        let (_client, server) = pair();
        server.set_read_timeout(Some(Duration::from_secs(7))).unwrap();
        let started = Instant::now();
        assert!(!sends_first_byte(&server, Duration::from_millis(200)));
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(server.read_timeout().unwrap(), Some(Duration::from_secs(7)));
    }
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

// ── Connection rejection ──────────────────────────────────────────────────────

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
pub(super) mod tests;

#[cfg(test)]
mod presented_identity_tests;

/// Plan 33: an association to a pipeline's AE title runs through its script,
/// one to any other AE title does not.
#[cfg(test)]
mod pipeline_tests;
