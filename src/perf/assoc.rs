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
//! [`AssocMeter`], which times one DIMSE association.

use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};

use super::{
    meter::{micros, OpMeter},
    recorder::{AssocPurpose, AssocRecord, OpDone, PerfRecorder},
    AssocOutcome, OpKind, Outcome,
};
use crate::telemetry::{ChildSpan, FinishedAssociation};

/// Timing for one DIMSE association, recorded when it is dropped.
///
/// Dropping is what records it, so every way out of the connection handler —
/// an early return, a `?`, a panic unwinding — still leaves a row.
///
/// Inbound associations carry operations, each filed with [`Self::record`].
/// Outbound ones — those the DIMSE backend opens for an operation, and the
/// C-STORE associations a C-MOVE or SEND-RS opens to its destination — count
/// their C-STOREs with [`Self::stored`]; those are part of the operation that
/// opened them, not operations of their own.
pub struct AssocMeter {
    perf: Arc<PerfRecorder>,
    id: u64,
    pub(super) outbound: Option<AssocPurpose>,
    via: &'static str,
    started: Instant,
    started_wall: SystemTime,
    peer_addr: String,
    peer_aet: String,
    setup: Option<Duration>,
    ops: u32,
    instances: u64,
    bytes: u64,
    outcome: AssocOutcome,
    /// The operation it was opened for, when that is traced.
    span: Option<ChildSpan>,
}

impl AssocMeter {
    pub fn start(perf: Arc<PerfRecorder>, id: u64, peer_addr: String, via: &'static str) -> Self {
        Self {
            perf,
            id,
            outbound: None,
            via,
            started: Instant::now(),
            started_wall: SystemTime::now(),
            peer_addr,
            peer_aet: String::new(),
            setup: None,
            ops: 0,
            instances: 0,
            bytes: 0,
            outcome: AssocOutcome::NegotiationFailed,
            span: None,
        }
    }

    /// An association the gateway is about to request from `peer_aet` at
    /// `peer_addr`; its setup runs until A-ASSOCIATE-AC is received.
    pub fn outbound(
        perf: Arc<PerfRecorder>,
        id: u64,
        peer_addr: String,
        peer_aet: &str,
        purpose: AssocPurpose,
    ) -> Self {
        let mut meter = Self::start(perf, id, peer_addr, "dimse");
        meter.outbound = Some(purpose);
        meter.peer_aet = peer_aet.to_string();
        meter
    }

    /// Show the association in the trace of the operation it is opened for.
    pub fn part_of(mut self, meter: &OpMeter) -> Self {
        self.span = meter.0.trace.get().and_then(|t| t.child("destination_association", self.started_wall));
        self
    }

    /// A-ASSOCIATE-AC sent (inbound) or received (outbound). Until a clean end
    /// is reported the association counts as aborted.
    pub fn established(&mut self, peer_aet: &str) {
        self.setup = Some(self.started.elapsed());
        self.peer_aet = peer_aet.to_string();
        self.outcome = AssocOutcome::Aborted;
    }

    pub fn set_outcome(&mut self, outcome: AssocOutcome) {
        self.outcome = outcome;
    }

    /// One DIMSE operation driven on an association the backend opened, with
    /// the instances and dataset bytes it carried either way.
    pub fn carried(&mut self, instances: u64, bytes: u64) {
        self.ops = self.ops.saturating_add(1);
        self.instances += instances;
        self.bytes += bytes;
    }

    /// One C-STORE answered on an outbound association, with the bytes sent
    /// when the destination stored the instance.
    pub fn stored(&mut self, bytes: Option<u64>) {
        self.ops = self.ops.saturating_add(1);
        if let Some(bytes) = bytes {
            self.instances += 1;
            self.bytes += bytes;
        }
    }

    /// File one finished operation on this association.
    pub fn record(&mut self, meter: &OpMeter, kind: OpKind, status: u16) {
        self.ops = self.ops.saturating_add(1);
        self.instances += meter.instance_count();
        self.bytes += meter.byte_count();
        self.perf.record_op_from(
            meter,
            OpDone {
                kind,
                outcome: Outcome::from_dimse_status(status),
                status: Some(status),
                via: self.via,
                peer: self.peer_aet.clone(),
                assoc_id: Some(self.id),
            },
            Some(&self.peer_addr),
        );
    }
}

impl Drop for AssocMeter {
    fn drop(&mut self) {
        let total = self.started.elapsed();
        if let Some(span) = self.span.take() {
            span.finish_association(
                &FinishedAssociation {
                    id: self.id,
                    outcome: self.outcome.id(),
                    setup_us: self.setup.map(micros),
                    instances: self.instances,
                    bytes: self.bytes,
                },
                self.started_wall + total,
            );
        }
        self.perf.record_assoc(AssocRecord {
            seq: 0,
            assoc_id: self.id,
            outbound: self.outbound,
            peer_aet: std::mem::take(&mut self.peer_aet),
            peer_addr: std::mem::take(&mut self.peer_addr),
            started: self.started_wall,
            total_us: micros(total),
            setup_us: self.setup.map(micros),
            ops: self.ops,
            instances: self.instances,
            bytes: self.bytes,
            outcome: self.outcome,
        });
    }
}

/// What a backend needs to file the associations it opens: the recorder they
/// go to, and the gateway's association-id sequence, so their ids are told
/// apart from the inbound ones.
///
/// A default one records nothing, which is what the startup probe and the
/// tests use.
#[derive(Clone, Default)]
pub struct OutboundAssocs(Option<Arc<(Arc<PerfRecorder>, Arc<AtomicU64>)>>);

impl OutboundAssocs {
    pub fn new(perf: Arc<PerfRecorder>, next_id: Arc<AtomicU64>) -> Self {
        Self(Some(Arc::new((perf, next_id))))
    }

    /// The recorder these associations are filed with.
    pub fn recorder(&self) -> Option<&Arc<PerfRecorder>> {
        self.0.as_deref().map(|(perf, _)| perf)
    }

    /// A meter for an association about to be requested from `peer_aet` at
    /// `peer_addr`. Dropping it files the row, so every way out of the drive
    /// leaves one.
    pub fn start(&self, peer_addr: String, peer_aet: &str) -> Option<AssocMeter> {
        let (perf, next_id) = self.0.as_deref()?;
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        Some(AssocMeter::outbound(
            Arc::clone(perf),
            id,
            peer_addr,
            peer_aet,
            AssocPurpose::Backend,
        ))
    }
}
