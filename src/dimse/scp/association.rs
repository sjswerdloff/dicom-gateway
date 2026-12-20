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
//! One established association: the receive loop, and what its services share.

use std::io::{Read, Write};

use anyhow::{anyhow, Result};
use dicom_ul::association::{server::ServerAssociation, Association, CloseSocket, SyncAssociation};
use dicom_ul::pdu::Pdu;
use tracing::{debug, error, info, warn};

use crate::audit::context::{Parties, TransferAudit};
use crate::audit::event::SharedScope;
use crate::audit::{Actor, AlertKind, AuditScope, DataAction, ScopeTemplate};
use crate::backend::Backend;
use crate::config::{Config, DimseService, ScpConfig};
use crate::dimse::{
    is_supported_qr_model, DimseCommand, C_CANCEL_RQ, STATUS_SOP_CLASS_NOT_SUPPORTED,
    STORAGE_SOP_CLASSES, VERIFICATION_SOP_CLASS,
};
use crate::perf::{AssocMeter, AssocOutcome, OpKind, OpMeter};
use crate::pipeline::{ClosedGuard, Pipeline, PipelineRegistry};
use crate::tui::ScpAssocGuard;

use super::cfind::serve_cfind;
use super::cget::serve_cget;
use super::cmove::serve_cmove;
use super::cstore::serve_cstore;
use super::echo::serve_cecho;
use super::handler::Admission;
use super::pdu::{receive_message, send_command, AssocMessage};

/// What the services of one association need to know about it.
///
/// The fields are dropped in this order: the audit scopes before the pipeline
/// hears that the association is over.
pub(super) struct AssocContext<'a> {
    pub(super) config: &'a Config,
    pub(super) backend: &'a Backend,
    pub(super) guard: &'a ScpAssocGuard,
    pub(super) peer_ip: String,
    pub(super) calling_aet: String,
    /// The caller's own token, relayed to the backend.
    pub(super) token: Option<String>,
    /// What the pipeline's on_receive rewrote, with the pipeline as the actor.
    pub(super) pipeline_audit: Option<SharedScope>,
    /// Received instances: one record per study and leg for the whole association.
    pub(super) transfer_audit: Option<TransferAudit>,
    /// Who takes part, for the audit record each query gets (plan 43).
    pub(super) parties: Option<Parties>,
    /// Tells the pipeline the association is over, however it ends.
    _closed: ClosedGuard,
    /// The scripted pipeline (plan 33) the called AE title chose.
    pub(super) pipeline: Option<std::sync::Arc<Pipeline>>,
}

