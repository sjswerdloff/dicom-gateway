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
//! DIMSE SCU backend: reach a PACS via C-ECHO / C-FIND / C-GET / C-MOVE / C-STORE.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{anyhow, Result};
use dicom_object::InMemDicomObject;
use dicom_ul::association::{CloseSocket, SyncAssociation};
use dicom_ul::ClientAssociation;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::config::{aet_implied_port, DimseClientConfig, DimseService, RetrieveMethod};
use crate::error::GatewayError;
use crate::dimse::scu::{
    cfind::{execute_cfind, execute_cfind_with, find_study_root_pc, FindExchange, Identifier},
    cget::{execute_cget_with, find_study_root_get_pc, CGetOutcome, CGetResult},
    client::{
        establish_association, establish_association_cget, establish_association_cget_tls,
        establish_association_cmove, establish_association_cmove_tls,
        establish_association_cstore, establish_association_cstore_tls,
        establish_association_echo, establish_association_echo_tls, establish_association_tls,
        STUDY_ROOT_FIND,
    },
    cmove::{execute_cmove_with, find_study_root_move_pc},
    move_listener::MoveTicket,
    contexts::{StorageContexts, MAX_PRESENTATION_CONTEXTS},
    cstore::execute_cstore,
    echo::execute_cecho,
    encode::{encode_empty, encode_identifier_dataset, encode_str, encode_uid},
};
pub(super) use crate::dimse::scu::move_listener::CMoveListener;
use crate::dimse::scp::pdu::transcode_dataset;
use crate::dimse::STORAGE_SOP_CLASSES;
use crate::limits::{FairPool, PoolError, PoolLease, PoolPermit};
use crate::perf::{
    self, AssocMeter, AssocOutcome, BackendPhases, BackendRequest, OutboundAssocs, RequestKind,
};

use super::dimse_assoc::{on_conn, Conn, IdlePool, Open, PoolKey, Service};
use super::learned::{LearnedClasses, RecoveryRecord};
use super::{FindQuery, InstanceData, InstanceId, RetrieveOptions, Stored};

mod cget;
mod store;

use cget::{cget_retrieve, scope_path, Scu};
pub(super) use store::{store, store_batch, store_stream};

impl From<CGetResult> for InstanceData {
    fn from(r: CGetResult) -> Self {
        Self {
            sop_class_uid: r.sop_class_uid,
            sop_instance_uid: r.sop_instance_uid,
            transfer_syntax: r.transfer_syntax_uid,
            payload: r.dataset_bytes.into(),
        }
    }
}

/// The sub-operation listener a C-MOVE retrieve needs, when `retrieve_method`
/// resolves to C-MOVE.
///
/// Bound once, at backend construction, and kept for the process's life: two
/// concurrent retrieves used to bind the same port, and the second one failed.
/// `None` when the backend never retrieves by C-MOVE.
pub(super) fn bind_move_listener(
    config: &DimseClientConfig,
) -> Result<Option<Arc<CMoveListener>>> {
    if config.effective_retrieve_method() != Some(RetrieveMethod::CMove) {
        return Ok(None);
    }
    let move_aet = config.move_aet.clone().ok_or_else(|| {
        anyhow!("retrieve_method = \"c_move\" requires move_aet")
    })?;
    let move_port = config
        .move_port
        .or_else(|| aet_implied_port(&move_aet))
        .ok_or_else(|| anyhow!("C-MOVE: move_port not set and move_aet does not encode a port"))?;
    CMoveListener::bind(&move_aet, move_port, config.max_pdu_length)
        .map(Some)
        .map_err(anyhow::Error::from)
}

/// Instances a retrieve reads ahead of the consumer. The byte budget
/// ([`super::ReadAheadBudget`]) is what really bounds the memory; this is the
/// item count, and it has to be generous enough not to bind first — a C-MOVE
/// listener serves up to sixteen sub-operation sessions, and with four slots
/// they all queued behind each other.
const RETRIEVE_READ_AHEAD: usize = 32;

/// One operation's hold on the outbound-association pool: the lease that gives
/// it a fair share of `max_connections`, and the permit for the association it
/// is about to open.
///
/// A slot is held for a whole operation — including an entire C-GET/C-MOVE
/// transfer, recovery included — so a queued caller can otherwise wait for
/// minutes with no way to surface back-pressure. The extra associations of a
/// split retrieve take further permits on the *same* lease, so what the pool
/// shares fairly is the retrieve, not each of its associations.
struct Slot {
    lease: Arc<PoolLease>,
    permit: PoolPermit,
}

