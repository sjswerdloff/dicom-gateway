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
//! Aggregates over finished work: histograms, sums over a window, and who
//! the work was for.

use std::{
    collections::{HashMap, VecDeque},
    time::SystemTime,
};

use dicom_gateway::snapshot::{
    AssocStatsDto, DicomWebMeansDto, DimseMeansDto, OpStatsDto, PerfClientDto, RequestStatsDto,
};

use super::{
    meter::{unix_ms, UNSET},
    recorder::{AssocRecord, KindEntry, OpRecord},
    request::{RequestOutcome, RequestSample},
    AssocOutcome, OpKind, Outcome,
};

/// Addresses remembered per AE title.
const MAX_CLIENT_ADDRS: usize = 8;

/// Length of the "recent" aggregate window, in one-minute slots.
pub(super) const WINDOW_MINUTES: u64 = 5;

// ── Histogram ─────────────────────────────────────────────────────────────────

/// Buckets per doubling of the duration: each bucket is ≈ 9 % wide.
const SUB_BUCKETS: f64 = 8.0;
/// 40 octaves of microseconds: up to ≈ 12 days.
const BUCKETS: usize = 320;

/// Log-spaced latency histogram in microseconds, allocated on first use.
///
/// Counts are `u64` like `n`: a bucket that stopped counting while `n` went
/// on would leave the quantiles pointing past it, at the maximum.
#[derive(Clone, Default)]
pub(super) struct Histogram {
    counts: Vec<u64>,
    pub(super) n: u64,
}

impl Histogram {
    fn index(us: u64) -> usize {
        if us <= 1 {
            return 0;
        }
        (((us as f64).log2() * SUB_BUCKETS) as usize).min(BUCKETS - 1)
    }

    fn upper(i: usize) -> u64 {
        2f64.powf((i as f64 + 1.0) / SUB_BUCKETS).ceil() as u64
    }

    pub(super) fn add(&mut self, us: u64) {
        if self.counts.is_empty() {
            self.counts = vec![0; BUCKETS];
        }
        let i = Self::index(us);
        self.counts[i] = self.counts[i].saturating_add(1);
        self.n += 1;
    }

    fn merge(&mut self, other: &Histogram) {
        if other.n == 0 {
            return;
        }
        if self.counts.is_empty() {
            self.counts = vec![0; BUCKETS];
        }
        for (mine, theirs) in self.counts.iter_mut().zip(&other.counts) {
            *mine = mine.saturating_add(*theirs);
        }
        self.n += other.n;
    }

    /// The upper bound of the bucket holding quantile `q`, clamped to the
    /// exact maximum — so "p95 = X" reads "95 % finished within X".
    pub(super) fn quantile(&self, q: f64, max_us: u64) -> Option<u64> {
        if self.n == 0 {
            return None;
        }
        let rank = ((q * self.n as f64).ceil() as u64).clamp(1, self.n);
        let mut seen = 0u64;
        for (i, count) in self.counts.iter().enumerate() {
            seen += *count;
            if seen >= rank {
                return Some(Self::upper(i).min(max_us));
            }
        }
        Some(max_us)
    }
}

// ── Aggregates ────────────────────────────────────────────────────────────────

pub(super) trait Merge {
    fn merge(&mut self, other: &Self);
}

fn mean(sum: u64, n: u64) -> Option<u64> {
    (n > 0).then(|| sum / n)
}

/// Per-kind aggregate. Latency figures cover completed operations only
/// (success and warning); failures and aborts are counted, never averaged in.
#[derive(Clone, Default)]
pub(super) struct OpStats {
    ok: u64,
    warnings: u64,
    failed: u64,
    aborted: u64,
    hist: Histogram,
    max_us: u64,
    sum_us: u64,
    sum_receive_us: u64,
    sum_backend_us: u64,
    sum_delivery_us: u64,
    sum_gateway_us: u64,
    sum_first_us: u64,
    first_n: u64,
    instances: u64,
    bytes: u64,
    sum_db_us: u64,
    sum_file_us: u64,
    sum_queue_us: u64,
    sum_resume_us: u64,
    /// Completed operations the archive timed.
    phased_n: u64,
    sum_script_us: u64,
    /// Completed operations a pipeline script ran for.
    scripted_n: u64,
    /// Summed DICOMweb phases, in [`DicomWebTiming`] order, and requests.
    sum_dicomweb_us: [u64; 7],
    sum_requests: u64,
    /// Completed operations the DICOMweb backend timed.
    relayed_n: u64,
    /// Summed DIMSE phases, in [`DimseTiming`] order, and associations.
    sum_dimse_us: [u64; 6],
    sum_associations: u64,
    /// Completed operations the DIMSE backend timed.
    dimse_n: u64,
}

