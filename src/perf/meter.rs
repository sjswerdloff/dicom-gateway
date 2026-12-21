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
//! [`OpMeter`], which times one operation in flight, and the phases of its
//! backend work.

use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use super::request::{BackendRequest, RequestKind, RequestLog};
use crate::backend::InstanceId;
use crate::telemetry::OpTrace;

pub(super) const UNSET: u64 = u64::MAX;

pub(super) fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(UNSET - 1).min(UNSET - 1)
}

pub(super) fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// Timing for one operation in flight.
///
/// Atomics behind an `Arc`, so it can be cloned into a response body or a
/// spawned task and updated from wherever the work happens without a lock.
#[derive(Clone)]
pub struct OpMeter(pub(super) Arc<MeterInner>);

pub(super) struct MeterInner {
    started: Instant,
    pub(super) started_wall: SystemTime,
    pub(super) receive_us: AtomicU64,
    pub(super) backend_us: AtomicU64,
    pub(super) delivery_us: AtomicU64,
    /// Pipeline script hooks run for the operation — see [`OpMeter::script`].
    pub(super) script_us: AtomicU64,
    pub(super) scripted: AtomicBool,
    pub(super) first_us: AtomicU64,
    pub(super) instances: AtomicU64,
    pub(super) bytes: AtomicU64,
    pub(super) failed: AtomicBool,
    details: Mutex<Details>,
    /// Per [`Phase`]: the archive's phases (see [`BackendPhases`]) and those
    /// of the DICOMweb and DIMSE backends (see [`BackendRequest`]).
    phase_us: [AtomicU64; Phase::COUNT],
    /// Per [`Phase`]: the spans open right now, of work that may run several
    /// at once — see [`OpMeter::open_span`].
    phase_open: [OpenSpans; Phase::COUNT],
    /// Result ready, waiting for the operation's task to pick it up — see
    /// [`OpMeter::backend`].
    pub(super) resume_us: AtomicU64,
    /// Deliveries in progress — see [`OpMeter::delivery`].
    delivery_open: OpenDeliveries,
    /// Reads of file-backed instances made while they were being sent — also
    /// in `file_us` and `backend_us`, and taken out of the delivery around them.
    streamed_us: AtomicU64,
    /// When the archive last handed a result over that nobody has picked up
    /// yet, in microseconds since `started`; `UNSET` when there is none.
    handoff_at: AtomicU64,
    /// When a pickup was last counted, same clock — nothing before it is
    /// counted twice.
    resumed_at: AtomicU64,
    /// The archive timed work for this operation, so the phases mean something
    /// even when they are zero.
    pub(super) phased: AtomicBool,
    /// DICOMweb backend requests made for this operation — see
    /// [`BackendRequest`]. Counted whether or not a row is kept.
    pub(super) requests: AtomicU64,
    pub(super) retries: AtomicU64,
    pub(super) bytes_in: AtomicU64,
    pub(super) bytes_out: AtomicU64,
    /// The DICOMweb backend timed a request for this operation: the
    /// counterpart of `phased`.
    pub(super) relayed: AtomicBool,
    /// The DIMSE backend timed a request for this operation: the counterpart
    /// of `phased` and `relayed`.
    pub(super) dimse: AtomicBool,
    /// Finished requests, for the summary and the detail view.
    pub(super) request_log: Mutex<RequestLog>,
    /// Set by [`PerfRecorder::trace`] when traces are exported.
    pub(super) trace: std::sync::OnceLock<OpTrace>,
}

/// What an operation was about, for its detail view.
#[derive(Clone, Debug, Default)]
pub(super) struct Details {
    pub(super) study_uid: Option<String>,
    pub(super) series_uid: Option<String>,
    /// The instance the request named.
    pub(super) requested_instance: Option<String>,
    /// The first instance moved — named in the detail view only when it turns
    /// out to have been the only one.
    pub(super) first_instance: Option<String>,
    /// Distinct SOP classes moved, first seen first, with their counts.
    pub(super) sop_classes: Vec<(String, u64)>,
}

/// Enough for any real study; a pathological one stops adding classes, never
/// counting instances.
const MAX_SOP_CLASSES: usize = 32;

