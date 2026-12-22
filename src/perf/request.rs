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
//! Timing of the requests an operation makes to a DICOMweb or DIMSE backend.

use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::Instant,
};

use bytes::Bytes;
use dicom_gateway::snapshot::BackendRequestDto;
use futures_util::{Stream, StreamExt};

use super::meter::{micros, MeterInner, OpMeter, Phase, Span, BACKEND_METER, UNSET};
use crate::telemetry::{ChildSpan, FinishedRequest};

/// Request rows kept per operation: failed and retried ones first, then the
/// slowest.
pub(super) const MAX_ROWS_PER_OP: usize = 50;

/// Requests of one operation fed into the per-kind summary; beyond it only the
/// operation's counters grow.
const MAX_SAMPLES_PER_OP: usize = 20_000;
/// Longest request path kept for a row.
const MAX_PATH: usize = 1024;
/// Longest error text kept for a row.
const MAX_ERROR: usize = 200;

/// What a request to the DICOMweb or DIMSE backend was for — an HTTP request
/// there, one DIMSE operation on one association here. The declaration order
/// is the order of the summary table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RequestKind {
    Qido,
    Wado,
    Stow,
    Echo,
    CEcho,
    CFind,
    CGet,
    CMove,
    CStore,
}

impl RequestKind {
    pub(super) fn id(self) -> &'static str {
        match self {
            RequestKind::Qido => "qido",
            RequestKind::Wado => "wado",
            RequestKind::Stow => "stow",
            RequestKind::Echo => "echo",
            RequestKind::CEcho => "c_echo",
            RequestKind::CFind => "c_find",
            RequestKind::CGet => "c_get",
            RequestKind::CMove => "c_move",
            RequestKind::CStore => "c_store",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            RequestKind::Qido => "QIDO-RS",
            RequestKind::Wado => "WADO-RS",
            RequestKind::Stow => "STOW-RS",
            RequestKind::Echo => "Echo",
            RequestKind::CEcho => "C-ECHO",
            RequestKind::CFind => "C-FIND",
            RequestKind::CGet => "C-GET",
            RequestKind::CMove => "C-MOVE",
            RequestKind::CStore => "C-STORE",
        }
    }

    /// One DIMSE operation rather than one HTTP request: `status` is a DIMSE
    /// status word, and the row's phases are the DIMSE ones.
    fn is_dimse(self) -> bool {
        matches!(
            self,
            RequestKind::CEcho
                | RequestKind::CFind
                | RequestKind::CGet
                | RequestKind::CMove
                | RequestKind::CStore
        )
    }

    /// Whether `status` says the request did what was asked. DIMSE warnings —
    /// a C-GET that lost sub-operations — count as failures of the row, as an
    /// HTTP error status does.
    fn status_ok(self, status: u16) -> bool {
        if self.is_dimse() { status == 0x0000 } else { (200..300).contains(&status) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RequestOutcome {
    Ok,
    /// No response, an error status, or a broken body.
    Failed,
    /// The body was not read to the end.
    Aborted,
}

impl RequestOutcome {
    pub(super) fn id(self) -> &'static str {
        match self {
            RequestOutcome::Ok => "ok",
            RequestOutcome::Failed => "failed",
            RequestOutcome::Aborted => "aborted",
        }
    }
}

/// One finished request as the per-kind summary needs it.
#[derive(Clone, Copy, Debug)]
pub(super) struct RequestSample {
    pub(super) kind: RequestKind,
    pub(super) outcome: RequestOutcome,
    pub(super) retried: bool,
    /// First attempt sent until the headers of the answer used; `UNSET`
    /// without one.
    pub(super) headers_us: u64,
    /// First attempt sent (or queued, if never sent) until done.
    pub(super) total_us: u64,
    pub(super) bytes_in: u64,
    pub(super) bytes_out: u64,
    pub(super) download_us: u64,
}

/// One request for the operation's detail view. Times are on the
/// operation's clock.
#[derive(Clone, Debug)]
pub(super) struct RequestRow {
    pub(super) kind: RequestKind,
    method: &'static str,
    path: String,
    status: Option<u16>,
    error: Option<String>,
    outcome: RequestOutcome,
    retries: u32,
    pub(super) queued_us: u64,
    sent_us: Option<u64>,
    uploaded_us: Option<u64>,
    pub(super) headers_us: Option<u64>,
    done_us: u64,
    pub(super) bytes_in: u64,
    bytes_out: u64,
}

impl RequestRow {
    /// Failed and retried requests rank above every clean one, then by how
    /// long they took from the operation's point of view.
    fn rank(&self) -> (bool, u64) {
        (
            self.outcome != RequestOutcome::Ok || self.retries > 0,
            self.done_us.saturating_sub(self.queued_us),
        )
    }

    pub(super) fn to_dto(&self) -> BackendRequestDto {
        BackendRequestDto {
            kind: self.kind.id().to_string(),
            label: self.kind.label().to_string(),
            method: self.method.to_string(),
            path: self.path.clone(),
            status: self.status,
            error: self.error.clone(),
            outcome: self.outcome.id().to_string(),
            retries: self.retries,
            queued_us: self.queued_us,
            sent_us: self.sent_us,
            uploaded_us: self.uploaded_us,
            headers_us: self.headers_us,
            done_us: self.done_us,
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
        }
    }
}

/// A row in the min-heap of the highest-ranked ones.
pub(super) struct RankedRow(pub(super) RequestRow);

impl PartialEq for RankedRow {
    fn eq(&self, other: &Self) -> bool {
        self.0.rank() == other.0.rank()
    }
}

impl Eq for RankedRow {}

impl PartialOrd for RankedRow {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RankedRow {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.rank().cmp(&other.0.rank())
    }
}

/// The finished requests of one operation in flight.
#[derive(Default)]
pub(super) struct RequestLog {
    pub(super) samples: Vec<RequestSample>,
    /// The highest-ranked rows, lowest on top.
    pub(super) rows: BinaryHeap<Reverse<RankedRow>>,
    pub(super) rows_dropped: u64,
}

impl RequestLog {
    fn add(&mut self, sample: RequestSample, row: RequestRow) {
        if self.samples.len() < MAX_SAMPLES_PER_OP {
            self.samples.push(sample);
        }
        if self.rows.len() < MAX_ROWS_PER_OP {
            self.rows.push(Reverse(RankedRow(row)));
            return;
        }
        self.rows_dropped += 1;
        let beats_lowest = self.rows.peek().is_some_and(|Reverse(low)| row.rank() > low.0.rank());
        if beats_lowest {
            self.rows.pop();
            self.rows.push(Reverse(RankedRow(row)));
        }
    }
}

/// The rows an operation kept, in the order the requests were queued.
#[derive(Clone, Debug)]
pub(super) struct RequestRows {
    pub(super) rows: Vec<RequestRow>,
    pub(super) rows_dropped: u64,
}

/// A STOW-RS body on its way out — see [`BackendRequest::upload`].
struct UploadState {
    meter: OpMeter,
    /// The upload span while the body is being sent, then the server span
    /// once its last byte has been handed over.
    span: Mutex<Option<Span>>,
    uploaded_at: AtomicU64,
    bytes: AtomicU64,
}

impl UploadState {
    fn sent(&self, n: usize) {
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
        self.meter.0.bytes_out.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// The last body byte was handed over: the server has the whole request.
    fn ended(&self) {
        let mut span = self.span.lock().unwrap_or_else(PoisonError::into_inner);
        if span.is_some() {
            let _ = self.uploaded_at.compare_exchange(
                UNSET,
                micros(self.meter.elapsed()),
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            // The upload span closes as the server span opens.
            *span = Some(self.meter.open_span(Phase::Server));
        }
    }
}

fn truncated(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push('…');
    }
    s
}

/// Timing of one request to a relaying backend — one HTTP request to the
/// DICOMweb backend, or one DIMSE operation on one association — for the
/// operation whose backend call is being awaited.
///
/// Outside such a call ([`Self::current`] found no meter) every method is a
/// no-op, and the request runs as it would untimed.
///
/// Moved along with the response into whatever reads its body. Dropping it
/// files the request, so a reader ending on a stream error, a dropped
/// receiver or a cancelled operation still leaves a row: `aborted` when the
/// body was not read to the end.
#[derive(Default)]
pub struct BackendRequest(pub(super) Option<Box<Pending>>);

pub(super) struct Pending {
    meter: OpMeter,
    row: RequestRow,
    download_us: u64,
    complete: bool,
    upload: Option<Arc<UploadState>>,
    /// For a DIMSE kind: what the thread driving the association reports back.
    dimse: Option<DimseDriver>,
    span: Option<ChildSpan>,
}

impl BackendRequest {
    /// A request of `kind` about to be made, queued now, for the operation
    /// whose backend call is being awaited.
    pub fn current(kind: RequestKind) -> Self {
        Self::opened(BACKEND_METER.try_with(OpMeter::clone).ok(), kind)
    }

    pub(super) fn opened(meter: Option<OpMeter>, kind: RequestKind) -> Self {
        let Some(meter) = meter else { return Self(None) };
        let flag = if kind.is_dimse() { &meter.0.dimse } else { &meter.0.relayed };
        flag.store(true, Ordering::Relaxed);
        meter.0.requests.fetch_add(1, Ordering::Relaxed);
        let queued_us = micros(meter.elapsed());
        let dimse = kind.is_dimse().then(|| DimseDriver::of(&meter));
        let span = meter.0.trace.get().and_then(|t| t.child(kind.id(), meter.wall(queued_us)));
        Self(Some(Box::new(Pending {
            row: RequestRow {
                kind,
                method: if kind.is_dimse() { kind.label() } else { "GET" },
                path: String::new(),
                status: None,
                error: None,
                outcome: RequestOutcome::Aborted,
                retries: 0,
                queued_us,
                sent_us: None,
                uploaded_us: None,
                headers_us: None,
                done_us: queued_us,
                bytes_in: 0,
                bytes_out: 0,
            },
            download_us: 0,
            complete: false,
            upload: None,
            dimse,
            span,
            meter,
        })))
    }

    /// A handle for the thread that will drive this DIMSE operation — see
    /// [`DimseDriver`]. Empty for an untimed request or an HTTP one.
    pub fn driver(&self) -> DimseDriver {
        self.0.as_ref().and_then(|p| p.dimse.clone()).unwrap_or_default()
    }

    /// The headers that let the backend continue the operation's trace; none
    /// unless `[otel] propagate` is on.
    pub fn trace_headers(&self) -> std::collections::HashMap<String, String> {
        self.0.as_ref().and_then(|p| p.span.as_ref()).map(ChildSpan::headers).unwrap_or_default()
    }

    /// The scope a DIMSE query or retrieve names, as `study/<uid>`. UIDs are
    /// not patient data, so nothing is redacted.
    pub fn scope(&mut self, scope: &str) {
        if let Some(p) = &mut self.0 {
            p.row.path = truncated(scope.to_string(), MAX_PATH);
        }
    }

    /// The DIMSE status the operation ended with.
    pub fn dimse_status(&mut self, status: u16) {
        if let Some(p) = &mut self.0 {
            p.row.status = Some(status);
        }
    }

    /// What is requested: `url` is shown relative to `base_url`, with the
    /// `query` parameters redacted.
    pub fn target(&mut self, method: &'static str, base_url: &str, url: &str, query: &[(String, String)]) {
        let Some(p) = &mut self.0 else { return };
        let path = url.strip_prefix(base_url).unwrap_or(url);
        let mut path = if path.is_empty() { "/".to_string() } else { path.to_string() };
        if !query.is_empty() {
            path.push('?');
            path.push_str(&crate::redact::query_pairs(query));
        }
        p.row.method = method;
        p.row.path = truncated(path, MAX_PATH);
    }

    fn span(&self, phase: Phase) -> Option<Span> {
        self.0.as_ref().map(|p| p.meter.open_span(phase))
    }

    fn now(&self) -> Option<u64> {
        self.0.as_ref().map(|p| micros(p.meter.elapsed()))
    }

    /// Await a connection from the retrieve pool.
    pub async fn pool_wait<F: Future>(&mut self, fut: F) -> F::Output {
        let _span = self.span(Phase::Pool);
        fut.await
    }

    /// Send one attempt, awaiting its response headers.
    pub async fn attempt<F: Future>(&mut self, fut: F) -> F::Output {
        if let (Some(now), Some(p)) = (self.now(), &mut self.0) {
            p.row.sent_us.get_or_insert(now);
        }
        let _span = self.span(Phase::Server);
        fut.await
    }

    /// Back off before retrying.
    pub async fn retry_pause<F: Future>(&mut self, fut: F) -> F::Output {
        if let Some(p) = &mut self.0 {
            p.row.retries += 1;
            p.meter.0.retries.fetch_add(1, Ordering::Relaxed);
        }
        let _span = self.span(Phase::Retry);
        fut.await
    }

    /// Wrap a request body so its bytes are counted and the time until its
    /// last byte is handed over is timed as upload, the time from then until
    /// the headers as server. Send the request with [`Self::uploading`].
    pub fn upload<S, E>(&mut self, body: S) -> impl Stream<Item = Result<Bytes, E>> + Send + 'static
    where
        S: Stream<Item = Result<Bytes, E>> + Send + 'static,
        E: Send + 'static,
    {
        let state = self.0.as_mut().map(|p| {
            let state = Arc::new(UploadState {
                meter: p.meter.clone(),
                span: Mutex::new(None),
                uploaded_at: AtomicU64::new(UNSET),
                bytes: AtomicU64::new(0),
            });
            p.upload = Some(Arc::clone(&state));
            state
        });
        let counted = state.clone();
        body.inspect(move |item| {
            if let (Some(state), Ok(chunk)) = (&counted, item) {
                state.sent(chunk.len());
            }
        })
        .chain(
            futures_util::stream::once(async move {
                if let Some(state) = state {
                    state.ended();
                }
            })
            .filter_map(|()| std::future::ready(None)),
        )
    }

    /// Send a request whose body was wrapped with [`Self::upload`], awaiting
    /// its response headers.
    pub async fn uploading<F: Future>(&mut self, fut: F) -> F::Output {
        let now = self.now();
        let Some(p) = &mut self.0 else { return fut.await };
        p.row.sent_us.get_or_insert(now.unwrap_or_default());
        let state = p.upload.clone();
        if let Some(state) = &state {
            *state.span.lock().unwrap_or_else(PoisonError::into_inner) = Some(p.meter.open_span(Phase::Upload));
        }
        let out = fut.await;
        if let Some(state) = state {
            state.span.lock().unwrap_or_else(PoisonError::into_inner).take();
            let uploaded = state.uploaded_at.load(Ordering::Relaxed);
            p.row.uploaded_us = (uploaded != UNSET).then_some(uploaded);
            p.row.bytes_out = state.bytes.load(Ordering::Relaxed);
        }
        out
    }

    /// Response headers arrived with `status`.
    pub fn responded(&mut self, status: u16) {
        let now = self.now();
        if let Some(p) = &mut self.0 {
            p.row.status = Some(status);
            p.row.headers_us = now;
        }
    }

    /// The request failed: no response, or a broken body. The first reason
    /// given is kept.
    pub fn failed(&mut self, error: impl std::fmt::Display) {
        if let Some(p) = &mut self.0
            && p.row.error.is_none()
        {
            let line = error.to_string().lines().next().unwrap_or_default().to_string();
            p.row.error = Some(truncated(line, MAX_ERROR));
        }
    }

    /// Await response body bytes.
    pub async fn download<F: Future>(&mut self, fut: F) -> F::Output {
        let Some(p) = &mut self.0 else { return fut.await };
        let t = Instant::now();
        let out = {
            let _span = p.meter.open_span(Phase::Download);
            fut.await
        };
        p.download_us += micros(t.elapsed());
        out
    }

    /// `n` response body bytes received.
    pub fn received(&mut self, n: usize) {
        if let Some(p) = &mut self.0 {
            p.row.bytes_in += n as u64;
            p.meter.0.bytes_in.fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    /// Parse what the request returned.
    pub fn decode<T>(&self, f: impl FnOnce() -> T) -> T {
        let _span = self.span(Phase::Decode);
        f()
    }

    /// Everything the caller wanted from the response has been read.
    pub fn complete(&mut self) {
        if let Some(p) = &mut self.0 {
            p.complete = true;
        }
    }
}

impl Drop for BackendRequest {
    fn drop(&mut self) {
        let Some(mut p) = self.0.take() else { return };
        if let Some(driver) = p.dimse.take() {
            driver.report(&mut p);
        }
        let row = &mut p.row;
        row.done_us = micros(p.meter.elapsed()).max(row.queued_us);
        row.outcome = if row.error.is_some() || row.status.is_some_and(|s| !row.kind.status_ok(s)) {
            RequestOutcome::Failed
        } else if p.complete {
            RequestOutcome::Ok
        } else {
            RequestOutcome::Aborted
        };
        if let Some(span) = p.span.take() {
            let since_queued = |us: u64| us.saturating_sub(row.queued_us);
            span.finish_request(
                &FinishedRequest {
                    dimse: row.kind.is_dimse(),
                    outcome: row.outcome.id(),
                    status: row.status,
                    retries: row.retries,
                    bytes_in: row.bytes_in,
                    bytes_out: row.bytes_out,
                    sent_us: row.sent_us.map(since_queued),
                    answered_us: row.headers_us.map(since_queued),
                },
                p.meter.wall(row.done_us),
            );
        }
        let from = row.sent_us.unwrap_or(row.queued_us);
        let sample = RequestSample {
            kind: row.kind,
            outcome: row.outcome,
            retried: row.retries > 0,
            headers_us: row.headers_us.map_or(UNSET, |h| h.saturating_sub(from)),
            total_us: row.done_us.saturating_sub(from),
            bytes_in: row.bytes_in,
            bytes_out: row.bytes_out,
            download_us: p.download_us,
        };
        let meter = p.meter.clone();
        meter.0.request_log.lock().unwrap_or_else(PoisonError::into_inner).add(sample, p.row);
    }
}

// ── DIMSE backend requests ────────────────────────────────────────────────────

/// What the thread driving one DIMSE operation reports back to its row.
struct DimseProgress {
    /// The request PDU went out, on the meter's clock; `UNSET` until it did.
    sent_us: AtomicU64,
    /// The first response PDU for it arrived; `UNSET` until it did.
    first_us: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    /// Datasets that crossed the wire either way, for the association's row.
    instances: AtomicU64,
    /// Time awaiting further PDUs of a transfer — the denominator of the row's
    /// receive rate, as `download_us` is for an HTTP one.
    stream_us: AtomicU64,
}

struct Driving {
    meter: OpMeter,
    progress: DimseProgress,
}

/// A handle for the thread that drives one DIMSE operation: while it is
/// [entered](Self::enter), that thread's association setup, PDU waits and
/// dataset bytes are part of the operation's row and phases.
///
/// The SCU is synchronous and layered — `collect_pdata` is four calls below
/// the backend — so the handle travels with the thread rather than through
/// every signature. Cloning it is cheap and `Send`, for the sub-operation
/// sessions a C-MOVE listener serves on threads of their own.
///
/// A default handle times nothing, so the SCU can be driven outside a metered
/// operation — the startup probe, tests — unchanged.
#[derive(Clone, Default)]
pub struct DimseDriver(Option<Arc<Driving>>);

impl DimseDriver {
    fn of(meter: &OpMeter) -> Self {
        Self(Some(Arc::new(Driving {
            meter: meter.clone(),
            progress: DimseProgress {
                sent_us: AtomicU64::new(UNSET),
                first_us: AtomicU64::new(UNSET),
                bytes_in: AtomicU64::new(0),
                bytes_out: AtomicU64::new(0),
                instances: AtomicU64::new(0),
                stream_us: AtomicU64::new(0),
            },
        })))
    }

    /// Make this the operation the current thread is driving, until the
    /// returned guard is dropped. Whatever it was driving before is restored,
    /// so a nested drive — a recovery C-GET inside a retrieve — leaves the
    /// outer one intact.
    pub fn enter(&self) -> Entered {
        Entered(dimse::swap(self.0.clone()))
    }

    /// Count the time since `started` as awaiting the PDUs of a transfer.
    ///
    /// For the shared C-MOVE listener, which serves every move on threads of
    /// its own and only learns whose instance it received once the C-STORE-RQ
    /// has been parsed — too late to have opened a span around the receive.
    pub fn streamed(&self, started: Instant) {
        let Some(d) = &self.0 else { return };
        let now = micros(d.meter.elapsed());
        let since = now.saturating_sub(micros(started.elapsed()));
        let span = d.meter.open_span_at(Phase::Stream, since);
        drop(span);
        d.progress.stream_us.fetch_add(now.saturating_sub(since), Ordering::Relaxed);
    }

    /// One dataset of `n` bytes received for this operation, on a thread that is
    /// not driving it — see [`Self::streamed`].
    pub fn received(&self, n: usize) {
        let Some(d) = &self.0 else { return };
        d.progress.bytes_in.fetch_add(n as u64, Ordering::Relaxed);
        d.progress.instances.fetch_add(1, Ordering::Relaxed);
        d.meter.0.bytes_in.fetch_add(n as u64, Ordering::Relaxed);
    }

    fn report(&self, pending: &mut Pending) {
        let Some(d) = &self.0 else { return };
        let row = &mut pending.row;
        let sent = d.progress.sent_us.load(Ordering::Relaxed);
        if sent != UNSET {
            row.sent_us.get_or_insert(sent);
        }
        let first = d.progress.first_us.load(Ordering::Relaxed);
        if first != UNSET {
            row.headers_us.get_or_insert(first);
        }
        row.bytes_in += d.progress.bytes_in.load(Ordering::Relaxed);
        row.bytes_out += d.progress.bytes_out.load(Ordering::Relaxed);
        pending.download_us += d.progress.stream_us.load(Ordering::Relaxed);
    }
}

/// Restores what the thread was driving before — see [`DimseDriver::enter`].
pub struct Entered(Option<Arc<Driving>>);

impl Drop for Entered {
    fn drop(&mut self) {
        dimse::swap(self.0.take());
    }
}

/// Timing hooks for the synchronous DIMSE SCU, measuring the phases where they
/// happen: inside the establishers, the P-DATA loops and the C-STORE writer.
///
/// Each one applies to the operation the calling thread is driving — see
/// [`DimseDriver`] — and does nothing on a thread driving none.
pub mod dimse {
    use std::cell::RefCell;
    use std::sync::{atomic::Ordering, Arc};

    use super::{micros, Driving, Phase, Span, UNSET};

    thread_local! {
        /// What this thread is driving, and the wait for the first response to
        /// the request it has outstanding.
        static DRIVING: RefCell<Option<(Arc<Driving>, Option<Span>)>> = const { RefCell::new(None) };
    }

    /// Install `next` and return what was there. The wait span of the outgoing
    /// drive is closed: a request outstanding when the thread turns to
    /// something else has no response to wait for on this thread.
    pub(super) fn swap(next: Option<Arc<Driving>>) -> Option<Arc<Driving>> {
        DRIVING
            .try_with(|cell| {
                cell.replace(next.map(|d| (d, None))).map(|(driving, _wait)| driving)
            })
            .unwrap_or(None)
    }

    fn with<T>(f: impl FnOnce(&mut Option<(Arc<Driving>, Option<Span>)>) -> T) -> Option<T> {
        DRIVING.try_with(|cell| f(&mut cell.borrow_mut())).ok()
    }

    /// Run `f` as the setup of an association: connecting, negotiating, and
    /// the pauses before a retry of a transient rejection.
    pub fn associating<T>(f: impl FnOnce() -> T) -> T {
        timed(Phase::Associate, f)
    }

    /// The dataset of a C-STORE is about to go out. The span covers writing it
    /// and awaiting its C-STORE-RSP, and ends when the guard is dropped.
    pub fn sending_span() -> Sending {
        Sending(with(|state| state.as_ref().map(|(d, _)| d.meter.open_span(Phase::Send))).flatten())
    }

    /// A C-STORE on the wire — see [`sending_span`]. Held for its drop, which
    /// closes the span.
    pub struct Sending(#[allow(dead_code)] Option<Span>);

    /// What this thread is driving, for a helper thread that serves part of the
    /// same operation: the sub-operation sessions of a C-MOVE.
    pub fn current() -> super::DimseDriver {
        super::DimseDriver(with(|state| state.as_ref().map(|(d, _)| Arc::clone(d))).flatten())
    }

    fn timed<T>(phase: Phase, f: impl FnOnce() -> T) -> T {
        let span = with(|state| state.as_ref().map(|(d, _)| d.meter.open_span(phase))).flatten();
        let out = f();
        drop(span);
        out
    }

    /// The request PDU has gone out: the wait for the first response to it
    /// starts here and ends with the next [`receiving`].
    pub fn requested() {
        with(|state| {
            if let Some((driving, wait)) = state {
                let _ = driving.progress.sent_us.compare_exchange(
                    UNSET,
                    micros(driving.meter.elapsed()),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                *wait = Some(driving.meter.open_span(Phase::Wait));
            }
        });
    }

    /// Await one PDU of the exchange: the wait for the peer's first response
    /// while one is outstanding, bandwidth from the peer after that.
    ///
    /// Never the wait for the operation to take an instance — that happens
    /// after `f` has returned, and counts as delivery.
    pub fn receiving<T>(f: impl FnOnce() -> T) -> T {
        let waiting = with(|state| state.as_ref().is_some_and(|(_, wait)| wait.is_some()))
            .unwrap_or(false);
        if !waiting {
            let t = std::time::Instant::now();
            let out = timed(Phase::Stream, f);
            let us = super::micros(t.elapsed());
            with(|state| {
                if let Some((driving, _)) = state {
                    driving.progress.stream_us.fetch_add(us, Ordering::Relaxed);
                }
            });
            return out;
        }
        let out = f();
        with(|state| {
            if let Some((driving, wait)) = state {
                let _ = driving.progress.first_us.compare_exchange(
                    UNSET,
                    micros(driving.meter.elapsed()),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                wait.take();
            }
        });
        out
    }

    /// One dataset of `n` bytes received from the peer.
    pub fn received(n: usize) {
        counted(n, |d| &d.progress.bytes_in, |m| &m.bytes_in);
    }

    /// One dataset of `n` bytes sent to the peer.
    pub fn sent(n: usize) {
        counted(n, |d| &d.progress.bytes_out, |m| &m.bytes_out);
    }

    /// The datasets and dataset bytes that have crossed the association this
    /// thread is driving, either way. Two readings bracket what one
    /// association carried — see `on_association` in the DIMSE backend.
    pub fn tally() -> (u64, u64) {
        with(|state| {
            state.as_ref().map_or((0, 0), |(d, _)| {
                (
                    d.progress.instances.load(Ordering::Relaxed),
                    d.progress.bytes_in.load(Ordering::Relaxed)
                        + d.progress.bytes_out.load(Ordering::Relaxed),
                )
            })
        })
        .unwrap_or((0, 0))
    }

    fn counted(
        n: usize,
        row: fn(&Driving) -> &std::sync::atomic::AtomicU64,
        op: fn(&super::MeterInner) -> &std::sync::atomic::AtomicU64,
    ) {
        with(|state| {
            if let Some((driving, _)) = state {
                row(driving).fetch_add(n as u64, Ordering::Relaxed);
                driving.progress.instances.fetch_add(1, Ordering::Relaxed);
                op(&driving.meter.0).fetch_add(n as u64, Ordering::Relaxed);
            }
        });
    }
}
