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
use std::time::Duration;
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

    for pc in assoc.presentation_contexts() {
        use dicom_ul::pdu::PresentationContextResultReason;
        if pc.reason == PresentationContextResultReason::Acceptance {
            if config.frontend.scp.accept_unknown_sop_classes
                && !is_listed_abstract_syntax(&pc.abstract_syntax, &config.frontend.scp)
            {
                // What promiscuous acceptance let through — the UIDs an
                // operator would pin into `extra_sop_classes`.
                info!(peer = %peer, ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
                      "Accepted unlisted abstract syntax {}", pc.abstract_syntax);
            } else {
                debug!(ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
                       transfer_syntax = %pc.transfer_syntax, "Presentation context accepted");
            }
        } else {
            if pc.reason == PresentationContextResultReason::AbstractSyntaxNotSupported {
                guard.gateway_state().sop_classes.record_refused(
                    assoc.peer_ae_title().trim(), &peer_ip, &pc.abstract_syntax,
                );
            }
            debug!(ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
                   reason = ?pc.reason, "Presentation context rejected");
        }
    }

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
        if let Some(kind) = msg.op_kind() {
            guard.gateway_state().perf.trace(&meter, kind, None);
        }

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
mod tests;

#[cfg(test)]
mod presented_identity_tests;

/// Plan 33: an association to a pipeline's AE title runs through its script,
/// one to any other AE title does not.
#[cfg(test)]
mod pipeline_tests;