/// A UID worth showing: not blank, and not a wildcard or a list — C-FIND
/// identifiers carry empty return keys and matching patterns.
fn uid_value(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.contains(['*', '?', '\\']))
        .map(str::to_string)
}

pub(super) fn sop_class_name(uid: &str) -> String {
    use dicom_core::dictionary::UidDictionary;
    use dicom_dictionary_std::StandardSopClassDictionary;

    StandardSopClassDictionary
        .by_uid(uid)
        .map(|entry| entry.name.to_string())
        .unwrap_or_default()
}

impl OpMeter {
    pub fn start() -> Self {
        Self::started_at(Instant::now())
    }

    /// A meter whose clock started earlier — at a DIMSE message's first PDU.
    pub fn started_at(started: Instant) -> Self {
        let started_wall = SystemTime::now()
            .checked_sub(started.elapsed())
            .unwrap_or_else(SystemTime::now);
        Self(Arc::new(MeterInner {
            started,
            started_wall,
            receive_us: AtomicU64::new(0),
            backend_us: AtomicU64::new(0),
            delivery_us: AtomicU64::new(0),
            script_us: AtomicU64::new(0),
            scripted: AtomicBool::new(false),
            first_us: AtomicU64::new(UNSET),
            instances: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            details: Mutex::new(Details::default()),
            phase_us: std::array::from_fn(|_| AtomicU64::new(0)),
            phase_open: std::array::from_fn(|_| OpenSpans::default()),
            resume_us: AtomicU64::new(0),
            delivery_open: OpenDeliveries::default(),
            streamed_us: AtomicU64::new(0),
            handoff_at: AtomicU64::new(UNSET),
            resumed_at: AtomicU64::new(0),
            phased: AtomicBool::new(false),
            requests: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            relayed: AtomicBool::new(false),
            dimse: AtomicBool::new(false),
            request_log: Mutex::new(RequestLog::default()),
            trace: std::sync::OnceLock::new(),
        }))
    }

    pub fn elapsed(&self) -> Duration {
        self.0.started.elapsed()
    }

    /// The wall time `us` into the operation. All spans of a trace are dated
    /// this way, so a clock set meanwhile does not tear them apart.
    pub(super) fn wall(&self, us: u64) -> SystemTime {
        self.0.started_wall + Duration::from_micros(us)
    }

    pub fn add_receive(&self, d: Duration) {
        self.0.receive_us.fetch_add(micros(d), Ordering::Relaxed);
    }

    pub fn add_backend(&self, d: Duration) {
        self.0.backend_us.fetch_add(micros(d), Ordering::Relaxed);
    }

    pub fn add_delivery(&self, d: Duration) {
        self.0.delivery_us.fetch_add(micros(d), Ordering::Relaxed);
    }

    /// Run blocking `f`, a pipeline script hook, counting it as script time.
    /// Marks the record as scripted, so its script time means something even
    /// when it is zero.
    pub fn script<T>(&self, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let out = f();
        self.0.script_us.fetch_add(micros(t.elapsed()), Ordering::Relaxed);
        self.0.scripted.store(true, Ordering::Relaxed);
        out
    }

    /// Await `fut`, counting the wait as backend time.
    ///
    /// While `fut` runs this meter is also the one [`BackendPhases::archive`]
    /// finds, so the archive can time its own phases for this operation.
    ///
    /// If the archive handed a result over through a channel while this call
    /// waited, the time from that handoff until the wait ended is counted as
    /// its pickup — see [`BackendPhases::handoff`].
    pub async fn backend<F: Future>(&self, fut: F) -> F::Output {
        let t = Instant::now();
        let waiting_since = micros(self.elapsed());
        let out = BACKEND_METER.scope(self.clone(), fut).await;
        let handoff = self.0.handoff_at.swap(UNSET, Ordering::Relaxed);
        if handoff != UNSET {
            let from = handoff
                .max(waiting_since)
                .max(self.0.resumed_at.load(Ordering::Relaxed));
            self.add_resume(from);
        }
        self.add_backend(t.elapsed());
        out
    }