/// Take a slot, giving up after `acquire_timeout_secs`.
///
/// The pool is fair between *operations*, not between waiters: a lease may hold
/// only `max_connections / live operations` permits at a time, so a study
/// download over several associations cannot leave a QIDO C-FIND queued behind
/// it for the whole transfer. `max_connections` stays the ceiling on
/// associations open to the PACS, which is what its own limit is set against.
async fn acquire_permit(config: &DimseClientConfig, pool: &Arc<FairPool>) -> Result<Slot> {
    acquire_on(config, pool.lease()).await
}

async fn acquire_on(config: &DimseClientConfig, lease: Arc<PoolLease>) -> Result<Slot> {
    match lease.acquire().await {
        Ok(permit) => Ok(Slot { lease, permit }),
        Err(PoolError::Timeout) => Err(anyhow::Error::new(GatewayError::BackendBusy(format!(
            "no outbound DIMSE association free after {}s (all {} in use)",
            config.acquire_timeout_secs, config.max_connections,
        )))),
        Err(PoolError::Closed) => Err(anyhow!("outbound DIMSE association pool closed")),
    }
}

/// Take a slot for a C-FIND or C-ECHO: an idle association for `key` with its
/// permit when there is one, which costs no wait and no association setup;
/// a permit for a new association otherwise.
async fn pooled_slot(
    config: &DimseClientConfig,
    pool: &Arc<FairPool>,
    idle: &IdlePool,
    key: &PoolKey,
) -> Result<(Slot, Option<Open>)> {
    let lease = pool.lease();
    if let Some((open, parked)) = idle.take(key) {
        let permit = lease.adopt(parked);
        return Ok((Slot { lease, permit }, Some(open)));
    }
    acquire_on(config, lease).await.map(|slot| (slot, None))
}

/// What one operation on a poolable association came to.
struct Pooled<T> {
    out: Result<T>,
    /// The PACS answered at all. A request that met an association the PACS
    /// had already closed gets no answer, and is safe to send again.
    answered: bool,
    /// The association is fit for another operation.
    reusable: bool,
}

/// Drive one C-FIND or C-ECHO on `reused`, an idle association taken for
/// `key`, or on a new one, and keep the association for the next operation
/// with the same key afterwards.
///
/// A PACS may close an idle association without a word. A request on a
/// reused association that failed before any response is therefore sent
/// once more, on a new association; C-FIND and C-ECHO are idempotent, which
/// makes that safe. Only a successful operation leaves its association in
/// the pool: after an error or a failure status its state is not worth the
/// risk.
#[allow(clippy::too_many_arguments)]
fn on_pooled_association<T>(
    cfg: &DimseClientConfig,
    assocs: &OutboundAssocs,
    idle: &IdlePool,
    key: PoolKey,
    slot: Slot,
    reused: Option<Open>,
    open: impl Fn() -> crate::error::Result<Conn>,
    mut drive: impl FnMut(&mut Open) -> Pooled<T>,
) -> Result<T> {
    let mut fresh = reused.is_none();
    let mut assoc = match reused {
        Some(assoc) => assoc,
        None => Open::establish(cfg, assocs, &open)?,
    };
    loop {
        let Pooled { out, answered, reusable } = assoc.drive(&mut drive);
        if let Err(e) = &out
            && !answered
            && !fresh
        {
            info!(error = %e, "A reused DIMSE association failed before any response; \
                               retrying on a new one");
            drop(assoc);
            assoc = Open::establish(cfg, assocs, &open)?;
            fresh = true;
            continue;
        }
        match (&out, reusable) {
            (Ok(_), true) => idle.put(key, assoc, slot.permit),
            (Ok(_), false) => assoc.release(),
            (Err(_), _) => drop(assoc),
        }
        return out;
    }
}

fn open_find(cfg: &DimseClientConfig, token: Option<&str>) -> crate::error::Result<Conn> {
    if cfg.use_tls_enabled() {
        establish_association_tls(cfg, token).map(Conn::Tls)
    } else {
        establish_association(cfg, token).map(Conn::Plain)
    }
}

fn open_echo(cfg: &DimseClientConfig, token: Option<&str>) -> crate::error::Result<Conn> {
    if cfg.use_tls_enabled() {
        establish_association_echo_tls(cfg, token).map(Conn::Tls)
    } else {
        establish_association_echo(cfg, token).map(Conn::Plain)
    }
}

