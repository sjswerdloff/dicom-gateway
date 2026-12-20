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

// ── DIMSE C-STORE delivery ────────────────────────────────────────────────────

/// Flattens the per-scope retrieve receivers into one instance stream.
/// Scope errors (missing UIDs, failed retrieve) and stream errors are counted
/// into `failed`; `next` only ever yields successfully retrieved instances.
struct InstanceStream<'a> {
    backend: &'a Backend,
    matches: std::slice::Iter<'a, InMemDicomObject>,
    level: &'a str,
    token: Option<&'a str>,
    meter: &'a OpMeter,
    rx: Option<mpsc::Receiver<anyhow::Result<InstanceData>>>,
}

impl<'a> InstanceStream<'a> {
    fn new(
        backend: &'a Backend,
        matches: &'a [InMemDicomObject],
        level: &'a str,
        token: Option<&'a str>,
        meter: &'a OpMeter,
    ) -> Self {
        Self { backend, matches: matches.iter(), level, token, meter, rx: None }
    }

    async fn next(&mut self, failed: &mut u16) -> Option<InstanceData> {
        loop {
            let meter = self.meter;
            if let Some(rx) = &mut self.rx {
                match meter.backend(rx.recv()).await {
                    Some(Ok(data)) => return Some(data),
                    Some(Err(e)) => {
                        warn!(error = %e, "execute_push: retrieve stream error");
                        *failed = failed.saturating_add(crate::error::GatewayError::failed_instances(&e));
                    }
                    None => self.rx = None,
                }
                continue;
            }
            let obj = self.matches.next()?;
            match extract_scope(obj, self.level) {
                None => {
                    warn!("execute_push: match missing UIDs, skipping");
                    *failed += 1;
                }
                Some(scope) => match meter.backend(self.backend.retrieve(&scope, self.token, &RetrieveOptions::default())).await {
                    Ok(rx) => self.rx = Some(rx),
                    Err(e) => {
                        warn!(error = %e, "execute_push: retrieve failed");
                        *failed += 1;
                    }
                },
            }
        }
    }
}

/// The distinct SOP classes and the instance count of every scope in
/// `matches`, from backend metadata (`list_sop_classes`, one QIDO-RS query per
/// scope for the DICOMweb backend). `None` when the backend has no cheap
/// listing for one of them, or it failed.
async fn list_scopes(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    token: Option<&str>,
) -> Option<ScopeInventory> {
    let mut listed = ScopeInventory::default();
    for obj in matches {
        let Some(scope) = extract_scope(obj, level) else { continue };
        match backend.list_sop_classes(&scope, token).await {
            Ok(Some(mut inventory)) => {
                listed.sop_classes.append(&mut inventory.sop_classes);
                listed.instances += inventory.instances;
            }
            Ok(None) => return None,
            Err(e) => {
                warn!(error = %e, "execute_push: SOP-class listing failed; proposing standard storage classes");
                return None;
            }
        }
    }
    Some(listed)
}

/// SOP-class / transfer-syntax pairs to propose for the outbound association,
/// and the number of instances in scope when the backend could count them.
///
/// Preferred: the distinct SOP classes `listed` from backend metadata, each
/// proposed with the first instance's transfer syntax (every proposed context
/// also offers Explicit and Implicit VR LE as alternatives). Fallback when the
/// backend has no cheap listing: the base list — the standard storage
/// SOP-class list, the operator's `extra_sop_classes`, and the classes the
/// DIMSE backend learned. The first instance's own class comes first, so the
/// association's context limit never leaves it out. An instance whose class
/// still has no accepted context is delivered over a supplementary
/// association (see `push_dimse_one`).
fn negotiate_sop_pairs(
    backend: &Backend,
    listed: Option<ScopeInventory>,
    first: &InstanceData,
    extra_sop_classes: &[String],
) -> (Vec<(String, String)>, Option<usize>) {
    let listed = listed.filter(|l| !l.sop_classes.is_empty());
    let mut ordered = vec![first.sop_class_uid.clone()];
    let total = match listed {
        Some(listed) => {
            ordered.extend(listed.sop_classes);
            Some(listed.instances)
        }
        None => {
            ordered.extend(STORAGE_SOP_CLASSES.iter().map(|c| c.to_string()));
            ordered.extend(extra_sop_classes.iter().map(|c| c.trim().to_string()));
            ordered.extend(backend.learned_sop_classes());
            None
        }
    };
    let mut seen = std::collections::HashSet::new();
    let pairs: Vec<(String, String)> = ordered
        .into_iter()
        .filter(|c| !c.is_empty() && seen.insert(c.clone()))
        .map(|c| (c, first.transfer_syntax.clone()))
        .collect();
    info!(contexts = pairs.len(), source = if total.is_some() { "listed" } else { "base" },
          "execute_push: C-STORE storage negotiation");
    (pairs, total)
}