    /// Await `fut` with this meter current, as [`Self::backend`] does, but
    /// without counting the wait as backend time: for backend work that runs
    /// beside the operation's metered wait rather than as part of it, such as
    /// a C-MOVE's SOP-class listing polled alongside its first download.
    pub async fn scoped<F: Future>(&self, fut: F) -> F::Output {
        BACKEND_METER.scope(self.clone(), fut).await
    }

    /// Start a span of `phase` work; dropping the returned [`Span`] ends it.
    ///
    /// Only the time during which at least one span of the phase is open is
    /// counted, so work running several at once — a retrieve reads a few files
    /// in parallel — adds up to the wall time it covers, not to the sum of its
    /// durations, and stays part of the backend wait it overlaps.
    pub(super) fn open_span(&self, phase: Phase) -> Span {
        self.open_span_at(phase, micros(self.elapsed()))
    }

    /// [`Self::open_span`] for work that began at `since_us` on this meter's
    /// clock, for a phase whose start is only known once it is over. While
    /// another span of the phase is already open the union logic keeps that
    /// one's start, so an overlap is counted once, never twice.
    pub(super) fn open_span_at(&self, phase: Phase, since_us: u64) -> Span {
        let mut spans = self.0.phase_open[phase as usize].0.lock().unwrap_or_else(PoisonError::into_inner);
        if spans.0 == 0 {
            spans.1 = since_us;
        }
        spans.0 += 1;
        Span { meter: self.clone(), phase }
    }

    fn close_span(&self, phase: Phase) {
        let mut spans = self.0.phase_open[phase as usize].0.lock().unwrap_or_else(PoisonError::into_inner);
        spans.0 -= 1;
        if spans.0 == 0 {
            self.0.phase_us[phase as usize]
                .fetch_add(micros(self.elapsed()).saturating_sub(spans.1), Ordering::Relaxed);
        }
    }

    pub(super) fn phase_total(&self, phase: Phase) -> u64 {
        self.0.phase_us[phase as usize].load(Ordering::Relaxed)
    }

