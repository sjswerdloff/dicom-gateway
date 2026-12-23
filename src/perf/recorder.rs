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
//! Records of finished work and the [`PerfRecorder`] that keeps them.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::{Instant, SystemTime},
};

use dicom_gateway::snapshot::{
    ArchivePhasesDto, AssocRecordDto, AssocSummaryDto, DicomWebPhasesDto, DimsePhasesDto, OpRecordDto,
    OpRequestsDto, OpSummaryDto, PerfKindDto, PerfReportDto, RequestSummaryDto, SopClassCountDto,
};

use super::{
    meter::{micros, sop_class_name, unix_ms, Details, OpMeter, Phase, UNSET},
    request::{RankedRow, RequestKind, RequestRow, RequestRows, RequestSample},
    stats::{AssocStats, Client, ClientId, Merge, OpStats, RequestStats, Windowed, WINDOW_MINUTES},
    AssocOutcome, OpKind, Outcome,
};
use crate::telemetry::{Instruments, Operation};

/// Recent operations kept per client for the table and the chart, so a busy
/// client cannot push a quiet one's operations out.
pub(super) const MAX_CLIENT_OPS: usize = 200;
/// Clients held at once; a new one beyond it pushes out the one that has
/// gone longest without an operation.
pub(super) const MAX_CLIENTS: usize = 32;

/// Recent associations kept for their table.
const MAX_ASSOCS: usize = 500;

/// Request rows held across every operation in the ring; beyond it the oldest
/// operations lose theirs.
pub(super) const MAX_HELD_ROWS: usize = 20_000;

/// How a finished operation is filed.
pub struct OpDone {
    pub kind: OpKind,
    pub outcome: Outcome,
    /// Final DIMSE or HTTP status, where there is one.
    pub status: Option<u16>,
    /// Backend that served it: `archive`, `dicomweb` or `dimse`.
    pub via: &'static str,
    /// AE title or address of the requester (for SEND-RS, the destination).
    pub peer: String,
    pub assoc_id: Option<u64>,
}

// ── Records ───────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub(super) struct OpRecord {
    pub(super) seq: u64,
    /// [`ClientId::id`] of the client it belongs to.
    client: String,
    pub(super) kind: OpKind,
    via: &'static str,
    peer: String,
    assoc_id: Option<u64>,
    started: SystemTime,
    pub(super) total_us: u64,
    pub(super) receive_us: u64,
    pub(super) backend_us: u64,
    pub(super) delivery_us: u64,
    /// Pipeline script hooks, when a pipeline ran for the operation.
    pub(super) script_us: Option<u64>,
    pub(super) first_us: Option<u64>,
    pub(super) instances: u64,
    pub(super) bytes: u64,
    pub(super) outcome: Outcome,
    status: Option<u16>,
    details: Details,
    /// `[database, files, thread wait, pickup]` in microseconds, when the
    /// archive timed them.
    pub(super) archive: Option<[u64; 4]>,
    /// When the DICOMweb backend timed requests for it.
    pub(super) dicomweb: Option<DicomWebTiming>,
    /// When the DIMSE backend timed associations for it.
    pub(super) dimse: Option<DimseTiming>,
    /// Its backend request rows, until evicted.
    requests: Option<Box<RequestRows>>,
    rows_evicted: bool,
}

/// The DICOMweb backend's phases and counters for one operation.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DicomWebTiming {
    /// In [`Self::PHASES`] order, then pickup.
    pub(super) phases_us: [u64; 7],
    pub(super) requests: u64,
    retries: u64,
    bytes_in: u64,
    bytes_out: u64,
}

impl DicomWebTiming {
    const PHASES: [Phase; 6] =
        [Phase::Pool, Phase::Server, Phase::Upload, Phase::Download, Phase::Decode, Phase::Retry];

    fn of(meter: &OpMeter) -> Self {
        let m = &meter.0;
        let mut phases_us = [0; 7];
        for (us, phase) in phases_us.iter_mut().zip(Self::PHASES) {
            *us = meter.phase_total(phase);
        }
        phases_us[6] = m.resume_us.load(Ordering::Relaxed);
        Self {
            phases_us,
            requests: m.requests.load(Ordering::Relaxed),
            retries: m.retries.load(Ordering::Relaxed),
            bytes_in: m.bytes_in.load(Ordering::Relaxed),
            bytes_out: m.bytes_out.load(Ordering::Relaxed),
        }
    }