/// Where the C-STORE sub-operations go.
struct CStoreTarget {
    cfg: DimseClientConfig,
    gateway: Arc<GatewayState>,
    move_originator: Option<(String, u16)>,
    dest_aet: String,
    dest_addr: String,
}

impl CStoreTarget {
    /// Times one association to the destination for the Performance tab, and
    /// for the trace of the operation `meter` times, from its first connect
    /// attempt until it is dropped.
    fn assoc_meter(&self, meter: &OpMeter) -> AssocMeter {
        let gateway = &self.gateway;
        AssocMeter::outbound(
            Arc::clone(&gateway.perf),
            gateway.next_seq(),
            self.dest_addr.clone(),
            &self.dest_aet,
            AssocPurpose::Destination,
        )
        .part_of(meter)
    }
}

/// How a failed association request is filed: a peer that kept rejecting it
/// as transient is busy, anything else a failed negotiation.
fn establish_outcome(e: &GatewayError) -> AssocOutcome {
    match e {
        GatewayError::BackendBusy(_) => AssocOutcome::PeerBusy,
        _ => AssocOutcome::NegotiationFailed,
    }
}

/// How one instance's C-STORE ended.
enum SubOp {
    Completed,
    Failed { sop: String },
}

/// What the delivery workers and the stream feeder tell the driver.
enum Event {
    SubOp(SubOp),
    /// The retrieve lost this many instances before they reached a worker.
    RetrieveFailed(u16),
    /// The stream is exhausted: this many instances will each report a `SubOp`.
    StreamEnd { dispatched: usize },
    /// A worker exited.
    Exited,
}

/// The workers of one delivery, for deciding when to start another and for
/// noticing that none is left.
#[derive(Default)]
struct PoolState {
    /// Started and not yet exited.
    live: usize,
    /// Still establishing their association.
    connecting: usize,
    /// Holding an established association.
    connected: usize,
    /// Every worker has exited and the queue is closed.
    closed: bool,
}

/// State the driver shares with the worker threads.
struct Shared {
    target: CStoreTarget,
    token: Option<String>,
    meter: OpMeter,
    sop_pairs: Vec<(String, String)>,
    /// The work queue. Only workers lock it, so an idle worker blocking on it
    /// never holds up the driver.
    queue: std::sync::Mutex<mpsc::Receiver<InstanceData>>,
    /// Instances whose association broke under them, for another association
    /// to deliver. Each gets one more attempt only.
    retry: std::sync::Mutex<VecDeque<InstanceData>>,
    events: mpsc::UnboundedSender<Event>,
    pool: std::sync::Mutex<PoolState>,
    /// An extra association was refused, or dropped before it stored anything,
    /// during this delivery: open no more.
    extras_off: AtomicBool,
    audit: Option<TransferAudit>,
}