    /// A result is about to be passed on — see [`handoff`].
    fn hand_off(&self) {
        let _ = self.0.handoff_at.compare_exchange(
            UNSET,
            micros(self.elapsed()),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// Count the time from `since_us` (on this meter's clock) until now as the
    /// wait for the awaiting task to pick up a backend result.
    fn add_resume(&self, since_us: u64) {
        let now = micros(self.elapsed());
        self.0
            .resume_us
            .fetch_add(now.saturating_sub(since_us), Ordering::Relaxed);
        self.0.resumed_at.store(now, Ordering::Relaxed);
    }

    /// Run blocking `f`, counting it as delivery time — less the reads of a
    /// file-backed instance it made while sending, which
    /// [`BackendPhases::streamed_read`] counts as backend time instead.
    ///
    /// Deliveries running at once — a C-MOVE sending over several
    /// associations — count the wall time they cover, not the sum of their
    /// durations, as the archive phases do (see [`Self::open_span`]).
    pub fn delivery<T>(&self, f: impl FnOnce() -> T) -> T {
        let _span = self.open_delivery();
        f()
    }

    /// Await `fut`, counting the wait as delivery time, less streamed reads as
    /// in [`Self::delivery`].
    pub async fn delivery_async<F: Future>(&self, fut: F) -> F::Output {
        let _span = self.open_delivery();
        fut.await
    }

    pub(super) fn open_delivery(&self) -> DeliverySpan<'_> {
        let mut open = self.0.delivery_open.0.lock().unwrap_or_else(PoisonError::into_inner);
        if open.0 == 0 {
            open.1 = micros(self.elapsed());
            open.2 = self.0.streamed_us.load(Ordering::Relaxed);
        }
        open.0 += 1;
        DeliverySpan(self)
    }

    fn close_delivery(&self) {
        let mut open = self.0.delivery_open.0.lock().unwrap_or_else(PoisonError::into_inner);
        open.0 -= 1;
        if open.0 == 0 {
            self.0.delivery_us.fetch_add(self.covered_since(*open), Ordering::Relaxed);
        }
    }

    /// Delivery time since the first of the deliveries in `open` began.
    fn covered_since(&self, (_, since_us, streamed_before): (u32, u64, u64)) -> u64 {
        let read = self.0.streamed_us.load(Ordering::Relaxed).saturating_sub(streamed_before);
        micros(self.elapsed()).saturating_sub(since_us).saturating_sub(read)
    }

    /// Delivery time so far, with that of deliveries still open. A C-MOVE can
    /// end while an extra association still waits for a destination that takes
    /// one at a time; left out, all the sending it overlaps would be missing.
    pub(super) fn delivery_total(&self) -> u64 {
        let open = self.0.delivery_open.0.lock().unwrap_or_else(PoisonError::into_inner);
        let running = if open.0 > 0 { self.covered_since(*open) } else { 0 };
        self.0.delivery_us.load(Ordering::Relaxed) + running
    }

    /// The response was cut short after its status had gone out — a WADO-RS
    /// stream truncated mid-way still reads 200, but did not succeed.
    pub fn fail(&self) {
        self.0.failed.store(true, Ordering::Relaxed);
    }

    pub(super) fn details(&self) -> std::sync::MutexGuard<'_, Details> {
        self.0.details.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The study, series or instance the request named. Blank keys and
    /// wildcards are not a scope and are ignored.
    pub fn scope(&self, study: Option<&str>, series: Option<&str>, instance: Option<&str>) {
        let mut details = self.details();
        if let Some(uid) = uid_value(study) {
            details.study_uid = Some(uid);
        }
        if let Some(uid) = uid_value(series) {
            details.series_uid = Some(uid);
        }
        if let Some(uid) = uid_value(instance) {
            details.requested_instance = Some(uid);
        }
    }

    /// [`Self::scope`] from a retrieve scope.
    pub fn scope_id(&self, id: &InstanceId) {
        match id {
            InstanceId::Study { study_uid } => self.scope(Some(study_uid), None, None),
            InstanceId::Series { study_uid, series_uid } => {
                self.scope(Some(study_uid), Some(series_uid), None)
            }
            InstanceId::Instance { study_uid, series_uid, sop_uid } => {
                self.scope(Some(study_uid), Some(series_uid), Some(sop_uid))
            }
        }
    }

    /// One instance received or delivered: counts it and notes its SOP class.
    /// Its bytes are counted separately, by whatever sees the payload go by.
    pub fn instance(&self, sop_class_uid: &str, sop_instance_uid: &str) {
        self.instances(1);
        let mut details = self.details();
        if details.first_instance.is_none() {
            details.first_instance = Some(sop_instance_uid.to_string());
        }
        match details.sop_classes.iter().position(|(uid, _)| uid == sop_class_uid) {
            Some(i) => details.sop_classes[i].1 += 1,
            None if details.sop_classes.len() < MAX_SOP_CLASSES => {
                details.sop_classes.push((sop_class_uid.to_string(), 1));
            }
            None => {}
        }
    }

    /// Mark the first result as delivered. Only the first call counts.
    pub fn first(&self) {
        let us = micros(self.elapsed());
        let _ = self
            .0
            .first_us
            .compare_exchange(UNSET, us, Ordering::Relaxed, Ordering::Relaxed);
    }

    pub fn instances(&self, n: u64) {
        self.0.instances.fetch_add(n, Ordering::Relaxed);
    }

    pub fn bytes(&self, n: u64) {
        self.0.bytes.fetch_add(n, Ordering::Relaxed);
    }

    /// Backend requests filed so far and not yet taken by the recorder.
    #[cfg(test)]
    pub fn finished_requests(&self) -> usize {
        self.0.request_log.lock().unwrap_or_else(PoisonError::into_inner).samples.len()
    }

    pub(super) fn instance_count(&self) -> u64 {
        self.0.instances.load(Ordering::Relaxed)
    }

    pub(super) fn byte_count(&self) -> u64 {
        self.0.bytes.load(Ordering::Relaxed)
    }
}

// ── Backend phases ────────────────────────────────────────────────────────────

tokio::task_local! {
    /// The meter whose backend call is being awaited — see [`OpMeter::backend`].
    pub(super) static BACKEND_METER: OpMeter;
}

/// Run `fut` with the meter current now — the one of the backend call being
/// awaited — current, wherever it is polled: for a task the backend spawns,
/// which would otherwise lose it. Outside a metered call it runs untimed.
pub fn carry<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    let meter = BACKEND_METER.try_with(OpMeter::clone).ok();
    async move {
        match meter {
            Some(meter) => BACKEND_METER.scope(meter, fut).await,
            None => fut.await,
        }
    }
}