impl OpStats {
    pub(super) fn add(&mut self, r: &OpRecord) {
        match r.outcome {
            Outcome::Success => self.ok += 1,
            Outcome::Warning => self.warnings += 1,
            Outcome::Failure => self.failed += 1,
            Outcome::Aborted => self.aborted += 1,
        }
        if !r.outcome.completed() {
            return;
        }
        self.hist.add(r.total_us);
        self.max_us = self.max_us.max(r.total_us);
        self.sum_us += r.total_us;
        self.sum_receive_us += r.receive_us;
        self.sum_backend_us += r.backend_us;
        self.sum_delivery_us += r.delivery_us;
        self.sum_gateway_us += r.gateway_us();
        if let Some(first) = r.first_us {
            self.sum_first_us += first;
            self.first_n += 1;
        }
        self.instances += r.instances;
        self.bytes += r.bytes;
        if let Some([db, file, queue, resume]) = r.archive {
            self.sum_db_us += db;
            self.sum_file_us += file;
            self.sum_queue_us += queue;
            self.sum_resume_us += resume;
            self.phased_n += 1;
        }
        if let Some(us) = r.script_us {
            self.sum_script_us += us;
            self.scripted_n += 1;
        }
        if let Some(dw) = &r.dicomweb {
            for (sum, us) in self.sum_dicomweb_us.iter_mut().zip(dw.phases_us) {
                *sum += us;
            }
            self.sum_requests += dw.requests;
            self.relayed_n += 1;
        }
        if let Some(d) = &r.dimse {
            for (sum, us) in self.sum_dimse_us.iter_mut().zip(d.phases_us) {
                *sum += us;
            }
            self.sum_associations += d.associations;
            self.dimse_n += 1;
        }
    }

    pub(super) fn to_dto(&self) -> OpStatsDto {
        let n = self.hist.n;
        OpStatsDto {
            ok: self.ok,
            warnings: self.warnings,
            failed: self.failed,
            aborted: self.aborted,
            p50_us: self.hist.quantile(0.50, self.max_us),
            p95_us: self.hist.quantile(0.95, self.max_us),
            p99_us: self.hist.quantile(0.99, self.max_us),
            max_us: (n > 0).then_some(self.max_us),
            mean_us: mean(self.sum_us, n),
            mean_receive_us: mean(self.sum_receive_us, n),
            mean_backend_us: mean(self.sum_backend_us, n),
            mean_delivery_us: mean(self.sum_delivery_us, n),
            mean_gateway_us: mean(self.sum_gateway_us, n),
            mean_first_us: mean(self.sum_first_us, self.first_n),
            mean_db_us: mean(self.sum_db_us, self.phased_n),
            mean_file_us: mean(self.sum_file_us, self.phased_n),
            mean_queue_us: mean(self.sum_queue_us, self.phased_n),
            mean_resume_us: mean(self.sum_resume_us, self.phased_n),
            mean_script_us: mean(self.sum_script_us, self.scripted_n),
            dicomweb: (self.relayed_n > 0).then(|| {
                let [pool_us, server_us, upload_us, download_us, decode_us, retry_us, resume_us] =
                    self.sum_dicomweb_us.map(|sum| sum / self.relayed_n);
                DicomWebMeansDto {
                    pool_us,
                    server_us,
                    upload_us,
                    download_us,
                    decode_us,
                    retry_us,
                    resume_us,
                    requests: self.sum_requests as f64 / self.relayed_n as f64,
                }
            }),
            dimse: (self.dimse_n > 0).then(|| {
                let [permit_us, associate_us, wait_us, stream_us, send_us, resume_us] =
                    self.sum_dimse_us.map(|sum| sum / self.dimse_n);
                DimseMeansDto {
                    permit_us,
                    associate_us,
                    wait_us,
                    stream_us,
                    send_us,
                    resume_us,
                    associations: self.sum_associations as f64 / self.dimse_n as f64,
                }
            }),
            instances: self.instances,
            bytes: self.bytes,
            busy_us: self.sum_us,
        }
    }
}

