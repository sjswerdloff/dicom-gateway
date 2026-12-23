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
//! C-ECHO-RQ handler.

use std::io::{Read, Write};

use anyhow::Result;
use dicom_ul::association::{server::ServerAssociation, CloseSocket, SyncAssociation};
use tracing::{debug, error, info, warn};

use crate::backend::{Backend, BackendTrait};
use crate::config::DimseService;
use crate::dimse::{
    build_cecho_rsp_command, DimseCommand, STATUS_FAILURE, STATUS_FAILURE_CANNOT_UNDERSTAND,
    STATUS_SOP_CLASS_NOT_SUPPORTED, STATUS_SUCCESS,
};
use crate::perf::OpMeter;
use crate::tui::ScpOp;

use super::association::{refuse_unserved, AssocContext};
use super::pdu::send_command;

/// Answer a C-ECHO-RQ and return the status sent.
pub(super) async fn serve_cecho<S>(
    assoc: &mut ServerAssociation<S>,
    ctx: &AssocContext<'_>,
    cmd: &DimseCommand,
    ctx_id: u8,
    meter: &OpMeter,
) -> u16
where
    S: Read + Write + CloseSocket + Send + 'static,
    ServerAssociation<S>: SyncAssociation<S>,
{
    debug!(msg_id = cmd.message_id, "C-ECHO-RQ received");
    if refuse_unserved(assoc, ctx, DimseService::CEcho, cmd, ctx_id, meter, |status| {
        build_cecho_rsp_command(&cmd.affected_sop_class, cmd.message_id, status)
    }) {
        return STATUS_SOP_CLASS_NOT_SUPPORTED;
    }
    ctx.guard.set_op(ScpOp::CEcho);
    let status = match handle_cecho(assoc, cmd, ctx_id, ctx.backend, meter).await {
        Ok(status) => status,
        Err(e) => {
            error!(error = %e, "C-ECHO processing error");
            STATUS_FAILURE_CANNOT_UNDERSTAND
        }
    };
    ctx.guard.set_op(ScpOp::Idle);
    status
}

async fn handle_cecho<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    ctx_id: u8,
    backend: &Backend,
    meter: &OpMeter,
) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let status = match meter.backend(backend.echo()).await {
        Ok(_) => STATUS_SUCCESS,
        Err(e) => {
            warn!(error = %e, "Backend echo failed for C-ECHO");
            STATUS_FAILURE
        }
    };
    let rsp = build_cecho_rsp_command(&cmd.affected_sop_class, cmd.message_id, status);
    meter.delivery(|| send_command(assoc, ctx_id, rsp))?;
    info!(msg_id = cmd.message_id, status, "C-ECHO-RSP sent");
    Ok(status)
}