/// A backend task running beside the operation is about to pass a result on:
/// sent into a channel the operation reads, or that channel closed. The
/// operation's next backend wait counts from here until it ends as pickup
/// time. Only the oldest handoff not yet picked up is kept: a result sent
/// while an earlier one still waits is received without waiting.
///
/// Uses the current meter — see [`carry`]; [`BackendPhases::handoff`] is the
/// same for a backend's blocking threads, which have none.
pub fn handoff() {
    if let Ok(meter) = BACKEND_METER.try_with(OpMeter::clone) {
        meter.hand_off();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    // The local archive.
    Db,
    File,
    /// A blocking task waiting for a worker thread.
    Queue,
    // The DICOMweb backend.
    /// A parallel download waiting for a connection from the retrieve pool.
    Pool,
    /// An attempt sent, waiting for the response headers.
    Server,
    /// A STOW-RS body being sent.
    Upload,
    /// Waiting for the next chunk of a response body.
    Download,
    /// A QIDO-RS answer being parsed.
    Decode,
    /// Backing off after a 503 or 429.
    Retry,
    // The DIMSE backend.
    /// Waiting for an outbound-association permit.
    Permit,
    /// Connecting and negotiating an association, rejection retries included.
    Associate,
    /// A DIMSE request sent, waiting for the first response to it.
    Wait,
    /// Awaiting further PDUs of a transfer: bandwidth from the peer. Never the
    /// wait for the operation to take an instance — that is delivery.
    Stream,
    /// A C-STORE dataset being written, until its C-STORE-RSP.
    Send,
}

impl Phase {
    const COUNT: usize = Phase::Send as usize + 1;
}

/// Spans of one phase open right now, and when the first of them opened (in
/// microseconds on the meter's clock).
#[derive(Default)]
struct OpenSpans(Mutex<(u32, u64)>);

/// An open span of phase work — see [`OpMeter::open_span`].
pub(super) struct Span {
    meter: OpMeter,
    phase: Phase,
}

impl Drop for Span {
    fn drop(&mut self) {
        self.meter.close_span(self.phase);
    }
}

/// Deliveries open right now, when the first of them opened (in microseconds
/// on the meter's clock), and the streamed reads counted by then.
#[derive(Default)]
struct OpenDeliveries(Mutex<(u32, u64, u64)>);

/// An open delivery — see [`OpMeter::delivery`].
pub(super) struct DeliverySpan<'a>(&'a OpMeter);

impl Drop for DeliverySpan<'_> {
    fn drop(&mut self) {
        self.0.close_delivery();
    }
}

/// A backend's timing of its own work for one operation, carried into the
/// blocking threads it runs that work on: how long those waited for a worker
/// thread, how long their finished results waited for the operation's task to
/// pick them up, and — for the archive — database and file work.
///
/// The last two are both waits for a CPU: a thread wait on the backend's side,
/// a pickup (resume) on the gateway's async side.
///
/// Each phase is the wall time during which at least one piece of its work
/// was under way, so work the backend runs in parallel is not counted twice.
///
/// Taken from the backend call the operation is awaiting, so no meter has to
/// be threaded through the backend interface. Outside such a call — the
/// startup reconcile, tests — it times nothing.
#[derive(Clone, Default)]
pub struct BackendPhases(Option<OpMeter>);

impl BackendPhases {
    /// For the local archive: marks the operation's record as carrying an
    /// archive split, so its phases mean something even when they are zero.
    pub fn archive() -> Self {
        Self::taken(|m| &m.phased)
    }

