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
//! Operation and association timing for the admin UI's Performance tab.
//!
//! An [`OpMeter`] travels with one request from the moment it starts arriving
//! until its last response byte has left, collecting how much of that time was
//! spent receiving, waiting on the backend and delivering. The finished
//! measurement lands in the [`PerfRecorder`] on [`GatewayState`], which keeps
//! the recent records and per-kind aggregates. What each field means is
//! spelled out in `src/doc/plan-20-performance-dashboard.md`.
//!
//! [`GatewayState`]: crate::tui::GatewayState

mod assoc;
mod meter;
mod recorder;
mod request;
mod stats;
#[cfg(test)]
mod tests;

pub use assoc::{AssocMeter, OutboundAssocs};
pub use meter::{carry, handoff, BackendPhases, OpMeter};
pub use recorder::{AssocPurpose, OpDone, PerfRecorder};
pub use request::{dimse, BackendRequest, DimseDriver, RequestKind};

// ── Classification ────────────────────────────────────────────────────────────

/// What was measured. The declaration order is the order of the summary table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OpKind {
    CEcho,
    CFind,
    CGet,
    CMove,
    CStore,
    QidoStudies,
    QidoSeries,
    QidoInstances,
    WadoStudy,
    WadoSeries,
    WadoInstance,
    WadoMetadata,
    WadoBulkdata,
    WadoFrames,
    Stow,
    Delete,
    SendRs,
    Changes,
    Fhir,
}

impl OpKind {
    /// Every kind, in declaration order, so `ALL[kind.index()] == kind`.
    pub const ALL: [OpKind; 19] = [
        OpKind::CEcho,
        OpKind::CFind,
        OpKind::CGet,
        OpKind::CMove,
        OpKind::CStore,
        OpKind::QidoStudies,
        OpKind::QidoSeries,
        OpKind::QidoInstances,
        OpKind::WadoStudy,
        OpKind::WadoSeries,
        OpKind::WadoInstance,
        OpKind::WadoMetadata,
        OpKind::WadoBulkdata,
        OpKind::WadoFrames,
        OpKind::Stow,
        OpKind::Delete,
        OpKind::SendRs,
        OpKind::Changes,
        OpKind::Fhir,
    ];

    fn index(self) -> usize {
        self as usize
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.id() == id)
    }

    pub fn id(self) -> &'static str {
        match self {
            OpKind::CEcho => "c_echo",
            OpKind::CFind => "c_find",
            OpKind::CGet => "c_get",
            OpKind::CMove => "c_move",
            OpKind::CStore => "c_store",
            OpKind::QidoStudies => "qido_studies",
            OpKind::QidoSeries => "qido_series",
            OpKind::QidoInstances => "qido_instances",
            OpKind::WadoStudy => "wado_study",
            OpKind::WadoSeries => "wado_series",
            OpKind::WadoInstance => "wado_instance",
            OpKind::WadoMetadata => "wado_metadata",
            OpKind::WadoBulkdata => "wado_bulkdata",
            OpKind::WadoFrames => "wado_frames",
            OpKind::Stow => "stow",
            OpKind::Delete => "delete",
            OpKind::SendRs => "send_rs",
            OpKind::Changes => "changes",
            OpKind::Fhir => "fhir",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            OpKind::CEcho => "C-ECHO",
            OpKind::CFind => "C-FIND",
            OpKind::CGet => "C-GET",
            OpKind::CMove => "C-MOVE",
            OpKind::CStore => "C-STORE",
            OpKind::QidoStudies => "QIDO-RS studies",
            OpKind::QidoSeries => "QIDO-RS series",
            OpKind::QidoInstances => "QIDO-RS instances",
            OpKind::WadoStudy => "WADO-RS study",
            OpKind::WadoSeries => "WADO-RS series",
            OpKind::WadoInstance => "WADO-RS instance",
            OpKind::WadoMetadata => "WADO-RS metadata",
            OpKind::WadoBulkdata => "WADO-RS bulk data",
            OpKind::WadoFrames => "WADO-RS frames",
            OpKind::Stow => "STOW-RS",
            OpKind::Delete => "DELETE",
            OpKind::SendRs => "SEND-RS",
            OpKind::Changes => "Changes feed",
            OpKind::Fhir => "FHIR",
        }
    }

    /// Frontend the request arrived on: `dimse`, `dicomweb` or `fhir`.
    pub fn protocol(self) -> &'static str {
        match self {
            OpKind::CEcho | OpKind::CFind | OpKind::CGet | OpKind::CMove | OpKind::CStore => "dimse",
            OpKind::Fhir => "fhir",
            _ => "dicomweb",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Success,
    /// Partly done: sub-operations failed, or a STOW-RS stored only some parts.
    Warning,
    Failure,
    /// The requester went away before the response was complete.
    Aborted,
}

impl Outcome {
    /// Classify a final DIMSE status (PS3.7 Annex C).
    pub fn from_dimse_status(status: u16) -> Self {
        match status {
            0x0000 => Outcome::Success,
            0x0001 | 0x0107 | 0x0116 => Outcome::Warning,
            s if s & 0xF000 == 0xB000 => Outcome::Warning,
            _ => Outcome::Failure,
        }
    }

    /// Classify an HTTP status. STOW-RS answers 202 when only some instances
    /// were stored, which is a partial success rather than an acceptance.
    pub fn from_http_status(status: u16, kind: OpKind) -> Self {
        match status {
            202 if kind == OpKind::Stow => Outcome::Warning,
            200..=299 => Outcome::Success,
            _ => Outcome::Failure,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Outcome::Success => "success",
            Outcome::Warning => "warning",
            Outcome::Failure => "failure",
            Outcome::Aborted => "aborted",
        }
    }

    fn completed(self) -> bool {
        matches!(self, Outcome::Success | Outcome::Warning)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssocOutcome {
    /// A-RELEASE from the peer — or, outbound, answered by it.
    Released,
    /// A-ABORT from the peer.
    PeerAborted,
    /// The gateway aborted after a receive error.
    Aborted,
    /// No inbound data within the idle window.
    IdleTimeout,
    /// Established, then aborted because the caller is not in `allowed_callers`.
    Refused,
    /// Turned away with A-ASSOCIATE-RJ (transient, local limit exceeded)
    /// because `max_associations` or the per-peer cap was reached.
    LimitReached,
    /// A-ASSOCIATE never completed (rejected, TLS failure, garbage).
    NegotiationFailed,
    /// Outbound: the peer kept answering A-ASSOCIATE-RJ (transient) — at its
    /// association limit — until the gateway gave up.
    PeerBusy,
}

impl AssocOutcome {
    fn id(self) -> &'static str {
        match self {
            AssocOutcome::Released => "released",
            AssocOutcome::PeerAborted => "peer_aborted",
            AssocOutcome::Aborted => "aborted",
            AssocOutcome::IdleTimeout => "idle_timeout",
            AssocOutcome::Refused => "refused",
            AssocOutcome::LimitReached => "limit_reached",
            AssocOutcome::NegotiationFailed => "negotiation_failed",
            AssocOutcome::PeerBusy => "peer_busy",
        }
    }
}
