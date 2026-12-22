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
//! C-STORE-RQ handler.

use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use bytes::Bytes;
use dicom_ul::association::{server::ServerAssociation, CloseSocket, SyncAssociation};
use tracing::{debug, error, info};

use crate::backend::{Backend, BackendTrait, InstanceData, Stored};
use crate::config::DimseService;
use crate::dimse::{
    build_cstore_rsp_command, DimseCommand, STATUS_FAILURE_CANNOT_UNDERSTAND,
    STATUS_SOP_CLASS_NOT_SUPPORTED, STATUS_SUCCESS,
};
use crate::perf::OpMeter;
use crate::pipeline::ObserveCtx;
use crate::tui::state::{SubscriptionEvent, TransferEntry, TransferProtocol};
use crate::tui::ScpOp;

use super::association::{refuse_unserved, AssocContext};
use super::pdu::{audit_ids, extract_transfer_uids, send_command};

/// Store the received instance, answer, and only then do everything that can
/// wait: the pipeline's on_stored, the audit trail and the transfer log.
/// Returns the status sent.
pub(super) async fn serve_cstore<S>(
    assoc: &mut ServerAssociation<S>,
    ctx: &AssocContext<'_>,
    cmd: &DimseCommand,
    data_bytes: Vec<u8>,
    ctx_id: u8,
    ts_uid: &str,
    meter: &OpMeter,
) -> u16
where
    S: Read + Write + CloseSocket + Send + 'static,
    ServerAssociation<S>: SyncAssociation<S>,
{
    debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
           ctx_id, ts = %ts_uid, "C-STORE-RQ received");
    // Reached with C-STORE off when C-GET keeps the storage
    // classes negotiable, or under accept_unknown_sop_classes.
    if refuse_unserved(assoc, ctx, DimseService::CStore, cmd, ctx_id, meter, |status| {
        build_cstore_rsp_command(&cmd.affected_sop_class, cmd.message_id, status, &cmd.affected_sop_instance)
    }) {
        return STATUS_SOP_CLASS_NOT_SUPPORTED;
    }
    ctx.guard.set_op(ScpOp::CStore);
    // Bytes: the clones below share the buffer with the backend
    // store — no copy of the instance payload.
    let data_bytes = Bytes::from(data_bytes);
    let pipe_ctx = ObserveCtx {
        assoc_id: ctx.guard.id, calling_aet: &ctx.calling_aet, token: ctx.token.as_deref(),
    };
    // A pipeline's on_receive may change what is forwarded; a
    // script error fails this C-STORE.
    let received = match &ctx.pipeline {
        Some(p) if p.has_on_receive() => tokio::task::block_in_place(|| meter.script(|| {
            p.receive(&instance(cmd, &data_bytes, ts_uid), &pipe_ctx)?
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
                handle_cstore(cmd, &data_bytes, ts_uid, ctx.backend, ctx.token.as_deref()),
            ).await;
            (data_bytes, result)
        }
        Err(e) => (data_bytes, Err(anyhow!("pipeline on_receive: {e}"))),
    };
    ctx.guard.set_op(ScpOp::Idle);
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
    if let Err(e) = tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, rsp))) {
        error!(error = %e, "Failed to send C-STORE-RSP");
    }
    if store_result.is_ok() {
        meter.instance(&cmd.affected_sop_class, &cmd.affected_sop_instance);
        meter.bytes(data_bytes.len() as u64);
    }
    // The response is out: on_stored never delays this one, but
    // it holds up the next request, so it counts as the
    // operation's script time.
    if let (Some(p), Ok(_)) = (&ctx.pipeline, &store_result)
        && p.has_on_stored()
    {
        tokio::task::block_in_place(|| meter.script(|| p.stored(&instance(cmd, &data_bytes, ts_uid), &pipe_ctx)));
    }
    audit_received(ctx, cmd, data_bytes.clone(), ts_uid, store_result.is_ok(), reached_backend, rewritten);
    if let Ok(stored) = store_result {
        log_received(ctx, cmd, data_bytes, ts_uid, stored);
    }
    status
}