    fn to_dto(self) -> DicomWebPhasesDto {
        let [pool_us, server_us, upload_us, download_us, decode_us, retry_us, resume_us] = self.phases_us;
        DicomWebPhasesDto {
            pool_us,
            server_us,
            upload_us,
            download_us,
            decode_us,
            retry_us,
            resume_us,
            requests: self.requests,
            retries: self.retries,
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
        }
    }
}

/// The DIMSE backend's phases and counters for one operation.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DimseTiming {
    /// In [`Self::PHASES`] order, then pickup.
    pub(super) phases_us: [u64; 6],
    pub(super) associations: u64,
    instances: u64,
    bytes_in: u64,
    bytes_out: u64,
}

impl DimseTiming {
    const PHASES: [Phase; 5] =
        [Phase::Permit, Phase::Associate, Phase::Wait, Phase::Stream, Phase::Send];

    fn of(meter: &OpMeter) -> Self {
        let m = &meter.0;
        let mut phases_us = [0; 6];
        for (us, phase) in phases_us.iter_mut().zip(Self::PHASES) {
            *us = meter.phase_total(phase);
        }
        phases_us[5] = m.resume_us.load(Ordering::Relaxed);
        Self {
            phases_us,
            associations: m.requests.load(Ordering::Relaxed),
            instances: m.instances.load(Ordering::Relaxed),
            bytes_in: m.bytes_in.load(Ordering::Relaxed),
            bytes_out: m.bytes_out.load(Ordering::Relaxed),
        }
    }

    fn to_dto(self) -> DimsePhasesDto {
        let [permit_us, associate_us, wait_us, stream_us, send_us, resume_us] = self.phases_us;
        DimsePhasesDto {
            permit_us,
            associate_us,
            wait_us,
            stream_us,
            send_us,
            resume_us,
            associations: self.associations,
            instances: self.instances,
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
        }
    }
}

impl OpRecord {
    /// Whatever is not receiving, backend, delivery or script: decoding,
    /// transcoding, encoding, scheduling.
    pub(super) fn gateway_us(&self) -> u64 {
        self.total_us
            .saturating_sub(self.receive_us)
            .saturating_sub(self.backend_us)
            .saturating_sub(self.delivery_us)
            .saturating_sub(self.script_us.unwrap_or(0))
    }

    fn to_dto(&self) -> OpRecordDto {
        OpRecordDto {
            seq: self.seq,
            client: self.client.clone(),
            kind: self.kind.id().to_string(),
            label: self.kind.label().to_string(),
            protocol: self.kind.protocol().to_string(),
            via: self.via.to_string(),
            peer: self.peer.clone(),
            assoc_id: self.assoc_id,
            unix_ms: unix_ms(self.started),
            total_us: self.total_us,
            receive_us: self.receive_us,
            backend_us: self.backend_us,
            delivery_us: self.delivery_us,
            script_us: self.script_us,
            gateway_us: self.gateway_us(),
            first_us: self.first_us,
            instances: self.instances,
            bytes: self.bytes,
            outcome: self.outcome.id().to_string(),
            status: self.status,
            archive: self.archive.map(|[db_us, file_us, queue_us, resume_us]| ArchivePhasesDto {
                db_us,
                file_us,
                queue_us,
                resume_us,
            }),
            dicomweb: self.dicomweb.map(DicomWebTiming::to_dto),
            dimse: self.dimse.map(DimseTiming::to_dto),
            request_rows: self.requests.as_ref().map_or(0, |r| r.rows.len() as u32),
            rows_evicted: self.rows_evicted,
            study_uid: self.details.study_uid.clone(),
            series_uid: self.details.series_uid.clone(),
            sop_instance_uid: self.details.requested_instance.clone().or_else(|| {
                (self.instances == 1).then(|| self.details.first_instance.clone()).flatten()
            }),
            sop_classes: self
                .details
                .sop_classes
                .iter()
                .map(|(uid, count)| SopClassCountDto {
                    uid: uid.clone(),
                    name: sop_class_name(uid),
                    count: *count,
                })
                .collect(),
        }
    }
}