impl<'a> AssocContext<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: &'a Config,
        backend: &'a Backend,
        guard: &'a ScpAssocGuard,
        pipeline: Option<std::sync::Arc<Pipeline>>,
        peer_ip: String,
        calling_aet: String,
        token: Option<String>,
        verified: Option<String>,
    ) -> Self {
        let closed = ClosedGuard {
            pipeline: pipeline.clone(),
            assoc_id: guard.id,
            calling_aet: calling_aet.clone(),
            token: token.clone(),
        };
        let parties = guard.gateway_state().audit().map(|ctx| {
            let caller = Actor::dicom_node(&calling_aet, Some(peer_ip.clone()), verified);
            Parties::new(ctx, caller, backend.audit_node(), backend.audit_credential(token.as_deref()))
        });
        let transfer_audit = parties.as_ref().map(Parties::inbound);
        let pipeline_audit = match (&pipeline, guard.gateway_state().audit()) {
            (Some(p), Some(ctx)) if p.has_on_receive() => {
                let template = ScopeTemplate::Accessed { actor: Actor::pipeline(&p.ae_title), action: DataAction::Update };
                Some(SharedScope::new(AuditScope::new(&ctx.sink, template)))
            }
            _ => None,
        };
        Self {
            config, backend, guard, peer_ip, calling_aet, token,
            pipeline_audit, transfer_audit, parties, _closed: closed, pipeline,
        }
    }

    /// The association ended in order: its audit records are complete.
    fn complete_audit(&self) {
        if let Some(audit) = &self.transfer_audit {
            audit.complete();
        }
        if let Some(audit) = &self.pipeline_audit {
            audit.mark_complete();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_association<S>(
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

    note_presentation_contexts(&assoc, &config.frontend.scp, &guard, &peer, &peer_ip);

    let calling_aet = assoc.peer_ae_title().trim().to_string();
    if !caller_allowed(config, backend, &calling_aet, &peer_ip) {
        warn!(peer_aet = %calling_aet, peer_ip = %peer_ip,
              "Caller not in allowed list; aborting association");
        if let Some(audit) = guard.gateway_state().audit() {
            let caller = Actor::dicom_node(&calling_aet, Some(peer_ip.clone()), verified.clone());
            let detail = "association aborted: caller not in [archive] allowed_callers".to_string();
            audit.peer_alert(AlertKind::UseOfRestrictedFunction, &peer_ip, caller, detail);
        }
        assoc_meter.set_outcome(AssocOutcome::Refused);
        let _ = tokio::task::block_in_place(|| assoc.abort());
        return Ok(());
    }

    let pipeline = pipelines.for_called_aet(assoc.called_ae_title());
    if let Some(p) = &pipeline {
        info!(peer = %peer, pipeline = %p.ae_title, "Association runs through a pipeline");
    }
    let ctx = AssocContext::new(config, backend, &guard, pipeline, peer_ip, calling_aet, token, verified);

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
                let status = serve_cfind(&mut assoc, &ctx, &cmd, &id_bytes, ctx_id, &ts_uid, &meter).await;
                assoc_meter.record(&meter, OpKind::CFind, status);
            }
            AssocMessage::CGet { cmd, id_bytes, ctx_id, ts_uid } => {
                let status = serve_cget(&mut assoc, &ctx, &cmd, &id_bytes, ctx_id, &ts_uid, &meter).await;
                assoc_meter.record(&meter, OpKind::CGet, status);
            }
            AssocMessage::CMove { cmd, id_bytes, ctx_id, ts_uid } => {
                let status = serve_cmove(&mut assoc, &ctx, &cmd, &id_bytes, ctx_id, &ts_uid, &meter).await;
                assoc_meter.record(&meter, OpKind::CMove, status);
            }
            AssocMessage::CEcho { cmd, ctx_id } => {
                let status = serve_cecho(&mut assoc, &ctx, &cmd, ctx_id, &meter).await;
                assoc_meter.record(&meter, OpKind::CEcho, status);
            }
            AssocMessage::CStore { cmd, data_bytes, ctx_id, ts_uid } => {
                let status = serve_cstore(&mut assoc, &ctx, &cmd, data_bytes, ctx_id, &ts_uid, &meter).await;
                assoc_meter.record(&meter, OpKind::CStore, status);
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

    ctx.complete_audit();
    Ok(())
}

/// Log what was negotiated, and remember the SOP classes that were refused for
/// the admin UI's SOP Classes tab.
fn note_presentation_contexts<S>(
    assoc: &ServerAssociation<S>,
    scp: &ScpConfig,
    guard: &ScpAssocGuard,
    peer: &str,
    peer_ip: &str,
) where
    S: Read + Write + CloseSocket,
{
    for pc in assoc.presentation_contexts() {
        use dicom_ul::pdu::PresentationContextResultReason;
        if pc.reason == PresentationContextResultReason::Acceptance {
            if scp.accept_unknown_sop_classes
                && !is_listed_abstract_syntax(&pc.abstract_syntax, scp)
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
                    assoc.peer_ae_title().trim(), peer_ip, &pc.abstract_syntax,
                );
            }
            debug!(ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
                   reason = ?pc.reason, "Presentation context rejected");
        }
    }
}

/// The archive's caller list. Other backends decide for themselves.
fn caller_allowed(config: &Config, backend: &Backend, peer_aet: &str, peer_ip: &str) -> bool {
    let Backend::LocalArchive(_) = backend else { return true };
    let Some(archive) = &config.archive else { return true };
    archive.accept_any_aet
        || archive.allowed_callers.iter().any(|c| {
            let aet_ok = c.aet.as_deref().is_none_or(|a| a.trim() == peer_aet);
            let ip_ok = c.ip.as_deref().is_none_or(|i| i.trim() == peer_ip);
            aet_ok && ip_ok
        })
}

/// Whether `uid` is on the SCP's own list — the built-in abstract syntaxes plus
/// `extra_sop_classes` — rather than accepted only by `accept_unknown_sop_classes`.
fn is_listed_abstract_syntax(uid: &str, scp: &ScpConfig) -> bool {
    uid == VERIFICATION_SOP_CLASS
        || is_supported_qr_model(uid)
        || STORAGE_SOP_CLASSES.contains(&uid)
        || scp.extra_sop_classes.iter().any(|s| s.trim() == uid)
}

/// Refuse a request the SCP does not serve with 0122H, in the response `rsp`
/// builds for that status. Returns whether it did.
///
/// Refused are a C-FIND/C-GET/C-MOVE on an information model the SCP does not
/// implement (e.g. Modality Worklist), and a service switched off in
/// `disabled_services`, which is answered as if it were not implemented.
pub(super) fn refuse_unserved<S>(
    assoc: &mut ServerAssociation<S>,
    ctx: &AssocContext<'_>,
    service: DimseService,
    cmd: &DimseCommand,
    ctx_id: u8,
    meter: &OpMeter,
    rsp: impl FnOnce(u16) -> Vec<u8>,
) -> bool
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let queries = matches!(service, DimseService::CFind | DimseService::CGet | DimseService::CMove);
    if queries && !is_supported_qr_model(&cmd.affected_sop_class) {
        warn!(sop_class = cmd.affected_sop_class.as_str(),
              "Query/Retrieve request on an unsupported information model; refusing");
    } else if !ctx.config.frontend.scp.service_enabled(service) {
        info!(service = service.label(), "Request for a disabled service; refusing with 0122H");
    } else {
        return false;
    }
    let rsp = rsp(STATUS_SOP_CLASS_NOT_SUPPORTED);
    if let Err(e) = tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, rsp))) {
        warn!(error = %e, "Failed to send SOP-class-not-supported response");
    }
    true
}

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