impl Merge for OpStats {
    fn merge(&mut self, o: &Self) {
        self.ok += o.ok;
        self.warnings += o.warnings;
        self.failed += o.failed;
        self.aborted += o.aborted;
        self.hist.merge(&o.hist);
        self.max_us = self.max_us.max(o.max_us);
        self.sum_us += o.sum_us;
        self.sum_receive_us += o.sum_receive_us;
        self.sum_backend_us += o.sum_backend_us;
        self.sum_delivery_us += o.sum_delivery_us;
        self.sum_gateway_us += o.sum_gateway_us;
        self.sum_first_us += o.sum_first_us;
        self.first_n += o.first_n;
        self.sum_db_us += o.sum_db_us;
        self.sum_file_us += o.sum_file_us;
        self.sum_queue_us += o.sum_queue_us;
        self.sum_resume_us += o.sum_resume_us;
        self.phased_n += o.phased_n;
        self.sum_script_us += o.sum_script_us;
        self.scripted_n += o.scripted_n;
        for (sum, theirs) in self.sum_dicomweb_us.iter_mut().zip(o.sum_dicomweb_us) {
            *sum += theirs;
        }
        self.sum_requests += o.sum_requests;
        self.relayed_n += o.relayed_n;
        for (sum, theirs) in self.sum_dimse_us.iter_mut().zip(o.sum_dimse_us) {
            *sum += theirs;
        }
        self.sum_associations += o.sum_associations;
        self.dimse_n += o.dimse_n;
        self.instances += o.instances;
        self.bytes += o.bytes;
    }
}

/// Association aggregate. Durations cover associations that were established
/// and ended by the peer or the idle timer; refusals and failed negotiations
/// are counted only.
#[derive(Clone, Default)]
pub(super) struct AssocStats {
    released: u64,
    idle_timeout: u64,
    aborted: u64,
    failed: u64,
    hist: Histogram,
    max_us: u64,
    sum_us: u64,
    sum_setup_us: u64,
    ops: u64,
    instances: u64,
    bytes: u64,
}

impl AssocStats {
    pub(super) fn add(&mut self, r: &AssocRecord) {
        match r.outcome {
            AssocOutcome::Released => self.released += 1,
            AssocOutcome::IdleTimeout => self.idle_timeout += 1,
            AssocOutcome::PeerAborted | AssocOutcome::Aborted => self.aborted += 1,
            AssocOutcome::Refused
            | AssocOutcome::LimitReached
            | AssocOutcome::NegotiationFailed
            | AssocOutcome::PeerBusy => {
                self.failed += 1;
                return;
            }
        }
        self.hist.add(r.total_us);
        self.max_us = self.max_us.max(r.total_us);
        self.sum_us += r.total_us;
        self.sum_setup_us += r.setup_us.unwrap_or(0);
        self.ops += u64::from(r.ops);
        self.instances += r.instances;
        self.bytes += r.bytes;
    }

    pub(super) fn to_dto(&self) -> AssocStatsDto {
        let n = self.hist.n;
        AssocStatsDto {
            released: self.released,
            idle_timeout: self.idle_timeout,
            aborted: self.aborted,
            failed: self.failed,
            p50_us: self.hist.quantile(0.50, self.max_us),
            p95_us: self.hist.quantile(0.95, self.max_us),
            max_us: (n > 0).then_some(self.max_us),
            mean_us: mean(self.sum_us, n),
            mean_setup_us: mean(self.sum_setup_us, n),
            mean_ops: (n > 0).then(|| self.ops as f64 / n as f64),
            instances: self.instances,
            bytes: self.bytes,
        }
    }
}

impl Merge for AssocStats {
    fn merge(&mut self, o: &Self) {
        self.released += o.released;
        self.idle_timeout += o.idle_timeout;
        self.aborted += o.aborted;
        self.failed += o.failed;
        self.hist.merge(&o.hist);
        self.max_us = self.max_us.max(o.max_us);
        self.sum_us += o.sum_us;
        self.sum_setup_us += o.sum_setup_us;
        self.ops += o.ops;
        self.instances += o.instances;
        self.bytes += o.bytes;
    }
}