fn open_cget(
    cfg: &DimseClientConfig,
    contexts: &StorageContexts,
    token: Option<&str>,
) -> crate::error::Result<Conn> {
    if cfg.use_tls_enabled() {
        establish_association_cget_tls(cfg, contexts, token).map(Conn::Tls)
    } else {
        establish_association_cget(cfg, contexts, token).map(Conn::Plain)
    }
}

/// A failure status the PACS answered with: the association it came on is
/// still in a known state, unlike after a broken exchange.
fn refused(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<GatewayError>(),
        Some(GatewayError::DimseStatus(_) | GatewayError::BadQuery(_))
    )
}

/// Open one association to the PACS and drive it, filing it as an outbound
/// association of the backend: how long negotiation took (the *associate*
/// phase), what it carried, and how it ended.
///
/// Every way out leaves a row — the meter records itself when dropped — and a
/// rejected association is filed as a failed negotiation, which is what makes
/// a PACS at its limit visible in the Associations table.
fn on_association<A, T>(
    cfg: &DimseClientConfig,
    assocs: &OutboundAssocs,
    open: impl FnOnce() -> crate::error::Result<A>,
    drive: impl FnOnce(A) -> Result<T>,
) -> Result<T> {
    let mut meter = assocs.start(format!("{}:{}", cfg.host, cfg.port), &cfg.called_ae_title);
    let before = perf::dimse::tally();
    let assoc = open()?;
    if let Some(meter) = &mut meter {
        meter.established(&cfg.called_ae_title);
    }
    let out = drive(assoc);
    if let Some(meter) = &mut meter {
        let (instances, bytes) = perf::dimse::tally();
        meter.carried(instances - before.0, bytes - before.1);
        meter.set_outcome(if out.is_ok() { AssocOutcome::Released } else { AssocOutcome::Aborted });
    }
    out
}

/// The DIMSE status an error carries, for the operation's row: the status the
/// PACS answered with, or the warning that stands for failed sub-operations.
fn status_of(e: &anyhow::Error) -> Option<u16> {
    match e.downcast_ref::<GatewayError>() {
        Some(GatewayError::DimseStatus(status)) => Some(*status),
        Some(GatewayError::SubOperationsFailed(_)) => Some(0xB000),
        _ => None,
    }
}

/// File how one DIMSE operation ended on its row.
fn note<T>(req: &mut BackendRequest, outcome: &Result<T>) {
    match outcome {
        Ok(_) => {
            req.dimse_status(0x0000);
            req.complete();
        }
        Err(e) => {
            if let Some(status) = status_of(e) {
                req.dimse_status(status);
            }
            req.failed(e);
        }
    }
}

pub(super) async fn echo(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    idle: &Arc<IdlePool>,
    assocs: &OutboundAssocs,
    token: Option<&str>,
) -> Result<()> {
    let phases = BackendPhases::dimse();
    let mut req = phases.request(RequestKind::CEcho);
    // No client request stands behind an echo, so the fallback token is the
    // only credential available — a PACS that requires one would otherwise
    // reject the probe and look unreachable.
    let key = PoolKey { service: Service::Echo, token: token.map(String::from) };
    let (slot, reused) = phases.permit(pooled_slot(config, pool, idle, &key)).await?;
    let cfg = Arc::clone(config);
    let idle = Arc::clone(idle);
    let assocs = assocs.clone();
    phases
        .spawn_blocking(move || -> Result<()> {
            let _driving = req.driver().enter();
            let token = key.token.clone();
            let out = on_pooled_association(
                &cfg, &assocs, &idle, key, slot, reused,
                || open_echo(&cfg, token.as_deref()),
                do_echo,
            );
            note(&mut req, &out);
            out
        })
        .await??;
    Ok(())
}

pub(super) async fn find(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    idle: &Arc<IdlePool>,
    assocs: &OutboundAssocs,
    query: &FindQuery,
    token: Option<&str>,
) -> Result<Vec<InMemDicomObject>> {
    let phases = BackendPhases::dimse();
    let mut req = phases.request(RequestKind::CFind);
    req.scope(&query.level.to_lowercase());
    let key = PoolKey { service: Service::Find, token: token.map(String::from) };
    let (slot, reused) = phases.permit(pooled_slot(config, pool, idle, &key)).await?;
    let cfg = Arc::clone(config);
    let idle = Arc::clone(idle);
    let assocs = assocs.clone();
    // Encoded only on the association, for the syntax the PACS accepted there.
    let identifier = query.identifier.clone();
    let max_results = query.max_results;
    phases
        .spawn_blocking(move || -> Result<Vec<InMemDicomObject>> {
            let _driving = req.driver().enter();
            let token = key.token.clone();
            let out = on_pooled_association(
                &cfg, &assocs, &idle, key, slot, reused,
                || open_find(&cfg, token.as_deref()),
                |assoc| do_cfind(assoc, &identifier, max_results),
            );
            note(&mut req, &out);
            out
        })
        .await?
}