/// What an association the gateway opened was for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssocPurpose {
    /// Opened by the DIMSE backend to serve one operation.
    Backend,
    /// A C-STORE association to a C-MOVE or SEND-RS destination.
    Destination,
}

impl AssocPurpose {
    fn id(self) -> &'static str {
        match self {
            AssocPurpose::Backend => "backend",
            AssocPurpose::Destination => "destination",
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct AssocRecord {
    pub(super) seq: u64,
    pub(super) assoc_id: u64,
    /// Opened by the gateway rather than accepted from a peer; then `purpose`
    /// says what for.
    pub(super) outbound: Option<AssocPurpose>,
    pub(super) peer_aet: String,
    pub(super) peer_addr: String,
    pub(super) started: SystemTime,
    pub(super) total_us: u64,
    pub(super) setup_us: Option<u64>,
    pub(super) ops: u32,
    pub(super) instances: u64,
    pub(super) bytes: u64,
    pub(super) outcome: AssocOutcome,
}

impl AssocRecord {
    fn to_dto(&self) -> AssocRecordDto {
        AssocRecordDto {
            seq: self.seq,
            assoc_id: self.assoc_id,
            direction: if self.outbound.is_some() { "out" } else { "in" }.to_string(),
            purpose: self.outbound.map(AssocPurpose::id).unwrap_or_default().to_string(),
            peer_aet: self.peer_aet.clone(),
            peer_addr: self.peer_addr.clone(),
            unix_ms: unix_ms(self.started),
            total_us: self.total_us,
            setup_us: self.setup_us,
            ops: self.ops,
            instances: self.instances,
            bytes: self.bytes,
            outcome: self.outcome.id().to_string(),
        }
    }
}

// ── Recorder ──────────────────────────────────────────────────────────────────

pub(super) struct KindEntry {
    via: &'static str,
    pub(super) stats: Windowed<OpStats>,
}

impl KindEntry {
    fn record(entries: &mut HashMap<OpKind, KindEntry>, minute: u64, record: &OpRecord) {
        let entry = entries.entry(record.kind).or_insert_with(|| KindEntry {
            via: record.via,
            stats: Windowed::default(),
        });
        entry.via = record.via;
        entry.stats.record(minute, |s| s.add(record));
    }
}

pub(super) struct Inner {
    /// Bumped by [`PerfRecorder::reset`], so a page holding rows from before
    /// knows to drop them rather than mixing two runs.
    generation: u64,
    since: SystemTime,
    next_op_seq: u64,
    next_assoc_seq: u64,
    /// By [`ClientId::id`]; each keeps its own recent operations.
    clients: HashMap<String, Client>,
    clients_dropped: u64,
    assocs: VecDeque<AssocRecord>,
    kinds: HashMap<OpKind, KindEntry>,
    assoc_stats: Windowed<AssocStats>,
    /// Kept apart: the gateway's own C-STORE associations say nothing about
    /// how its peers use it.
    out_assoc_stats: Windowed<AssocStats>,
    request_stats: HashMap<RequestKind, Windowed<RequestStats>>,
    /// Request rows held by the clients' operations — see [`MAX_HELD_ROWS`].
    pub(super) held_rows: usize,
    /// Operations filed with request rows, oldest first, as `(seq, client)`:
    /// the order [`Self::evict_rows`] takes them in. An entry whose operation
    /// has left since is skipped, and pruned by [`Self::prune_with_rows`].
    pub(super) with_rows: VecDeque<(u64, String)>,
}

impl Inner {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            since: SystemTime::now(),
            next_op_seq: 1,
            next_assoc_seq: 1,
            clients: HashMap::new(),
            clients_dropped: 0,
            assocs: VecDeque::new(),
            kinds: HashMap::new(),
            assoc_stats: Windowed::default(),
            out_assoc_stats: Windowed::default(),
            request_stats: HashMap::new(),
            held_rows: 0,
            with_rows: VecDeque::new(),
        }
    }