fn instance(cmd: &DimseCommand, data_bytes: &Bytes, ts_uid: &str) -> InstanceData {
    InstanceData {
        sop_class_uid: cmd.affected_sop_class.clone(),
        sop_instance_uid: cmd.affected_sop_instance.clone(),
        transfer_syntax: ts_uid.to_string(),
        payload: data_bytes.clone().into(),
    }
}

async fn handle_cstore(
    cmd: &DimseCommand,
    data_bytes: &Bytes,
    ts_uid: &str,
    backend: &Backend,
    token: Option<&str>,
) -> Result<Stored> {
    let stored = backend.store(&instance(cmd, data_bytes, ts_uid), token).await
        .map_err(|e| anyhow!("C-STORE backend error: {e}"))?;
    match stored {
        Stored::New => info!(msg_id = cmd.message_id, sop = %cmd.affected_sop_instance, "C-STORE stored via backend"),
        Stored::AlreadyStored => info!(msg_id = cmd.message_id, sop = %cmd.affected_sop_instance,
                                       "C-STORE: instance already stored; copy dropped"),
    }
    Ok(stored)
}

/// Add the instance to the association's audit records. Off the loop, like
/// [`log_received`]: reading the patient and study out of the dataset waits
/// for no one.
fn audit_received(
    ctx: &AssocContext<'_>,
    cmd: &DimseCommand,
    data: Bytes,
    ts_uid: &str,
    ok: bool,
    reached_backend: bool,
    rewritten: bool,
) {
    let Some(audit) = ctx.transfer_audit.clone() else { return };
    let rewrite = ctx.pipeline_audit.clone().filter(|_| rewritten);
    let (ts, class) = (ts_uid.to_string(), cmd.affected_sop_class.clone());
    tokio::spawn(async move {
        let ids = audit_ids(&data, &ts);
        audit.add(&ids, &class, Some(ok), reached_backend.then_some(ok));
        if let Some(rewrite) = rewrite.filter(|_| !ids.study_uid.is_empty()) {
            rewrite.add(&ids.study_uid, &class, ids.patient.as_ref(), ids.accession.as_deref(), true);
        }
    });
}

/// Show the instance in the transfer log, and tell subscribers about a new one.
///
/// Fire-and-forget, after the response is sent. UID extraction happens inside
/// the task (it owns the data) so the association loop can receive the next
/// message at once.
fn log_received(ctx: &AssocContext<'_>, cmd: &DimseCommand, data: Bytes, ts_uid: &str, stored: Stored) {
    let gateway = Arc::clone(ctx.guard.gateway_state());
    let (peer_addr, peer_aet) = ctx.guard.peer_info();
    let sop_instance_uid = cmd.affected_sop_instance.clone();
    let sop_class_uid = cmd.affected_sop_class.clone();
    let ts = ts_uid.to_string();
    tokio::spawn(async move {
        let (study_uid, series_uid) = extract_transfer_uids(&data, &ts);
        // A dropped duplicate changed nothing: no change-feed
        // entry, no subscription notification.
        if stored == Stored::New {
            gateway.emit_subscription_event(SubscriptionEvent {
                study_uid: study_uid.clone(),
                series_uid: series_uid.clone(),
                sop_uid: sop_instance_uid.clone(),
                patient_update: false,
            });
        }
        gateway.push_incoming(TransferEntry {
            seq: 0, // numbered on push
            sop_instance_uid,
            sop_class_uid,
            study_instance_uid: study_uid,
            series_instance_uid: series_uid,
            peer_aet,
            peer_addr,
            incoming: true,
            protocol: TransferProtocol::Dimse,
            time: std::time::SystemTime::now(),
        });
    });
}
