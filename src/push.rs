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
//! Unified retrieve → deliver pipeline shared by SEND-RS and C-MOVE.
//!
//! `execute_push` drives one or more retrieve calls and delivers every returned
//! instance to the chosen `PushDelivery` target.  Callers supply the scope list:
//! for SEND-RS, this is the result of a prior `backend.find()`; for C-MOVE, it
//! is the single identifier dataset from the C-MOVE-RQ acting as a synthetic
//! one-element scope list.

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::future::{poll_fn, Future};
use std::io::{Read, Write};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, PoisonError};
use std::time::SystemTime;

use anyhow::anyhow;
use bytes::Bytes;
use dicom_core::Tag;
use dicom_object::InMemDicomObject;
use dicom_ul::association::CloseSocket;
use dicom_ul::ClientAssociation;
use futures_util::future::maybe_done;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::{
    audit::context::TransferAudit,
    backend::{Backend, BackendTrait, InstanceData, InstanceId, RetrieveOptions, ScopeInventory, SendResult, SendStatus},
    config::DimseClientConfig,
    dicomweb::client::stow::StowClient,
    error::GatewayError,
    dimse::scp::pdu::{extract_transfer_uids, instance_ids, transcode_dataset},
    dimse::scu::{
        client::{establish_association_cstore, establish_association_cstore_tls},
        cstore::execute_cstore,
    },
    dimse::STORAGE_SOP_CLASSES,
    perf::{AssocMeter, AssocOutcome, AssocPurpose, OpMeter},
    tui::{state::{TransferEntry, TransferProtocol}, GatewayState},
};

mod dimse;

use dimse::{push_dimse_streaming, CStoreTarget};

const STUDY_UID_TAG:  Tag = Tag(0x0020, 0x000D);
const SERIES_UID_TAG: Tag = Tag(0x0020, 0x000E);
const SOP_UID_TAG:    Tag = Tag(0x0008, 0x0018);

// ── Delivery target ───────────────────────────────────────────────────────────

