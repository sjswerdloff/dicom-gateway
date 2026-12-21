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

//! The Performance tab's API: the report, one operation's backend requests,
//! reset and switching recording on or off.


use axum::{
    extract::{Extension, Path, Query, Request, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use tracing::info;

use dicom_gateway::snapshot::{OpRequestsDto, PerfReportDto};

use super::auth::SessionInfo;

use super::server::{AdminState, ApiError};

#[derive(Debug, Clone, Default, Deserialize)]
pub(super) struct PerfCursors {
    #[serde(default)]
    since_op_seq: u64,
    #[serde(default)]
    since_assoc_seq: u64,
    #[serde(default)]
    generation: u64,
    /// Client ids to summarise the operations of, separated by `\` — the one
    /// character neither an AE title nor an address or host name contains.
    #[serde(default)]
    clients: String,
}

/// Timings for the Performance tab: records newer than the cursors, plus the
/// current aggregates.
///
/// Fetched by the tab while it is open rather than pushed through the live
/// feed, which every open page receives every second whatever tab it shows.
pub(super) async fn api_perf(
    State(state): State<AdminState>,
    Query(cursors): Query<PerfCursors>,
) -> Json<PerfReportDto> {
    let clients: Vec<String> =
        cursors.clients.split('\\').filter(|id| !id.is_empty()).map(str::to_string).collect();
    Json(state.gateway.perf.report_for(
        cursors.since_op_seq,
        cursors.since_assoc_seq,
        cursors.generation,
        &clients,
    ))
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub(super) struct PerfGeneration {
    #[serde(default)]
    generation: u64,
}

/// The DICOMweb backend requests of one operation, for its detail dialog.
///
/// Fetched when the dialog opens rather than carried in the 2 s poll, which
/// would otherwise repeat up to fifty rows per operation. 404 once the
/// operation has left the ring or the measurements were reset since
/// `generation`.
pub(super) async fn api_perf_op_requests(
    State(state): State<AdminState>,
    Path(seq): Path<u64>,
    Query(query): Query<PerfGeneration>,
) -> Result<Json<OpRequestsDto>, StatusCode> {
    state
        .gateway
        .perf
        .op_requests(seq, query.generation)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Discard every measurement, so a benchmark run starts from nothing.
///
/// CSRF-checked by `require_session` like every other POST. Not gated on
/// `allow_control`: it removes measurements, never data.
pub(super) async fn api_perf_reset(State(state): State<AdminState>, req: Request) -> StatusCode {
    let who = req
        .extensions()
        .get::<SessionInfo>()
        .map(|s| s.user.clone())
        .unwrap_or_else(|| "(no login configured)".to_string());
    state.gateway.perf.reset();
    info!(user = %who, "Performance measurements reset from the admin UI");
    StatusCode::NO_CONTENT
}

#[derive(Debug, Deserialize)]
pub(super) struct RecordingChange {
    kind: String,
    recorded: bool,
}

/// Switch recording of one operation kind on or off until the next restart.
///
/// `[performance] exclude` decides again at startup. This is for "measure the
/// change feed for a minute" without the restart a configuration save causes,
/// which would also discard everything measured so far. Gated like reset.
pub(super) async fn api_perf_recording(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    Json(change): Json<RecordingChange>,
) -> Result<StatusCode, ApiError> {
    let kind = crate::perf::OpKind::from_id(&change.kind).ok_or_else(|| {
        ApiError::new(StatusCode::BAD_REQUEST, format!("unknown operation kind: {}", change.kind))
    })?;
    state.gateway.perf.set_recorded(kind, change.recorded);
    let who = session
        .map(|Extension(s)| s.user)
        .unwrap_or_else(|| "(no login configured)".to_string());
    info!(
        user = %who,
        kind = kind.id(),
        recorded = change.recorded,
        "Performance recording changed from the admin UI until restart"
    );
    Ok(StatusCode::NO_CONTENT)
}