/// Per request kind of the DICOMweb backend. Durations cover requests that
/// were answered and read to the end — whatever their status — measured from
/// the first attempt, so a parallel download's wait for a connection is the
/// gateway's, not the backend's, and stays out.
#[derive(Clone, Default)]
pub(super) struct RequestStats {
    count: u64,
    failed: u64,
    aborted: u64,
    retried: u64,
    headers: Histogram,
    total: Histogram,
    max_headers_us: u64,
    max_us: u64,
    bytes_in: u64,
    bytes_out: u64,
    download_us: u64,
}

impl RequestStats {
    pub(super) fn add(&mut self, r: &RequestSample) {
        self.count += 1;
        match r.outcome {
            RequestOutcome::Ok => {}
            RequestOutcome::Failed => self.failed += 1,
            RequestOutcome::Aborted => self.aborted += 1,
        }
        if r.retried {
            self.retried += 1;
        }
        self.bytes_in += r.bytes_in;
        self.bytes_out += r.bytes_out;
        self.download_us += r.download_us;
        if r.headers_us == UNSET || r.outcome == RequestOutcome::Aborted {
            return;
        }
        self.headers.add(r.headers_us);
        self.max_headers_us = self.max_headers_us.max(r.headers_us);
        self.total.add(r.total_us);
        self.max_us = self.max_us.max(r.total_us);
    }

    pub(super) fn to_dto(&self) -> RequestStatsDto {
        RequestStatsDto {
            count: self.count,
            failed: self.failed,
            aborted: self.aborted,
            retried: self.retried,
            p50_headers_us: self.headers.quantile(0.50, self.max_headers_us),
            p95_headers_us: self.headers.quantile(0.95, self.max_headers_us),
            p50_us: self.total.quantile(0.50, self.max_us),
            p95_us: self.total.quantile(0.95, self.max_us),
            max_us: (self.total.n > 0).then_some(self.max_us),
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
            download_us: self.download_us,
        }
    }
}

impl Merge for RequestStats {
    fn merge(&mut self, o: &Self) {
        self.count += o.count;
        self.failed += o.failed;
        self.aborted += o.aborted;
        self.retried += o.retried;
        self.headers.merge(&o.headers);
        self.total.merge(&o.total);
        self.max_headers_us = self.max_headers_us.max(o.max_headers_us);
        self.max_us = self.max_us.max(o.max_us);
        self.bytes_in += o.bytes_in;
        self.bytes_out += o.bytes_out;
        self.download_us += o.download_us;
    }
}

/// A cumulative aggregate plus one-minute slots for the recent window.
#[derive(Default)]
pub(super) struct Windowed<T> {
    pub(super) total: T,
    pub(super) slots: VecDeque<(u64, T)>,
}

impl<T: Default + Merge> Windowed<T> {
    pub(super) fn record(&mut self, minute: u64, add: impl Fn(&mut T)) {
        add(&mut self.total);
        self.expire(minute);
        if self.slots.back().is_none_or(|(m, _)| *m != minute) {
            self.slots.push_back((minute, T::default()));
        }
        if let Some((_, slot)) = self.slots.back_mut() {
            add(slot);
        }
    }

    fn expire(&mut self, minute: u64) {
        while self.slots.front().is_some_and(|(m, _)| m + WINDOW_MINUTES <= minute) {
            self.slots.pop_front();
        }
    }

    pub(super) fn recent(&self, minute: u64) -> T {
        let mut out = T::default();
        for (_, slot) in self.slots.iter().filter(|(m, _)| m + WINDOW_MINUTES > minute) {
            out.merge(slot);
        }
        out
    }
}

// ── Clients ───────────────────────────────────────────────────────────────────

/// Who an operation is filed under.
pub(super) struct ClientId {
    /// `ae:…`, `ip:…` or `dest:…`, so the roles never collide.
    pub(super) id: String,
    label: String,
    role: &'static str,
    /// An address the AE title was seen at.
    pub(super) addr: Option<String>,
}