impl Shared {
    fn pool(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.pool.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn retry(&self) -> std::sync::MutexGuard<'_, VecDeque<InstanceData>> {
        self.retry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next instance for a worker, and whether it is a retry. Retries go
    /// first, but only to a `proven` worker — the first association, or one
    /// that has stored something: a destination that drops extra associations
    /// would drop a fresh one's retry too. A worker blocked on an idle queue
    /// picks a retry up with the next queued instance or, at the latest, when
    /// the queue ends.
    fn next_instance(&self, proven: bool) -> Option<(InstanceData, bool)> {
        let retry = || if proven { self.retry().pop_front() } else { None };
        if let Some(data) = retry() {
            return Some((data, true));
        }
        match self.queue.lock().unwrap_or_else(PoisonError::into_inner).blocking_recv() {
            Some(data) => Some((data, false)),
            None => retry().map(|data| (data, true)),
        }
    }

    fn dest_label(&self) -> String {
        format!("{}@{}", self.target.dest_aet, self.target.dest_addr)
    }

    fn send(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// Whether the feeder should open another association now: instances are
    /// queuing up, no association is still being set up, fewer than `max`
    /// are open, and none was refused during this delivery.
    fn wants_extra(&self, queue_full: bool, max: usize) -> bool {
        if !queue_full || self.extras_off.load(Ordering::Relaxed) {
            return false;
        }
        let pool = self.pool();
        !pool.closed && pool.connecting == 0 && pool.live < max
    }
}

/// Start a worker unless every earlier one has already exited.
fn spawn_worker(shared: &Arc<Shared>, primary: bool) {
    {
        let mut pool = shared.pool();
        if pool.closed {
            return;
        }
        pool.live += 1;
        pool.connecting += 1;
    }
    let shared = Arc::clone(shared);
    tokio::task::spawn_blocking(move || run_worker(&shared, primary));
}

/// Stream instances from the backend to a DIMSE destination over up to
/// `associations` parallel C-STORE associations.
///
/// The first instance is awaited *before* connecting, so an empty retrieve
/// never opens a connection. Association negotiation uses backend metadata
/// instead of the (not yet retrieved) instances, listed while the first
/// instance downloads; each subsequent instance is delivered as it arrives,
/// overlapping the backend download.
///
/// Instances go through a bounded queue to worker threads, each owning one
/// association. The first worker starts with the first instance; another
/// starts only when the queue is full, so a small move still opens exactly one
/// association. Each worker connects before it takes an instance, so a slow or
/// refused extra association never holds one. The driver applies the workers'
/// outcomes to `result` and reports progress; it returns once every instance
/// has an outcome and every established association is released.
#[allow(clippy::too_many_arguments)]
async fn push_dimse_streaming(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    target: CStoreTarget,
    associations: usize,
    token: Option<&str>,
    meter: &OpMeter,
    audit: Option<TransferAudit>,
    result: &mut SendResult,
    on_progress: &mut impl FnMut(SendResult),
) {
    let mut stream = InstanceStream::new(backend, matches, level, token, meter);

    // The listing does not need the first instance, so it runs while that
    // downloads rather than after it. Only the first instance is waited for
    // here — as the metered backend wait; the listing's remainder, if any,
    // is waited for below. An empty retrieve drops the listing unfinished.
    // Scoped to the meter, so the backend times the listing for this
    // operation, although it runs beside the metered wait.
    let mut listing = pin!(maybe_done(meter.scoped(list_scopes(backend, matches, level, token))));
    let first = {
        let mut first = pin!(stream.next(&mut result.failed));
        poll_fn(|cx| {
            let _ = listing.as_mut().poll(cx);
            first.as_mut().poll(cx)
        })
        .await
    };
    let Some(first) = first else {
        on_progress(result.clone());
        return;
    };
    meter.backend(listing.as_mut()).await;
    let listed = listing.as_mut().take_output().flatten();

    let (sop_pairs, total) = negotiate_sop_pairs(backend, listed, &first, &target.cfg.extra_sop_classes);
    if let Some(total) = total {
        result.remaining = u16::try_from(total).unwrap_or(u16::MAX);
    }

    let (queue_tx, queue_rx) = mpsc::channel::<InstanceData>(associations);
    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<Event>();
    let shared = Arc::new(Shared {
        target,
        token: token.map(String::from),
        meter: meter.clone(),
        sop_pairs,
        queue: std::sync::Mutex::new(queue_rx),
        retry: Default::default(),
        events: events_tx,
        pool: Default::default(),
        extras_off: AtomicBool::new(false),
        audit,
    });

    // Feeds the queue. A separate future rather than a `select!` arm: a
    // retrieve call cancelled half-way would lose its scope.
    let feeder = async {
        spawn_worker(&shared, true);
        let mut dispatched = 0usize;
        let mut next = Some(first);
        while let Some(data) = next.take() {
            dispatched += 1;
            if shared.wants_extra(queue_tx.capacity() == 0, associations) {
                spawn_worker(&shared, false);
            }
            // Fails only once every worker has exited: nothing is left to
            // deliver over, as when the one association failed.
            if let Err(mpsc::error::SendError(data)) = queue_tx.send(data).await {
                shared.send(Event::SubOp(SubOp::Failed { sop: data.sop_instance_uid }));
            }
            let mut lost = 0u16;
            next = stream.next(&mut lost).await;
            if lost > 0 {
                shared.send(Event::RetrieveFailed(lost));
            }
        }
        // Idle workers see the queue end and release their associations.
        drop(queue_tx);
        shared.send(Event::StreamEnd { dispatched });
    };

    let driver = async {
        let mut expected = None;
        let mut finished = 0usize;
        // Workers still setting up an association are not waited for: they
        // find the queue closed and release on their own.
        while expected != Some(finished) || shared.pool().connected > 0 {
            let Some(event) = events_rx.recv().await else { break };
            match event {
                Event::SubOp(SubOp::Completed) => {
                    finished += 1;
                    result.completed += 1;
                    result.remaining = result.remaining.saturating_sub(1);
                }
                Event::SubOp(SubOp::Failed { sop }) => {
                    finished += 1;
                    result.failed += 1;
                    result.failed_uids.push(sop);
                    result.remaining = result.remaining.saturating_sub(1);
                }
                Event::RetrieveFailed(n) => {
                    result.failed = result.failed.saturating_add(n);
                    result.remaining = result.remaining.saturating_sub(n);
                }
                Event::StreamEnd { dispatched } => {
                    expected = Some(dispatched);
                    continue;
                }
                Event::Exited => continue,
            }
            on_progress(result.clone());
        }
    };

    tokio::join!(feeder, driver);
}

/// One delivery worker, on a blocking thread: establish an association, then
/// C-STORE instances from the queue until it ends.
fn run_worker(shared: &Shared, primary: bool) {
    let exit = WorkerExit { shared, connected: Cell::new(false), in_flight: Cell::new(None) };
    let (cfg, meter) = (&shared.target.cfg, &shared.meter);
    let token = shared.token.as_deref();
    let mut assoc_meter = shared.target.assoc_meter(meter);
    // TLS and plain associations carry different socket types, hence the two
    // arms; both feed the same generic delivery loop.
    let refused = if cfg.use_tls_enabled() {
        match meter.delivery(|| establish_association_cstore_tls(cfg, &shared.sop_pairs, token)) {
            Ok(assoc) => return deliver_queue(assoc, &exit, assoc_meter, primary),
            Err(e) => e,
        }
    } else {
        match meter.delivery(|| establish_association_cstore(cfg, &shared.sop_pairs, token)) {
            Ok(assoc) => return deliver_queue(assoc, &exit, assoc_meter, primary),
            Err(e) => e,
        }
    };
    assoc_meter.set_outcome(establish_outcome(&refused));

    let dest = shared.dest_label();
    if primary {
        warn!(destination = %dest, error = %refused, "execute_push: C-STORE association failed");
    } else {
        shared.extras_off.store(true, Ordering::Relaxed);
        note_refused_extra(&dest, &refused);
    }
}

/// Log a refused extra association at `info` the first time per destination
/// in this process, at `debug` after that. Later moves still try: a
/// destination that was only busy is not locked out for good.
fn note_refused_extra(dest: &str, error: &dyn std::fmt::Display) {
    static SEEN: OnceLock<std::sync::Mutex<HashSet<String>>> = OnceLock::new();
    let first = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(dest.to_string());
    if first {
        info!(destination = %dest, error = %error,
              "destination does not accept additional associations; continuing with fewer");
    } else {
        debug!(destination = %dest, error = %error, "additional C-STORE association refused");
    }
}

/// C-STORE instances from the queue over `assoc` until the queue ends or the
/// association breaks, then release it.
///
/// An instance lost to a broken association goes back for another
/// association, once. Some destinations accept more associations than they
/// serve and drop the extra ones on their first C-STORE; an extra association
/// that breaks before it stored anything counts as refused, so no more open.
fn deliver_queue<S: Read + Write + CloseSocket>(
    mut assoc: ClientAssociation<S>,
    exit: &WorkerExit<'_>,
    mut assoc_meter: AssocMeter,
    primary: bool,
) {
    let shared = exit.shared;
    assoc_meter.established(&shared.target.dest_aet);
    {
        let mut pool = shared.pool();
        pool.connecting -= 1;
        pool.connected += 1;
    }
    exit.connected.set(true);

    let mut msg_id: u16 = 1;
    let mut answered = 0usize;
    while let Some((data, retried)) = shared.next_instance(primary || answered > 0) {
        let sop = data.sop_instance_uid.clone();
        exit.in_flight.set(Some(sop.clone()));
        let spare = (!retried).then(|| data.clone());
        let (outcome, usable) = push_dimse_one(&mut assoc, &mut assoc_meter, data, msg_id, shared, retried);
        msg_id = msg_id.wrapping_add(1);
        if usable {
            exit.in_flight.set(None);
            shared.send(Event::SubOp(outcome));
            answered += 1;
            continue;
        }
        // The association broke. The other workers carry on with the rest.
        if !primary && answered == 0 {
            shared.extras_off.store(true, Ordering::Relaxed);
            note_refused_extra(&shared.dest_label(), &"association dropped before its first C-STORE completed");
        }
        match spare {
            Some(data) => {
                info!(sop = %sop, "execute_push: association lost; retrying the instance on another association");
                shared.retry().push_back(data);
            }
            None => shared.send(Event::SubOp(outcome)),
        }
        exit.in_flight.set(None);
        let _ = assoc.abort();
        return;
    }
    if release_completed(&shared.meter.delivery(|| assoc.release())) {
        assoc_meter.set_outcome(AssocOutcome::Released);
    }
}

/// Accounts for a worker leaving, however it leaves. The last one out closes
/// the queue and fails what is still in it and in the retries — nothing else
/// would deliver it.
struct WorkerExit<'a> {
    shared: &'a Shared,
    connected: Cell<bool>,
    /// The instance taken from the queue and not yet reported.
    in_flight: Cell<Option<String>>,
}

impl Drop for WorkerExit<'_> {
    fn drop(&mut self) {
        let shared = self.shared;
        if let Some(sop) = self.in_flight.take() {
            shared.send(Event::SubOp(SubOp::Failed { sop }));
        }
        let last = {
            let mut pool = shared.pool();
            if self.connected.get() {
                pool.connected -= 1;
            } else {
                pool.connecting -= 1;
            }
            pool.live -= 1;
            pool.closed |= pool.live == 0;
            pool.live == 0
        };
        if last {
            let mut queue = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
            queue.close();
            let retries = std::mem::take(&mut *shared.retry());
            for data in std::iter::from_fn(|| queue.try_recv().ok()).chain(retries) {
                shared.send(Event::SubOp(SubOp::Failed { sop: data.sop_instance_uid }));
            }
        }
        shared.send(Event::Exited);
    }
}