/// Places the learned classes have: what the base list — Study Root GET and
/// FIND, the built-in storage classes and `extra_sop_classes` — leaves of the
/// association.
pub(super) fn learned_capacity(config: &DimseClientConfig) -> usize {
    base_contexts(config, &[]).remaining()
}

/// What a C-GET proposes when the requester did not say what it can receive:
/// Study Root FIND for the inventory a split or a recovery takes, the
/// built-in storage classes, the configured extras, then the learned
/// classes, most recently needed first, until the association is full.
fn base_contexts(config: &DimseClientConfig, learned: &[String]) -> StorageContexts {
    let mut contexts = StorageContexts::new(1);
    if config.service_enabled(DimseService::CFind) {
        contexts = contexts.with_find();
    }
    for class in STORAGE_SOP_CLASSES {
        contexts.add_class(class);
    }
    for class in config.extra_sop_classes.iter().chain(learned) {
        contexts.add_class(class);
    }
    contexts
}

/// What a C-GET proposes for a requester that named its classes. It was held
/// to 128 contexts with at least one Q/R context of its own, so its classes
/// and Study Root GET always fit; Study Root FIND, for a split's inventory,
/// only where a context is left over.
fn requester_contexts(config: &DimseClientConfig, classes: &[String]) -> StorageContexts {
    let mut contexts = StorageContexts::new(1);
    for class in classes {
        contexts.add_class(class);
    }
    if config.splits_retrieves() {
        contexts = contexts.with_find();
    }
    contexts
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn retrieve(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    learned: &Arc<LearnedClasses>,
    assocs: &OutboundAssocs,
    move_listener: Option<&Arc<CMoveListener>>,
    id: &InstanceId,
    token: Option<&str>,
    options: &RetrieveOptions,
) -> Result<mpsc::Receiver<Result<InstanceData>>> {
    let method = config.effective_retrieve_method()
        .ok_or_else(|| super::service_disabled("DIMSE", "C-GET and C-MOVE"))?;
    let phases = BackendPhases::dimse();
    let slot = phases.permit(acquire_permit(config, pool)).await?;
    let cfg = Arc::clone(config);
    let learned = Arc::clone(learned);
    let assocs = assocs.clone();
    let move_listener = move_listener.cloned();
    let tok = token.map(String::from);
    let id = id.clone();
    let requester = options.storage_classes.clone();
    // Bounded channel: each instance is forwarded as its C-STORE sub-operation
    // arrives, and its acknowledgement waits for the send — a slow consumer
    // throttles the PACS via DIMSE flow control. Errors (association setup,
    // mid-transfer failures) are delivered as channel items.
    let (tx, rx) = mpsc::channel(RETRIEVE_READ_AHEAD);
    // The channel depth is in instances; the budget also caps it in bytes, so
    // a series of large RT Doses is not held that deep.
    let budget = super::ReadAheadBudget::new();
    let handoffs = phases.clone();
    let inner = phases.clone();
    phases.spawn_detached(move || {
        let phases = inner;
        // The association slot is held for the whole transfer, recovery
        // included; a split retrieve takes its further permits on the same lease.
        let slot = slot;
        let forward = |r: CGetResult| {
            let CGetResult { sop_class_uid, sop_instance_uid, transfer_syntax_uid, dataset_bytes } = r;
            let dataset = budget.admit_blocking(dataset_bytes.into());
            // The wait above is the consumer's, not the PACS's; from here the
            // instance is ready and only the operation's task has to pick it up.
            handoffs.handoff();
            tx.blocking_send(Ok(InstanceData {
                sop_class_uid,
                sop_instance_uid,
                transfer_syntax: transfer_syntax_uid,
                payload: dataset.into(),
            }))
            .is_ok()
        };
        let outcome: Result<()> = (|| {
            match method {
                RetrieveMethod::CGet => cget_retrieve(
                    &Scu {
                        cfg: &cfg,
                        phases: &phases,
                        assocs: &assocs,
                        token: tok.as_deref(),
                        lease: &slot.lease,
                    },
                    &learned, &id, requester.as_deref(), &forward,
                ),
                RetrieveMethod::CMove => {
                    // Bound at startup, so a port already in use was reported
                    // then rather than here — see `Backend::dimse`.
                    let listener = move_listener.as_ref().ok_or_else(|| {
                        anyhow!("retrieve_method = \"c_move\" requires move_aet")
                    })?;
                    let mut req = phases.request(RequestKind::CMove);
                    req.scope(&scope_path(&id));
                    let _driving = req.driver().enter();
                    // Registered before the C-MOVE-RQ goes out: its Message ID
                    // is what the PACS copies into each sub-operation, and what
                    // the listener routes by.
                    let ticket = listener.register();
                    let id_bytes = instance_id_to_bytes(&id);
                    let out = if cfg.use_tls_enabled() {
                        on_association(
                            &cfg, &assocs,
                            || establish_association_cmove_tls(&cfg, tok.as_deref()),
                            |a| do_cmove_streaming(a, id_bytes, &ticket, forward),
                        )
                    } else {
                        on_association(
                            &cfg, &assocs,
                            || establish_association_cmove(&cfg, tok.as_deref()),
                            |a| do_cmove_streaming(a, id_bytes, &ticket, forward),
                        )
                    };
                    note(&mut req, &out);
                    out
                }
            }
        })();
        if let Err(e) = outcome {
            handoffs.handoff();
            let _ = tx.blocking_send(Err(e));
        }
    });
    Ok(rx)
}

// ── Association drivers ─────────────────────────────────────────────────────────

fn do_echo(assoc: &mut Open) -> Pooled<()> {
    let message_id = assoc.next_message_id();
    let out = on_conn!(&mut assoc.conn, a => execute_cecho(a, message_id));
    // A status is an answer; a broken exchange may have been a dead association.
    let answered = matches!(&out, Ok(()) | Err(GatewayError::DimseStatus(_)));
    Pooled { reusable: out.is_ok(), answered, out: out.map_err(anyhow::Error::from) }
}

fn do_cfind(
    assoc: &mut Open,
    identifier: &InMemDicomObject,
    max_results: Option<usize>,
) -> Pooled<Vec<InMemDicomObject>> {
    let message_id = assoc.next_message_id();
    let mut exchange = FindExchange::default();
    let out = on_conn!(&mut assoc.conn, a => find_study_root_pc(a).and_then(|pc_id| {
        execute_cfind_with(a, pc_id, message_id, Identifier::Object(identifier), max_results, &mut exchange)
    }));
    Pooled {
        // A cancel the PACS did not confirm may still be acted on: not on an
        // association another search will use.
        reusable: out.is_ok() && !exchange.cancel_unconfirmed,
        answered: exchange.answered,
        out: out.map_err(anyhow::Error::from),
    }
}


/// A retrieve the PACS finished with failed sub-operations ends in an error
/// carrying their count, so the frontend reports the missing instances to its
/// own client instead of an unqualified success.
fn failed_subops(failed: u16) -> Result<()> {
    if failed == 0 {
        Ok(())
    } else {
        Err(GatewayError::SubOperationsFailed(failed).into())
    }
}

fn do_cmove_streaming<S, F>(
    mut assoc: ClientAssociation<S>,
    id_bytes: Vec<u8>,
    ticket: &MoveTicket,
    on_instance: F,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ClientAssociation<S>: SyncAssociation<S>,
    F: FnMut(CGetResult) -> bool + Send,
{
    let pc_id = find_study_root_move_pc(&assoc)?;
    let failed = execute_cmove_with(&mut assoc, pc_id, ticket, id_bytes, on_instance)?;
    let _ = assoc.release();
    failed_subops(failed)
}

/// Build DIMSE identifier bytes (IMPLICIT_VR_LE) from a retrieve scope.
fn instance_id_to_bytes(id: &InstanceId) -> Vec<u8> {
    match id {
        InstanceId::Study { study_uid } => encode_identifier_dataset(&[
            (0x0008, 0x0052, encode_str("STUDY")),
            (0x0020, 0x000D, encode_uid(study_uid)),
        ]),
        InstanceId::Series { study_uid, series_uid } => encode_identifier_dataset(&[
            (0x0008, 0x0052, encode_str("SERIES")),
            (0x0020, 0x000D, encode_uid(study_uid)),
            (0x0020, 0x000E, encode_uid(series_uid)),
        ]),
        InstanceId::Instance { study_uid, series_uid, sop_uid } => encode_identifier_dataset(&[
            (0x0008, 0x0052, encode_str("IMAGE")),
            (0x0020, 0x000D, encode_uid(study_uid)),
            (0x0020, 0x000E, encode_uid(series_uid)),
            (0x0008, 0x0018, encode_uid(sop_uid)),
        ]),
    }
}