    /// Forget the clients that have gone longest without an operation until
    /// there is room for one more.
    fn make_room_for_client(&mut self) {
        while self.clients.len() >= MAX_CLIENTS {
            let Some(idle) = self.clients.iter().min_by_key(|(_, c)| c.last_seq).map(|(id, _)| id.clone())
            else {
                break;
            };
            if let Some(client) = self.clients.remove(&idle) {
                self.held_rows -= client.ops.iter().map(held).sum::<usize>();
                self.clients_dropped += 1;
            }
        }
    }

    /// Take rows from the oldest operations until at most `MAX_HELD_ROWS`
    /// are held. Their phases and counters stay.
    fn evict_rows(&mut self) {
        while self.held_rows > MAX_HELD_ROWS {
            let Some((seq, client)) = self.with_rows.pop_front() else { break };
            let freed = self.clients.get_mut(&client).and_then(|c| c.op_mut(seq)).and_then(|op| {
                let rows = op.requests.take()?;
                op.rows_evicted = true;
                Some(rows.rows.len())
            });
            self.held_rows -= freed.unwrap_or(0);
        }
    }

    /// Drop the entries of `with_rows` whose operation has left, once they
    /// could outnumber the operations held — otherwise, with the row budget
    /// never reached, they would pile up for as long as the gateway runs.
    fn prune_with_rows(&mut self) {
        if self.with_rows.len() <= 2 * MAX_CLIENTS * MAX_CLIENT_OPS {
            return;
        }
        let clients = &self.clients;
        self.with_rows.retain(|(seq, client)| {
            clients.get(client).and_then(|c| c.op(*seq)).is_some_and(|op| op.requests.is_some())
        });
    }
}

fn held(record: &OpRecord) -> usize {
    record.requests.as_ref().map_or(0, |r| r.rows.len())
}