/// Deliver one instance via C-STORE on an established association. Returns
/// the outcome and whether the association is still usable — it is not after
/// a transport failure, as opposed to a failure status from the destination.
/// An instance whose first attempt broke the association is retried
/// elsewhere, so only a usable outcome or a `retried` one is final and audited.
fn push_dimse_one<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    assoc_meter: &mut AssocMeter,
    data: InstanceData,
    msg_id: u16,
    shared: &Shared,
    retried: bool,
) -> (SubOp, bool) {
    let audited = shared.audit.as_ref().map(|audit| (audit, instance_ids(&data), data.sop_class_uid.clone()));
    let (outcome, usable) = push_dimse_attempt(assoc, assoc_meter, data, msg_id, shared);
    if let Some((audit, ids, sop_class)) = audited
        && (usable || retried)
    {
        audit.add(&ids, &sop_class, Some(matches!(outcome, SubOp::Completed)), Some(true));
    }
    (outcome, usable)
}

fn push_dimse_attempt<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    assoc_meter: &mut AssocMeter,
    data: InstanceData,
    msg_id: u16,
    shared: &Shared,
) -> (SubOp, bool) {
    let target = &shared.target;
    let CStoreTarget { gateway, move_originator, dest_aet, dest_addr, .. } = target;
    let move_originator = move_originator.as_ref().map(|(a, m)| (a.as_str(), *m));
    let (token, meter) = (shared.token.as_deref(), &shared.meter);

    let sop_class = data.sop_class_uid;
    let sop_inst  = data.sop_instance_uid.clone();
    let data_ts   = data.transfer_syntax;
    let raw_bytes = match data.payload.bytes() {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!(error = %e, sop = %sop_inst, "execute_push: cannot read instance");
            return (SubOp::Failed { sop: sop_inst }, true);
        }
    };

    // Extract study / series UIDs for TUI display (best-effort, early-stop read).
    let (study_uid, series_uid) = extract_transfer_uids(&raw_bytes, &data_ts);

    // Look up the accepted presentation context for this SOP class.
    let pc_info = assoc.presentation_contexts().iter()
        .find(|pc| pc.abstract_syntax == sop_class)
        .map(|pc| (pc.id, pc.transfer_syntax.clone()));

    let mut usable = true;
    let outcome = match pc_info {
        Some((pc_id, negotiated_ts)) => transcode_dataset(raw_bytes, &data_ts, &negotiated_ts)
            .and_then(|bytes| {
                let sent = send_cstore(assoc, pc_id, &sop_class, &sop_inst, bytes, msg_id, move_originator, meter);
                usable = note_stored(&sent, assoc_meter);
                sent
            }),
        // The up-front proposal did not cover this class — the backend could
        // not list its classes, or the destination refused that context.
        // Propose exactly this instance's class on an association of its own
        // rather than dropping the instance.
        None => {
            info!(sop_class = %sop_class, sop = %sop_inst,
                  "execute_push: no accepted PC; delivering over a supplementary association");
            store_supplementary(target, token, &sop_class, &sop_inst, raw_bytes, &data_ts, move_originator, meter)
        }
    };

    match outcome {
        Ok(size) => {
            info!(sop = %sop_inst, "execute_push: delivered via C-STORE");
            meter.instance(&sop_class, &sop_inst);
            meter.bytes(size);
            meter.first();
            gateway.push_outgoing(TransferEntry {
                seq: 0, // numbered on push
                sop_instance_uid: sop_inst,
                sop_class_uid: sop_class,
                study_instance_uid: study_uid,
                series_instance_uid: series_uid,
                peer_aet: dest_aet.clone(),
                peer_addr: dest_addr.clone(),
                incoming: false,
                protocol: TransferProtocol::Dimse,
                time: SystemTime::now(),
            });
            (SubOp::Completed, true)
        }
        Err(e) => {
            warn!(sop = %sop_inst, error = %e, "execute_push: C-STORE failed");
            (SubOp::Failed { sop: sop_inst }, usable)
        }
    }
}