/// How retrieved instances should be forwarded to the remote destination.
#[allow(clippy::large_enum_variant)]
pub enum PushDelivery {
    /// Forward each instance to a DICOMweb STOW-RS endpoint.
    StowRs {
        client: StowClient,
    },
    /// Forward each instance to a DICOM destination via C-STORE.
    DimseCStore {
        cfg: DimseClientConfig,
        gateway: Arc<GatewayState>,
        /// `Some((aet, msg_id))` when acting as a C-MOVE SCP sub-operation;
        /// `None` for SEND-RS origin-server use.
        move_originator: Option<(String, u16)>,
        dest_aet: String,
        dest_addr: String,
        /// Most C-STORE associations to open at once (at least 1).
        associations: usize,
    },
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Retrieve all instances in `matches` and deliver them via `delivery`.
///
/// `matches` is a slice of DICOM scope objects (from `backend.find()` or
/// synthesised from a C-MOVE identifier).  Each element drives one
/// `backend.retrieve()` call; the retrieve expands naturally to all instances
/// within that scope (Study / Series / Instance level).
///
/// `level` controls how `extract_scope` interprets each match object.
///
/// Both delivery modes stream: each instance is forwarded as soon as it
/// arrives from the retrieve stream, so delivery overlaps the backend
/// download. For DIMSE C-STORE delivery, the SOP classes for association
/// negotiation come from backend metadata (`list_sop_classes`), falling back
/// to the standard storage SOP-class list; the outbound connection is opened
/// only after the first instance arrives (an empty retrieve never opens a
/// connection). Up to `associations` C-STORE associations deliver in
/// parallel; extra ones open only while instances queue up.
///
/// `on_progress` is called after every delivered (or failed) instance with the
/// current running counters, on the task awaiting this call. `meter` collects
/// the backend wait, the delivery time and the delivered instances for the
/// Performance tab. `audit`, when set, counts every retrieved instance on
/// its backend leg and its delivery on the destination leg (plan 43).
#[allow(clippy::too_many_arguments)]
pub async fn execute_push(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    delivery: PushDelivery,
    token: Option<&str>,
    meter: &OpMeter,
    audit: Option<TransferAudit>,
    mut on_progress: impl FnMut(SendResult) + Send,
) -> SendResult {
    let is_instance_level = matches!(level.to_ascii_uppercase().as_str(), "IMAGE" | "INSTANCE");
    let mut result = SendResult {
        status:    SendStatus::Pending,
        // For instance-level scopes we know the count upfront; otherwise unknown.
        remaining: if is_instance_level { matches.len() as u16 } else { 0 },
        ..Default::default()
    };

    match delivery {
        PushDelivery::StowRs { client } => {
            push_stow(backend, matches, level, &client, token, meter, audit.as_ref(), &mut result, &mut on_progress).await;
        }

        PushDelivery::DimseCStore { cfg, gateway, move_originator, dest_aet, dest_addr, associations } => {
            let target = CStoreTarget { cfg, gateway, move_originator, dest_aet, dest_addr };
            push_dimse_streaming(
                backend, matches, level, target, associations.max(1), token, meter, audit.clone(), &mut result,
                &mut on_progress,
            ).await;
        }
    }
    if let Some(audit) = &audit {
        audit.complete();
    }

    // Determine terminal status.  Empty find/retrieve → Failure (per Supplement 248).
    // C-MOVE callers apply their own status rules on top of the returned counters.
    result.status = if result.completed > 0 && result.failed == 0 && result.warning == 0 {
        SendStatus::Success
    } else if result.completed > 0 {
        SendStatus::Warning
    } else {
        SendStatus::Failure
    };

    result
}

// ── STOW-RS delivery ──────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn push_stow(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    client: &StowClient,
    token: Option<&str>,
    meter: &OpMeter,
    audit: Option<&TransferAudit>,
    result: &mut SendResult,
    on_progress: &mut impl FnMut(SendResult),
) {
    for obj in matches {
        let scope = match extract_scope(obj, level) {
            Some(s) => s,
            None => {
                warn!("execute_push: match missing UIDs, skipping");
                result.failed += 1;
                result.remaining = result.remaining.saturating_sub(1);
                on_progress(result.clone());
                continue;
            }
        };

        let mut rx = match meter.backend(backend.retrieve(&scope, token, &RetrieveOptions::default())).await {
            Ok(rx) => rx,
            Err(e) => {
                warn!(error = %e, "execute_push: retrieve failed");
                result.failed += 1;
                result.remaining = result.remaining.saturating_sub(1);
                on_progress(result.clone());
                continue;
            }
        };

        while let Some(chunk) = meter.backend(rx.recv()).await {
            let data = match chunk {
                Ok(d) => d,
                Err(e) => {
                    warn!(error = %e, "execute_push: retrieve stream error");
                    result.failed = result.failed.saturating_add(crate::error::GatewayError::failed_instances(&e));
                    on_progress(result.clone());
                    continue;
                }
            };

            let sop = data.sop_instance_uid.clone();
            let ids = audit.map(|_| instance_ids(&data));
            // The SEND-RS destination is a third party named per request, not the
            // configured backend, so it gets the client's own token — never the
            // backend's fallback `auth_token`.
            let delivered = meter.delivery_async(client.store_instance(&data, token)).await;
            if let (Some(audit), Some(ids)) = (audit, &ids) {
                audit.add(ids, &data.sop_class_uid, Some(delivered.is_ok()), Some(true));
            }
            match delivered {
                Ok(()) => {
                    info!(sop = %sop, "execute_push: delivered via STOW-RS");
                    result.completed += 1;
                    meter.instance(&data.sop_class_uid, &sop);
                    meter.bytes(data.payload.len());
                    meter.first();
                }
                Err(e) => {
                    warn!(sop = %sop, error = %e, "execute_push: STOW delivery failed");
                    result.failed += 1;
                    result.failed_uids.push(sop);
                }
            }
            result.remaining = result.remaining.saturating_sub(1);
            on_progress(result.clone());
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Whether a release completed. dicom-ul returns `Close` only after the peer's
/// A-RELEASE-RP has arrived, so the release itself is done; on macOS closing the
/// socket then fails with ENOTCONN when the peer closed first. That still counts
/// as released. Every other error does not.
pub(crate) fn release_completed(result: &Result<(), dicom_ul::association::Error>) -> bool {
    match result {
        Ok(()) => true,
        Err(dicom_ul::association::Error::Close { source, .. }) => source.kind() == std::io::ErrorKind::NotConnected,
        Err(_) => false,
    }
}

pub(crate) fn extract_scope(obj: &InMemDicomObject, level: &str) -> Option<InstanceId> {
    let study_uid = extract_uid(obj, STUDY_UID_TAG)?;
    match level.to_ascii_uppercase().as_str() {
        "IMAGE" | "INSTANCE" => {
            let series_uid = extract_uid(obj, SERIES_UID_TAG)?;
            let sop_uid    = extract_uid(obj, SOP_UID_TAG)?;
            Some(InstanceId::Instance { study_uid, series_uid, sop_uid })
        }
        "SERIES" => {
            let series_uid = extract_uid(obj, SERIES_UID_TAG)?;
            Some(InstanceId::Series { study_uid, series_uid })
        }
        _ => Some(InstanceId::Study { study_uid }),
    }
}

fn extract_uid(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    obj.element_opt(tag)
        .ok()
        .flatten()
        .and_then(|e| e.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}


#[cfg(test)]
mod tests;
