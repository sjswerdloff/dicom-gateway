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

//! The Subscriptions tab's API: the archive's FHIR subscriptions, listed and
//! deleted.


use axum::{
    extract::{Path, Request, State},
    http::StatusCode,
    Json,
};
use serde::Serialize;
use tracing::info;

use dicom_gateway::observe_client::SubscriptionDto;

use super::auth::SessionInfo;

use super::server::{AdminState, ApiError};

#[derive(Debug, Serialize)]
pub(super) struct Subscriptions {
    items: Vec<SubscriptionDto>,
}

pub(super) async fn api_subscriptions(
    State(state): State<AdminState>,
) -> Result<Json<Subscriptions>, ApiError> {
    let store = state
        .gateway
        .archive_store
        .get()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "archive backend not configured"))?;

    let rows = store
        .list_subscriptions()
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot list subscriptions: {e}")))?;

    Ok(Json(Subscriptions {
        items: rows
            .into_iter()
            .map(|r| SubscriptionDto {
                id: r.id,
                status: r.status,
                criteria: r.criteria,
                reason: r.reason,
                endpoint: r.endpoint,
                payload_type: r.payload_type,
                headers: r.headers,
                created_at: r.created_at,
                error_message: r.error_message,
            })
            .collect(),
    }))
}

pub(super) async fn api_delete_subscription(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    req: Request,
) -> Result<StatusCode, ApiError> {
    if !state.opts.allow_control {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "read-only — set [observe] allow_control = true to permit deletion",
        ));
    }
    let who = req
        .extensions()
        .get::<SessionInfo>()
        .map(|s| s.user.clone())
        .unwrap_or_else(|| "(no login configured)".to_string());

    let store = state
        .gateway
        .archive_store
        .get()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "archive backend not configured"))?;

    match store.delete_subscription(&id) {
        Ok(true) => {
            info!(subscription = %id, user = %who, "FHIR subscription deleted from the admin UI");
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("no such subscription: {id}"),
        )),
        Err(e) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("cannot delete subscription: {e}"),
        )),
    }
}