/// C-STORE one instance on `pc_id`; returns the bytes sent.
#[allow(clippy::too_many_arguments)]
fn send_cstore<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    sop_class: &str,
    sop_inst: &str,
    bytes: Bytes,
    msg_id: u16,
    move_originator: Option<(&str, u16)>,
    meter: &OpMeter,
) -> anyhow::Result<u64> {
    let size = bytes.len() as u64;
    meter.delivery(|| execute_cstore(assoc, pc_id, sop_class, sop_inst, bytes, msg_id, move_originator))?;
    Ok(size)
}

/// Count a C-STORE the destination answered on `assoc_meter`. Returns whether
/// it was answered — whether the association is still usable: a failure
/// status is an answer, a transport failure is not.
fn note_stored(sent: &anyhow::Result<u64>, assoc_meter: &mut AssocMeter) -> bool {
    let answered = sent
        .as_ref()
        .err()
        .is_none_or(|e| matches!(e.downcast_ref(), Some(GatewayError::DimseStatus(_))));
    if answered {
        assoc_meter.stored(sent.as_ref().ok().copied());
    }
    answered
}

/// Deliver one instance over an association proposing only its own class.
#[allow(clippy::too_many_arguments)]
fn store_supplementary(
    target: &CStoreTarget,
    token: Option<&str>,
    sop_class: &str,
    sop_inst: &str,
    raw_bytes: Bytes,
    data_ts: &str,
    move_originator: Option<(&str, u16)>,
    meter: &OpMeter,
) -> anyhow::Result<u64> {
    let cfg = &target.cfg;
    let pairs = [(sop_class.to_string(), data_ts.to_string())];
    let mut assoc_meter = target.assoc_meter(meter);
    if cfg.use_tls_enabled() {
        let assoc = meter.delivery(|| establish_association_cstore_tls(cfg, &pairs, token));
        let assoc = note_established(assoc, &mut assoc_meter, &target.dest_aet)?;
        store_and_release(assoc, &mut assoc_meter, sop_class, sop_inst, raw_bytes, data_ts, move_originator, meter)
    } else {
        let assoc = meter.delivery(|| establish_association_cstore(cfg, &pairs, token));
        let assoc = note_established(assoc, &mut assoc_meter, &target.dest_aet)?;
        store_and_release(assoc, &mut assoc_meter, sop_class, sop_inst, raw_bytes, data_ts, move_originator, meter)
    }
}