impl ClientId {
    /// A DIMSE requester by its calling AE title — associations from several
    /// hosts may share one, whose addresses are remembered; an HTTP requester
    /// by its IP address, as the port changes with every connection; a
    /// SEND-RS transaction by its destination, as the gateway is the sender.
    pub(super) fn of(kind: OpKind, peer: &str, addr: Option<&str>) -> Self {
        let (role, label) = if kind == OpKind::SendRs {
            ("destination", destination_host(peer))
        } else if kind.protocol() == "dimse" {
            ("ae", peer.trim().to_string())
        } else {
            ("ip", ip_of(peer))
        };
        let label = if label.is_empty() { "(unknown)".to_string() } else { label };
        let prefix = if role == "destination" { "dest" } else { role };
        Self {
            id: format!("{prefix}:{label}"),
            label,
            role,
            addr: (role == "ae").then_some(addr).flatten().map(ip_of),
        }
    }
}

/// The IP address of an `ip:port`, a v4-mapped one as v4; anything else as
/// given.
fn ip_of(addr: &str) -> String {
    addr.parse::<std::net::SocketAddr>()
        .map(|a| a.ip().to_canonical().to_string())
        .unwrap_or_else(|_| addr.trim().to_string())
}

/// `host[:port]` of a URL, leaving out its scheme, credentials and path.
fn destination_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.rsplit_once('@').map_or(authority, |(_, host)| host).to_string()
}

/// The frontends in the order the tab lists them.
fn protocol_rank(protocol: &str) -> usize {
    ["dimse", "dicomweb", "fhir"].iter().position(|p| *p == protocol).unwrap_or(usize::MAX)
}

/// One client's recent operations and aggregates.
pub(super) struct Client {
    label: String,
    role: &'static str,
    protocols: Vec<&'static str>,
    addrs: VecDeque<String>,
    last_seen: SystemTime,
    /// Sequence number of its latest operation: the client with the lowest
    /// is forgotten first.
    pub(super) last_seq: u64,
    /// Oldest first, so sorted by `seq`.
    pub(super) ops: VecDeque<OpRecord>,
    pub(super) kinds: HashMap<OpKind, KindEntry>,
}

impl Client {
    pub(super) fn new(who: &ClientId) -> Self {
        Self {
            label: who.label.clone(),
            role: who.role,
            protocols: Vec::new(),
            addrs: VecDeque::new(),
            last_seen: SystemTime::now(),
            last_seq: 0,
            ops: VecDeque::new(),
            kinds: HashMap::new(),
        }
    }

    pub(super) fn saw(&mut self, record: &OpRecord, addr: Option<String>) {
        let protocol = record.kind.protocol();
        if !self.protocols.contains(&protocol) {
            self.protocols.push(protocol);
            self.protocols.sort_by_key(|p| protocol_rank(p));
        }
        if let Some(addr) = addr {
            self.addrs.retain(|a| *a != addr);
            if self.addrs.len() >= MAX_CLIENT_ADDRS {
                self.addrs.pop_front();
            }
            self.addrs.push_back(addr);
        }
        self.last_seen = SystemTime::now();
        self.last_seq = record.seq;
    }

    pub(super) fn op(&self, seq: u64) -> Option<&OpRecord> {
        let i = self.ops.binary_search_by_key(&seq, |r| r.seq).ok()?;
        self.ops.get(i)
    }

    pub(super) fn op_mut(&mut self, seq: u64) -> Option<&mut OpRecord> {
        let i = self.ops.binary_search_by_key(&seq, |r| r.seq).ok()?;
        self.ops.get_mut(i)
    }

    pub(super) fn to_dto(&self, id: &str, minute: u64) -> PerfClientDto {
        let (mut recent, mut total) = (OpStats::default(), OpStats::default());
        for entry in self.kinds.values() {
            recent.merge(&entry.stats.recent(minute));
            total.merge(&entry.stats.total);
        }
        PerfClientDto {
            id: id.to_string(),
            label: self.label.clone(),
            role: self.role.to_string(),
            protocols: self.protocols.iter().map(|p| p.to_string()).collect(),
            addrs: self.addrs.iter().cloned().collect(),
            last_unix_ms: unix_ms(self.last_seen),
            held: self.ops.len() as u64,
            recent: recent.to_dto(),
            total: total.to_dto(),
        }
    }
}