/// Per operation kind, merged over `entries`, in the summary table's order.
fn summarise<'a>(
    entries: impl Iterator<Item = &'a HashMap<OpKind, KindEntry>>,
    minute: u64,
) -> Vec<OpSummaryDto> {
    let mut merged: BTreeMap<OpKind, (&'static str, OpStats, OpStats)> = BTreeMap::new();
    for kinds in entries {
        for (kind, entry) in kinds {
            let (_, recent, total) =
                merged.entry(*kind).or_insert_with(|| (entry.via, OpStats::default(), OpStats::default()));
            recent.merge(&entry.stats.recent(minute));
            total.merge(&entry.stats.total);
        }
    }
    merged
        .into_iter()
        .map(|(kind, (via, recent, total))| OpSummaryDto {
            kind: kind.id().to_string(),
            label: kind.label().to_string(),
            protocol: kind.protocol().to_string(),
            via: via.to_string(),
            recent: recent.to_dto(),
            total: total.to_dto(),
        })
        .collect()
}

/// Export one finished operation and its backend requests, and end its trace.
fn export_op(to: &Instruments, meter: &OpMeter, record: &OpRecord, samples: &[RequestSample], retries: u64) {
    let operation = Operation {
        operation: record.kind.id(),
        backend: record.via,
        outcome: record.outcome.id(),
        // Elsewhere `peer` is an address or a destination.
        calling_aet: record.assoc_id.map(|_| record.peer.as_str()),
        total_us: record.total_us,
        phases_us: [
            ("receive", record.receive_us),
            ("backend", record.backend_us),
            ("delivery", record.delivery_us),
            ("script", record.script_us.unwrap_or(0)),
            ("gateway", record.gateway_us()),
        ],
        instances: record.instances,
        bytes: record.bytes,
        retries,
        association: record.assoc_id,
        status: record.status,
        first_us: record.first_us,
        archive_us: record
            .archive
            .map(|[db, file, queue, pickup]| [("database", db), ("file", file), ("queue", queue), ("pickup", pickup)]),
    };
    to.operation(&operation);
    if let Some(trace) = meter.0.trace.get() {
        trace.finish(&operation, to.peer_label, meter.wall(record.total_us));
    }
    for sample in samples {
        to.backend_request(sample.kind.id(), sample.outcome.id(), sample.total_us);
    }
}

/// In-memory store of finished measurements. One short lock per finished
/// operation or association; nothing on the path of work still in flight.
pub struct PerfRecorder {
    epoch: Instant,
    /// Per [`OpKind::index`]: whether that kind is recorded at all. Atomics,
    /// because the HTTP layer asks before every request.
    recorded: [AtomicBool; OpKind::ALL.len()],
    /// Per [`OpKind::index`]: switched off by `[performance] exclude`.
    excluded_in_config: [AtomicBool; OpKind::ALL.len()],
    inner: Mutex<Inner>,
    /// The backend's retrieve cache, reported with the aggregates.
    retrieve_cache: std::sync::OnceLock<std::sync::Weak<crate::backend::RetrieveCache>>,
    /// Where measurements are exported to as well, when `[otel]` is on.
    telemetry: std::sync::OnceLock<Instruments>,
}

impl Default for PerfRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl PerfRecorder {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            recorded: std::array::from_fn(|_| AtomicBool::new(true)),
            excluded_in_config: std::array::from_fn(|_| AtomicBool::new(false)),
            inner: Mutex::new(Inner::new(0)),
            retrieve_cache: std::sync::OnceLock::new(),
            telemetry: std::sync::OnceLock::new(),
        }
    }

    /// Report `cache`'s state with every report from now on.
    pub fn watch_retrieve_cache(&self, cache: &Arc<crate::backend::RetrieveCache>) {
        let _ = self.retrieve_cache.set(Arc::downgrade(cache));
    }

    /// Feed `instruments` with every measurement from now on.
    pub fn export_to(&self, instruments: Instruments) {
        let _ = self.telemetry.set(instruments);
    }

    /// The exported metrics, for work that is not an operation; `None` when
    /// nothing is exported.
    pub fn telemetry(&self) -> Option<&Instruments> {
        self.telemetry.get()
    }

    /// Start the trace of the operation `meter` times, when traces are
    /// exported and `kind` is recorded. `headers` are those of an HTTP
    /// request. Call it before the operation reaches the backend, whose
    /// requests join the trace.
    pub fn trace(&self, meter: &OpMeter, kind: OpKind, headers: Option<&axum::http::HeaderMap>) {
        if let Some(traces) = self.telemetry.get().and_then(|t| t.traces.as_ref())
            && self.is_recorded(kind)
        {
            meter.0.trace.get_or_init(|| traces.operation(kind.id(), meter.0.started_wall, headers));
        }
    }

    /// Apply `[performance] exclude` at startup. Returns the entries that name
    /// no operation kind, for the caller to warn about.
    pub fn configure(&self, exclude: &[String]) -> Vec<String> {
        let mut unknown = Vec::new();
        for id in exclude {
            match OpKind::from_id(id.trim()) {
                Some(kind) => {
                    self.recorded[kind.index()].store(false, Ordering::Relaxed);
                    self.excluded_in_config[kind.index()].store(true, Ordering::Relaxed);
                }
                None => unknown.push(id.clone()),
            }
        }
        unknown
    }

    pub fn is_recorded(&self, kind: OpKind) -> bool {
        self.recorded[kind.index()].load(Ordering::Relaxed)
    }

    /// Switch recording of one kind until the next restart. Measurements
    /// already taken are kept.
    pub fn set_recorded(&self, kind: OpKind, recorded: bool) {
        self.recorded[kind.index()].store(recorded, Ordering::Relaxed);
    }

    fn minute(&self) -> u64 {
        self.epoch.elapsed().as_secs() / 60
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Close `meter` now and file it.
    pub fn record_op(&self, meter: &OpMeter, done: OpDone) {
        self.record_op_from(meter, done, None);
    }

    /// [`Self::record_op`] for an operation on an association from `addr`,
    /// remembered for its AE title.
    pub(super) fn record_op_from(&self, meter: &OpMeter, done: OpDone, addr: Option<&str>) {
        if !self.is_recorded(done.kind) {
            return;
        }
        let who = ClientId::of(done.kind, &done.peer, addr);
        let m = &meter.0;
        let first_us = m.first_us.load(Ordering::Relaxed);
        let log = std::mem::take(&mut *m.request_log.lock().unwrap_or_else(PoisonError::into_inner));
        let requests = (!log.rows.is_empty()).then(|| {
            let mut rows: Vec<RequestRow> = log.rows.into_iter().map(|Reverse(RankedRow(row))| row).collect();
            rows.sort_by_key(|row| row.queued_us);
            Box::new(RequestRows { rows, rows_dropped: log.rows_dropped })
        });
        let record = OpRecord {
            seq: 0,
            client: String::new(),
            kind: done.kind,
            via: done.via,
            peer: done.peer,
            assoc_id: done.assoc_id,
            started: m.started_wall,
            total_us: micros(meter.elapsed()),
            receive_us: m.receive_us.load(Ordering::Relaxed),
            backend_us: m.backend_us.load(Ordering::Relaxed),
            delivery_us: meter.delivery_total(),
            script_us: m.scripted.load(Ordering::Relaxed).then(|| m.script_us.load(Ordering::Relaxed)),
            first_us: (first_us != UNSET).then_some(first_us),
            instances: m.instances.load(Ordering::Relaxed),
            bytes: m.bytes.load(Ordering::Relaxed),
            outcome: if m.failed.load(Ordering::Relaxed) && done.outcome.completed() {
                Outcome::Failure
            } else {
                done.outcome
            },
            status: done.status,
            details: std::mem::take(&mut *meter.details()),
            archive: m.phased.load(Ordering::Relaxed).then(|| {
                [
                    meter.phase_total(Phase::Db),
                    meter.phase_total(Phase::File),
                    meter.phase_total(Phase::Queue),
                    m.resume_us.load(Ordering::Relaxed),
                ]
            }),
            dicomweb: m.relayed.load(Ordering::Relaxed).then(|| DicomWebTiming::of(meter)),
            dimse: m.dimse.load(Ordering::Relaxed).then(|| DimseTiming::of(meter)),
            requests,
            rows_evicted: false,
        };
        if let Some(t) = self.telemetry.get() {
            export_op(t, meter, &record, &log.samples, m.retries.load(Ordering::Relaxed));
        }
        self.push_op(record, &log.samples, who);
    }

    fn push_op(&self, mut record: OpRecord, samples: &[RequestSample], who: ClientId) {
        let minute = self.minute();
        let mut guard = self.lock();
        let inner = &mut *guard;
        record.seq = inner.next_op_seq;
        inner.next_op_seq += 1;
        record.client = who.id.clone();

        KindEntry::record(&mut inner.kinds, minute, &record);
        for sample in samples {
            inner
                .request_stats
                .entry(sample.kind)
                .or_default()
                .record(minute, |s| s.add(sample));
        }

        if !inner.clients.contains_key(&who.id) {
            inner.make_room_for_client();
        }
        let client = inner.clients.entry(who.id.clone()).or_insert_with(|| Client::new(&who));
        client.saw(&record, who.addr);
        KindEntry::record(&mut client.kinds, minute, &record);
        if client.ops.len() >= MAX_CLIENT_OPS
            && let Some(old) = client.ops.pop_front()
        {
            inner.held_rows -= held(&old);
        }
        let rows = held(&record);
        if rows > 0 {
            inner.held_rows += rows;
            inner.with_rows.push_back((record.seq, who.id));
        }
        client.ops.push_back(record);
        inner.prune_with_rows();
        inner.evict_rows();
    }

    /// The backend request rows of operation `seq`, while it is held and the
    /// measurements have not been reset since `generation`.
    pub fn op_requests(&self, seq: u64, generation: u64) -> Option<OpRequestsDto> {
        let inner = self.lock();
        if generation != inner.generation {
            return None;
        }
        let op = inner.clients.values().find_map(|c| c.op(seq))?;
        Some(OpRequestsDto {
            requests: op
                .dicomweb
                .map_or(0, |dw| dw.requests)
                .max(op.dimse.map_or(0, |d| d.associations)),
            rows_dropped: op.requests.as_ref().map_or(0, |r| r.rows_dropped),
            rows_evicted: op.rows_evicted,
            rows: op
                .requests
                .as_ref()
                .map(|r| r.rows.iter().map(RequestRow::to_dto).collect())
                .unwrap_or_default(),
        })
    }

    pub(super) fn record_assoc(&self, mut record: AssocRecord) {
        if let Some(t) = self.telemetry.get() {
            t.association(record.outbound.map(AssocPurpose::id), record.outcome.id(), record.total_us);
        }
        let minute = self.minute();
        let mut inner = self.lock();
        record.seq = inner.next_assoc_seq;
        inner.next_assoc_seq += 1;
        let stats = if record.outbound.is_some() {
            &mut inner.out_assoc_stats
        } else {
            &mut inner.assoc_stats
        };
        stats.record(minute, |s| s.add(&record));
        if inner.assocs.len() >= MAX_ASSOCS {
            inner.assocs.pop_front();
        }
        inner.assocs.push_back(record);
    }

    /// Forget everything measured so far.
    pub fn reset(&self) {
        let mut inner = self.lock();
        let generation = inner.generation + 1;
        *inner = Inner::new(generation);
    }

    /// [`Self::report_for`] every client.
    pub fn report(&self, since_op_seq: u64, since_assoc_seq: u64, generation: u64) -> PerfReportDto {
        self.report_for(since_op_seq, since_assoc_seq, generation, &[])
    }

    /// Records newer than the cursors plus the current aggregates, the
    /// operation summary merged over `clients` — or of every client, when
    /// `clients` is empty. Ids of clients not held count for nothing.
    ///
    /// Cursors from another generation are ignored: the client is holding rows
    /// from before a reset and gets the whole current set instead.
    pub fn report_for(
        &self,
        since_op_seq: u64,
        since_assoc_seq: u64,
        generation: u64,
        clients: &[String],
    ) -> PerfReportDto {
        let minute = self.minute();
        let inner = self.lock();
        let (since_op_seq, since_assoc_seq) = if generation == inner.generation {
            (since_op_seq, since_assoc_seq)
        } else {
            (0, 0)
        };

        let mut ops: Vec<&OpRecord> = inner
            .clients
            .values()
            .flat_map(|c| c.ops.iter().filter(|r| r.seq > since_op_seq))
            .collect();
        ops.sort_unstable_by_key(|r| r.seq);

        let op_summary = if clients.is_empty() {
            summarise(std::iter::once(&inner.kinds), minute)
        } else {
            summarise(clients.iter().filter_map(|id| inner.clients.get(id)).map(|c| &c.kinds), minute)
        };

        PerfReportDto {
            generation: inner.generation,
            since_unix_ms: unix_ms(inner.since),
            now_unix_ms: unix_ms(SystemTime::now()),
            window_secs: WINDOW_MINUTES * 60,
            op_seq: inner.next_op_seq - 1,
            assoc_seq: inner.next_assoc_seq - 1,
            ops: ops.into_iter().map(OpRecord::to_dto).collect(),
            assocs: inner
                .assocs
                .iter()
                .filter(|r| r.seq > since_assoc_seq)
                .map(AssocRecord::to_dto)
                .collect(),
            op_summary,
            clients: inner.clients.iter().map(|(id, c)| c.to_dto(id, minute)).collect(),
            ops_per_client: MAX_CLIENT_OPS as u64,
            clients_dropped: inner.clients_dropped,
            assoc_summary: AssocSummaryDto {
                recent: inner.assoc_stats.recent(minute).to_dto(),
                total: inner.assoc_stats.total.to_dto(),
            },
            out_assoc_summary: AssocSummaryDto {
                recent: inner.out_assoc_stats.recent(minute).to_dto(),
                total: inner.out_assoc_stats.total.to_dto(),
            },
            request_summary: {
                let mut kinds: Vec<_> = inner.request_stats.iter().collect();
                kinds.sort_by_key(|(kind, _)| **kind);
                kinds
                    .into_iter()
                    .map(|(kind, stats)| RequestSummaryDto {
                        kind: kind.id().to_string(),
                        label: kind.label().to_string(),
                        recent: stats.recent(minute).to_dto(),
                        total: stats.total.to_dto(),
                    })
                    .collect()
            },
            kinds: OpKind::ALL
                .into_iter()
                .map(|kind| PerfKindDto {
                    kind: kind.id().to_string(),
                    label: kind.label().to_string(),
                    protocol: kind.protocol().to_string(),
                    recorded: self.is_recorded(kind),
                    excluded_in_config: self.excluded_in_config[kind.index()].load(Ordering::Relaxed),
                })
                .collect(),
            retrieve_cache: self.retrieve_cache.get().and_then(std::sync::Weak::upgrade).map(|c| c.stats()),
        }
    }
}