/// Pass an association request's result through, noting it on `assoc_meter`.
fn note_established<T>(
    result: Result<T, GatewayError>,
    assoc_meter: &mut AssocMeter,
    dest_aet: &str,
) -> Result<T, GatewayError> {
    match &result {
        Ok(_) => assoc_meter.established(dest_aet),
        Err(e) => assoc_meter.set_outcome(establish_outcome(e)),
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn store_and_release<S: Read + Write + CloseSocket>(
    mut assoc: ClientAssociation<S>,
    assoc_meter: &mut AssocMeter,
    sop_class: &str,
    sop_inst: &str,
    raw_bytes: Bytes,
    data_ts: &str,
    move_originator: Option<(&str, u16)>,
    meter: &OpMeter,
) -> anyhow::Result<u64> {
    let outcome = assoc.presentation_contexts().iter()
        .find(|pc| pc.abstract_syntax == sop_class)
        .map(|pc| (pc.id, pc.transfer_syntax.clone()))
        .ok_or_else(|| anyhow!("destination does not accept SOP class {sop_class}"))
        .and_then(|(pc_id, ts)| {
            let bytes = transcode_dataset(raw_bytes, data_ts, &ts)?;
            let sent = send_cstore(&mut assoc, pc_id, sop_class, sop_inst, bytes, 1, move_originator, meter);
            note_stored(&sent, assoc_meter);
            sent
        });
    if release_completed(&meter.delivery(|| assoc.release())) {
        assoc_meter.set_outcome(AssocOutcome::Released);
    }
    outcome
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