    /// For the DIMSE backend: marks the record as carrying a DIMSE split.
    pub fn dimse() -> Self {
        Self::taken(|m| &m.dimse)
    }

    fn taken(flag: fn(&MeterInner) -> &AtomicBool) -> Self {
        let meter = BACKEND_METER.try_with(OpMeter::clone).ok();
        if let Some(meter) = &meter {
            flag(&meter.0).store(true, Ordering::Relaxed);
        }
        Self(meter)
    }

    /// `tokio::task::spawn_blocking` for a task the caller awaits: notes how
    /// long `f` waited to start, and how long its result then waited until the
    /// awaiting task resumed.
    ///
    /// Both are where a machine with every core busy shows up: the work is
    /// ready, but no thread gets to run it. The task is spawned at once, as
    /// with tokio's own; only the pickup is timed when the result is awaited.
    pub fn spawn_blocking<F, T>(
        &self,
        f: F,
    ) -> impl Future<Output = Result<T, tokio::task::JoinError>> + use<F, T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let meter = self.0.clone();
        let task = self.spawn_detached(move || {
            let out = f();
            (out, meter.as_ref().map(|m| micros(m.elapsed())))
        });
        let meter = self.0.clone();
        async move {
            let (out, finished) = task.await?;
            if let (Some(meter), Some(finished)) = (meter, finished) {
                meter.add_resume(finished);
            }
            Ok(out)
        }
    }

    /// `tokio::task::spawn_blocking` for a task nobody awaits, such as a reader
    /// feeding a channel: notes only how long `f` waited to start. Call
    /// [`Self::handoff`] before each result it passes on.
    pub fn spawn_detached<F, T>(&self, f: F) -> tokio::task::JoinHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let queued = self.0.as_ref().map(|meter| meter.open_span(Phase::Queue));
        tokio::task::spawn_blocking(move || {
            drop(queued);
            f()
        })
    }

    /// A result is about to be passed on — sent into a channel, or the channel
    /// closed. The operation's next backend wait counts from here until it
    /// ends as pickup time.
    ///
    /// Only the oldest handoff not yet picked up is kept: a result sent while
    /// an earlier one still waits is received without waiting.
    pub fn handoff(&self) {
        if let Some(meter) = &self.0 {
            meter.hand_off();
        }
    }

    /// Await one of the backend's outbound-association permits.
    pub async fn permit<F: Future>(&self, fut: F) -> F::Output {
        let _span = self.0.as_ref().map(|meter| meter.open_span(Phase::Permit));
        fut.await
    }

    /// Run `f` as database work.
    pub fn db<T>(&self, f: impl FnOnce() -> T) -> T {
        self.timed(Phase::Db, f)
    }

    /// Run `f` as file work.
    pub fn file<T>(&self, f: impl FnOnce() -> T) -> T {
        self.timed(Phase::File, f)
    }

    /// Run `f` as a read of a file-backed instance made while the instance is
    /// being sent, on whatever thread that happens: file work and backend
    /// time, as if it had been read up front. [`OpMeter::delivery`] leaves it
    /// out of the delivery it is part of; a WADO-RS response never counted it.
    pub fn streamed_read<T>(&self, f: impl FnOnce() -> T) -> T {
        let Some(meter) = &self.0 else { return f() };
        let t = Instant::now();
        let out = {
            let _span = meter.open_span(Phase::File);
            f()
        };
        // The delivery this read is taken out of waited for all of it.
        let us = micros(t.elapsed());
        for counter in [&meter.0.backend_us, &meter.0.streamed_us] {
            counter.fetch_add(us, Ordering::Relaxed);
        }
        out
    }

    fn timed<T>(&self, phase: Phase, f: impl FnOnce() -> T) -> T {
        let Some(meter) = &self.0 else { return f() };
        let _span = meter.open_span(phase);
        f()
    }

    /// A row for one request of `kind` this backend is about to make, queued
    /// now. Unlike [`BackendRequest::current`] this works on a blocking
    /// thread, where the operation's task-local meter is out of reach.
    pub fn request(&self, kind: RequestKind) -> BackendRequest {
        BackendRequest::opened(self.0.clone(), kind)
    }
}
