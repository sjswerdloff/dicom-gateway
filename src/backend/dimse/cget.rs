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

//! C-GET with recovery: one association or a retrieve split over several,
//! the inventory that plans the split, and the recovery of instances whose
//! classes the proposed contexts lacked.

use super::*;

mod inventory;

use inventory::{do_inventory, inventory, inventory_on, own_inventory};

// ── C-GET with recovery ─────────────────────────────────────────────────────────

/// What the C-GET path needs to reach the PACS and to be measured: the
/// configuration, the credential, the operation's phases — which every
/// association's request row is opened from — where those associations are
/// filed, and the retrieve's lease on the association pool.
pub(super) struct Scu<'a> {
    pub(super) cfg: &'a DimseClientConfig,
    pub(super) phases: &'a BackendPhases,
    pub(super) assocs: &'a OutboundAssocs,
    pub(super) token: Option<&'a str>,
    /// This retrieve's place in the outbound-association pool: an extra
    /// association of a split retrieve takes another permit on the same lease,
    /// so the pool's fair share bounds the retrieve as a whole.
    pub(super) lease: &'a Arc<PoolLease>,
}

impl Scu<'_> {
    /// A permit for one more association of this retrieve, if the pool has
    /// one free right now.
    fn try_permit(&self) -> Option<PoolPermit> {
        self.lease.try_acquire()
    }
}

/// Retrieve `id` by C-GET, proposing the requester's classes when it named
/// them and the base list otherwise.
///
/// A base-list C-GET the PACS finishes with failed sub-operations may have
/// lost instances of classes the list lacks: [`recover`] fetches those. A
/// requester's own list needs no recovery — an instance of any other class
/// could not be delivered to it anyway.
pub(super) fn cget_retrieve(
    scu: &Scu<'_>,
    learned: &LearnedClasses,
    id: &InstanceId,
    requester: Option<&[String]>,
    forward: &(dyn Fn(CGetResult) -> bool + Send + Sync),
) -> Result<()> {
    let cfg = scu.cfg;
    let contexts = match requester {
        Some(classes) => {
            let contexts = requester_contexts(cfg, classes);
            info!(contexts = contexts.total(), source = "requester", "C-GET storage negotiation");
            contexts
        }
        None => {
            let learned_classes = learned.classes();
            let contexts = base_contexts(cfg, &learned_classes);
            info!(contexts = contexts.total(), source = "base", learned = learned_classes.len(),
                  "C-GET storage negotiation");
            contexts
        }
    };
    debug!(classes = %contexts.classes().join(", "), "C-GET proposed storage classes");

    // Shared: with a split retrieve several associations report into it at once.
    let delivered: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
    let tracking = |r: CGetResult| {
        if requester.is_none() {
            learned.needed(&r.sop_class_uid);
        }
        delivered.lock().unwrap_or_else(PoisonError::into_inner).insert(r.sop_instance_uid.clone());
        forward(r)
    };

    // A large scope is split over several associations, which needs its
    // inventory; a recovery pass then reuses the same one. It is taken on the
    // first C-GET association, which then goes on to the C-GET.
    let (mut inventory, mut first) = take_inventory(scu, id, &contexts)?;
    let failed = match inventory.as_mut().filter(|i| i.shares.len() > 1) {
        Some(split) => run_split_cget(
            scu, id, &contexts, std::mem::take(&mut split.shares), first.take(), &tracking,
        )?,
        None => {
            let request =
                CGetRequest { identifier: instance_id_to_bytes(id), per_instance: Vec::new() };
            let requests = std::slice::from_ref(&request);
            let (outcomes, assoc) =
                run_cget(scu, &contexts, id, requests, &mut |r| tracking(r), first.take())?;
            let outcome = outcomes[0];
            if outcome.failed == 0 {
                assoc.release();
                return if outcome.completed() {
                    Ok(())
                } else {
                    Err(GatewayError::DimseStatus(outcome.status).into())
                };
            }
            // Kept up: a recovery pass may take its inventory on it.
            first = Some(assoc);
            u64::from(outcome.failed)
        }
    };
    // Recovery takes an inventory by C-FIND, which the PACS may be configured
    // not to be asked.
    if failed == 0 || requester.is_some() || !cfg.service_enabled(DimseService::CFind) {
        if let Some(assoc) = first {
            assoc.release();
        }
        return failed_subops(clamped(failed));
    }
    let known = inventory.map(|i| i.items);
    recover(scu, learned, id, &contexts, failed, &delivered, known, first, &tracking)
}

/// What one inventory C-FIND told us about a retrieve's scope: every instance in
/// it, and how the scope is split over associations.
///
/// Taken up front only when the configuration says a retrieve may be worth
/// splitting. A failed inventory is not a failed retrieve — it means the
/// single-association path, and a recovery pass paying for its own C-FIND.
struct Inventory {
    items: Vec<InventoryItem>,
    /// One share per association. Fewer than two means the scope is not worth
    /// splitting and the plain scope-level C-GET is used.
    shares: Vec<Share>,
}

/// One association's share of a split retrieve.
struct Share {
    /// Instances it asks for — the failure count if its association is lost.
    instances: usize,
    requests: Vec<CGetRequest>,
    /// Associations already spent on it. A share goes back to the queue once,
    /// so one refused association does not quietly cost the retrieve its
    /// instances.
    attempts: u8,
}

/// Take the inventory a split needs, on the retrieve's first C-GET
/// association — which is returned, still open, for the C-GET to go on with.
///
/// The association is opened under the inventory's row, the first thing it
/// carries, so the C-GET's row then shows no setup of its own. A PACS that
/// refuses Study Root FIND beside C-GET gets the inventory on an association
/// of its own instead, after this one is released: a retrieve holds one
/// association until it splits.
fn take_inventory(
    scu: &Scu<'_>,
    id: &InstanceId,
    contexts: &StorageContexts,
) -> Result<(Option<Inventory>, Option<Open>)> {
    if !scu.cfg.splits_retrieves() {
        return Ok((None, None));
    }
    // An instance-level retrieve is one instance: never worth splitting, and
    // never worth the round trip of asking what is in it.
    if matches!(id, InstanceId::Instance { .. }) {
        return Ok((None, None));
    }
    let Scu { cfg, phases, assocs, token, .. } = *scu;
    let mut req = phases.request(RequestKind::CFind);
    req.scope(&scope_path(id));
    let _driving = req.driver().enter();
    let mut assoc = match Open::establish(cfg, assocs, || open_cget(cfg, contexts, token)) {
        Ok(assoc) => assoc,
        Err(e) => {
            let out = Err(e);
            note(&mut req, &out);
            return out;
        }
    };
    let (items, assoc) = if assoc.conn.accepted(STUDY_ROOT_FIND) {
        let items = assoc.drive(|a| do_inventory(a, id));
        // A refused query leaves the association as it was; a broken exchange
        // may not have.
        let fit = items.as_ref().map_or_else(refused, |_| true);
        (items, fit.then_some(assoc))
    } else {
        debug!("PACS refused Study Root FIND beside C-GET; inventory on an association of its own");
        assoc.release();
        (own_inventory(scu, id), None)
    };
    note(&mut req, &items);
    let items = match items {
        Ok(items) => items,
        Err(e) => {
            warn!(error = %e, "Inventory C-FIND for a parallel retrieve failed; \
                               retrieving over one association");
            return Ok((None, assoc));
        }
    };
    let associations = scu.cfg.retrieve_associations_for(items.len());
    let shares = if associations > 1 {
        let study_uid = scope_study_uid(id);
        share_out(&items, associations)
            .into_iter()
            .map(|share| Share {
                instances: share.len(),
                requests: uid_list_requests(study_uid, &share),
                attempts: 0,
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok((Some(Inventory { items, shares }), assoc))
}

/// Split a scope's instances over `associations` shares: whole series where they
/// fit, and a series larger than a share cut into runs of one share.
///
/// Largest piece first into the emptiest share, so a study of one huge series
/// and a few small ones still spreads evenly. Empty shares are left out, so a
/// scope with fewer pieces than associations opens fewer of them.
fn share_out(items: &[InventoryItem], associations: usize) -> Vec<Vec<&InventoryItem>> {
    let mut series: Vec<(&str, Vec<&InventoryItem>)> = Vec::new();
    for item in items {
        match series.iter_mut().find(|(uid, _)| *uid == item.series_uid) {
            Some((_, group)) => group.push(item),
            None => series.push((&item.series_uid, vec![item])),
        }
    }
    // Never more associations than there are instances to put in them.
    let associations = associations.min(items.len()).max(1);
    let share = items.len().div_ceil(associations).max(1);
    let mut pieces: Vec<Vec<&InventoryItem>> = series
        .into_iter()
        .flat_map(|(_, group)| {
            group.chunks(share).map(<[&InventoryItem]>::to_vec).collect::<Vec<_>>()
        })
        .collect();
    pieces.sort_by_key(|piece| std::cmp::Reverse(piece.len()));

    let mut shares: Vec<Vec<&InventoryItem>> = vec![Vec::new(); associations];
    for piece in pieces {
        let emptiest =
            shares.iter_mut().min_by_key(|share| share.len()).expect("associations >= 1");
        emptiest.extend(piece);
    }
    shares.retain(|share| !share.is_empty());
    shares
}

/// Retrieve one scope over several C-GET associations at once, each with its own
/// share of the instances. Returns the failed sub-operations.
///
/// A share whose association the PACS refuses goes back to the queue once, so
/// the remaining associations finish it; no further extras are opened after
/// that. A share no association could take counts its instances as failed, and
/// a retrieve that delivered nothing at all fails outright, as a
/// single-association one does.
///
/// `first` is the association the inventory was taken on, if it is still up:
/// the first worker's first share goes on it.
fn run_split_cget(
    scu: &Scu<'_>,
    id: &InstanceId,
    contexts: &StorageContexts,
    shares: Vec<Share>,
    first: Option<Open>,
    on_instance: &(dyn Fn(CGetResult) -> bool + Send + Sync),
) -> Result<u64> {
    let associations = shares.len();
    let requests: usize = shares.iter().map(|share| share.instances).sum();
    info!(associations, instances = requests, scope = %scope_uid(id),
          "C-GET split over several associations");

    // Popped from the back, so the shares are taken in the order they were built
    // — largest first.
    let pending: Mutex<Vec<Share>> = Mutex::new(shares.into_iter().rev().collect());
    let delivered = AtomicU64::new(0);
    let failed = AtomicU64::new(0);
    let extras_wanted = AtomicBool::new(true);
    let error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let first = Mutex::new(first);

    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..associations)
            .map(|worker| {
                let (pending, delivered, failed) = (&pending, &delivered, &failed);
                let (extras_wanted, error, first) = (&extras_wanted, &error, &first);
                scope.spawn(move || loop {
                    if worker > 0 && !extras_wanted.load(Ordering::Relaxed) {
                        return;
                    }
                    // The first worker's association is the one the operation's
                    // own permit stands for. Each further one needs a permit of
                    // its own, taken before a share so that a busy pool leaves
                    // the work to the associations already open: waiting for a
                    // permit would hold the retrieve up to the acquire timeout,
                    // and with a pool of one it could never be granted.
                    let permit = if worker == 0 {
                        None
                    } else {
                        match scu.try_permit() {
                            Some(permit) => Some(permit),
                            None => {
                                if extras_wanted.swap(false, Ordering::Relaxed) {
                                    info!(worker, "No free association for another share of a split retrieve");
                                }
                                return;
                            }
                        }
                    };
                    let Some(mut share) =
                        pending.lock().unwrap_or_else(PoisonError::into_inner).pop()
                    else {
                        return;
                    };
                    share.attempts += 1;
                    let open = if worker == 0 {
                        first.lock().unwrap_or_else(PoisonError::into_inner).take()
                    } else {
                        None
                    };
                    let out = run_cget(scu, contexts, id, &share.requests, &mut |r| {
                        delivered.fetch_add(1, Ordering::Relaxed);
                        on_instance(r)
                    }, open);
                    // Released before its permit goes back: the PACS counts the
                    // association until A-RELEASE-RP.
                    let out = out.map(|(outcomes, assoc)| {
                        assoc.release();
                        outcomes
                    });
                    drop(permit);
                    match out {
                        Ok(outcomes) => {
                            for outcome in &outcomes {
                                // A request the PACS did not complete lost at
                                // least one instance even when it reports none;
                                // recovery reconciles the exact set against the
                                // inventory.
                                let lost = if outcome.completed() {
                                    u64::from(outcome.failed)
                                } else {
                                    u64::from(outcome.failed).max(1)
                                };
                                failed.fetch_add(lost, Ordering::Relaxed);
                            }
                        }
                        Err(e) => {
                            // One association the PACS would not give is not the
                            // retrieve's failure: the share goes back for another
                            // to take, and no more extras are opened.
                            extras_wanted.store(false, Ordering::Relaxed);
                            let retry = share.attempts < 2;
                            if retry {
                                pending
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .push(share);
                            } else {
                                failed.fetch_add(share.instances as u64, Ordering::Relaxed);
                            }
                            info!(worker, retry, error = %e,
                                  "A C-GET association of a split retrieve failed");
                            *error.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                            return;
                        }
                    }
                })
            })
            .collect();
        for worker in workers {
            let _ = worker.join();
        }
    });

    // Shares nobody was left to take: their instances are missing.
    let orphaned: u64 = pending
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|share| share.instances as u64)
        .sum();
    failed.fetch_add(orphaned, Ordering::Relaxed);

    let error = error.into_inner().unwrap_or_else(PoisonError::into_inner);
    match error {
        // Nothing arrived at all: the PACS turned the retrieve away, which is
        // an error the frontend reports rather than a partial answer.
        Some(e) if delivered.load(Ordering::Relaxed) == 0 => Err(e),
        _ => Ok(failed.load(Ordering::Relaxed)),
    }
}

/// A failed-sub-operation count as a DIMSE status carries it.
fn clamped(failed: u64) -> u16 {
    u16::try_from(failed).unwrap_or(u16::MAX)
}

/// One C-GET-RQ identifier, and what to ask instead when the PACS refuses it
/// outright.
struct CGetRequest {
    identifier: Vec<u8>,
    /// One identifier per instance, for a PACS that answers a UID list with a
    /// failure and no sub-operations. Empty when there is no alternative.
    per_instance: Vec<Vec<u8>>,
}

/// Issue `requests` in turn on one C-GET association proposing `contexts`:
/// `open` when the retrieve has one already, a new one otherwise. The
/// association comes back still open with the outcomes; the caller releases
/// it, after any inventory a recovery pass takes on it.
///
/// One association is one row in the operation's backend requests, so a
/// retrieve that needed a recovery pass shows both, and — with parallel
/// retrieve — a study split over several associations shows one row each.
fn run_cget(
    scu: &Scu<'_>,
    contexts: &StorageContexts,
    scope: &InstanceId,
    requests: &[CGetRequest],
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
    open: Option<Open>,
) -> Result<(Vec<CGetOutcome>, Open)> {
    let Scu { cfg, phases, assocs, token, .. } = *scu;
    let mut req = phases.request(RequestKind::CGet);
    req.scope(&scope_path(scope));
    let _driving = req.driver().enter();
    let out = (|| {
        let mut assoc = match open {
            Some(assoc) => assoc,
            None => Open::establish(cfg, assocs, || open_cget(cfg, contexts, token))?,
        };
        let outcomes = assoc.drive(|a| do_cget_requests(a, requests, on_instance))?;
        Ok((outcomes, assoc))
    })();
    // The worst status of the association's requests is the row's: a refused
    // C-GET among them is what the waterfall has to show.
    match &out {
        Ok((outcomes, _)) => {
            let worst = outcomes.iter().find(|o| !o.completed()).or_else(|| outcomes.first());
            match worst {
                Some(o) if !o.completed() => req.dimse_status(o.status),
                Some(o) => {
                    req.dimse_status(o.status);
                    req.complete();
                }
                None => req.complete(),
            }
        }
        Err(_) => note(&mut req, &out),
    }
    out
}

fn do_cget_requests(
    assoc: &mut Open,
    requests: &[CGetRequest],
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
) -> Result<Vec<CGetOutcome>> {
    let Open { conn, message_id, .. } = assoc;
    on_conn!(conn, a => cget_requests_on(a, message_id, requests, on_instance))
}

fn cget_requests_on<S>(
    assoc: &mut ClientAssociation<S>,
    message_id: &mut u16,
    requests: &[CGetRequest],
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
) -> Result<Vec<CGetOutcome>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let pc_id = find_study_root_get_pc(assoc)?;
    let mut outcomes = Vec::with_capacity(requests.len());
    for request in requests {
        *message_id = message_id.wrapping_add(1);
        let outcome = execute_cget_with(assoc, pc_id, *message_id, request.identifier.clone(), on_instance)?;
        let refused = !outcome.completed() && outcome.received == 0 && outcome.failed == 0;
        if refused && !request.per_instance.is_empty() {
            info!(status = format!("0x{:04X}", outcome.status), instances = request.per_instance.len(),
                  "PACS refused a C-GET for a list of instances; asking for each one");
            for single in &request.per_instance {
                *message_id = message_id.wrapping_add(1);
                outcomes.push(execute_cget_with(assoc, pc_id, *message_id, single.clone(), on_instance)?);
            }
        } else {
            outcomes.push(outcome);
        }
    }
    Ok(outcomes)
}

/// An instance the PACS holds for a retrieve's scope, from the inventory.
#[derive(Debug, Clone)]
struct InventoryItem {
    series_uid: String,
    sop_instance_uid: String,
    sop_class_uid: Option<String>,
}

/// After a base-list C-GET reported `failed` sub-operations: find what did not
/// arrive, and fetch the instances of classes the first association had not
/// proposed on an association proposing exactly those classes.
///
/// Instances already delivered are never asked for again. When the missing
/// instances' classes were all proposed, the failures are the PACS's own and
/// are reported as they are. Returns the failures still left.
///
/// `assoc` is the association that just finished the C-GET, if it is still
/// up: an inventory not taken up front is taken on it, and it is released
/// before any recovery C-GET opens another.
#[allow(clippy::too_many_arguments)]
fn recover(
    scu: &Scu<'_>,
    learned: &LearnedClasses,
    id: &InstanceId,
    proposed: &StorageContexts,
    failed: u64,
    delivered: &Mutex<HashSet<String>>,
    known: Option<Vec<InventoryItem>>,
    assoc: Option<Open>,
    on_instance: &(dyn Fn(CGetResult) -> bool + Send + Sync),
) -> Result<()> {
    // A split retrieve already took the inventory to decide how to split, so
    // recovering after one costs no extra C-FIND.
    let inventory = match (known, assoc) {
        (Some(items), assoc) => {
            if let Some(assoc) = assoc {
                assoc.release();
            }
            Ok(items)
        }
        (None, Some(assoc)) if assoc.conn.accepted(STUDY_ROOT_FIND) => inventory_on(scu, id, assoc),
        (None, assoc) => {
            if let Some(assoc) = assoc {
                assoc.release();
            }
            inventory(scu, id)
        }
    };
    let inventory = match inventory {
        Ok(items) => items,
        Err(e) => {
            warn!(failed, error = %e,
                  "C-GET failed sub-operations; recovery not possible, the inventory C-FIND failed");
            return failed_subops(clamped(failed));
        }
    };

    let missing: Vec<InventoryItem> = {
        let delivered = delivered.lock().unwrap_or_else(PoisonError::into_inner);
        let mut seen = HashSet::new();
        inventory
            .into_iter()
            .filter(|i| !delivered.contains(&i.sop_instance_uid) && seen.insert(i.sop_instance_uid.clone()))
            .collect()
    };
    if missing.is_empty() {
        info!(failed, "C-GET reported failed sub-operations, but every instance of the scope \
                       arrived; reporting success");
        return Ok(());
    }
    if missing.iter().any(|i| i.sop_class_uid.is_none()) {
        warn!(failed, missing = missing.len(),
              "C-GET failed sub-operations; recovery not possible, the PACS returned no SOPClassUID");
        return failed_subops(clamped(failed));
    }

    let class_of = |i: &InventoryItem| i.sop_class_uid.clone().unwrap_or_default();
    let unproposed: Vec<&InventoryItem> = missing.iter().filter(|i| !proposed.contains(&class_of(i))).collect();
    if unproposed.is_empty() {
        info!(failed, missing = missing.len(),
              "C-GET failed sub-operations of proposed SOP classes; nothing to recover");
        return failed_subops(clamped(missing.len() as u64));
    }

    let mut classes: Vec<String> = Vec::new();
    for item in &unproposed {
        let class = class_of(item);
        if !classes.contains(&class) {
            classes.push(class);
        }
    }

    let study_uid = scope_study_uid(id);
    for chunk in classes.chunks(MAX_PRESENTATION_CONTEXTS - 1) {
        let mut contexts = StorageContexts::new(1);
        for class in chunk {
            contexts.add_class(class);
        }
        let items: Vec<&InventoryItem> =
            unproposed.iter().copied().filter(|i| chunk.contains(&class_of(i))).collect();
        let requests = uid_list_requests(study_uid, &items);
        match run_cget(scu, &contexts, id, &requests, &mut |r| on_instance(r), None) {
            Ok((_, assoc)) => assoc.release(),
            Err(e) => {
                warn!(error = %e, "Recovery C-GET failed");
                break;
            }
        }
    }

    let delivered = delivered.lock().unwrap_or_else(PoisonError::into_inner);
    let mut recovered_per_class: Vec<(&str, u64)> = Vec::new();
    for item in &unproposed {
        if delivered.contains(&item.sop_instance_uid) {
            let class = item.sop_class_uid.as_deref().unwrap_or_default();
            match recovered_per_class.iter_mut().find(|(c, _)| *c == class) {
                Some((_, n)) => *n += 1,
                None => recovered_per_class.push((class, 1)),
            }
        }
    }
    let recovered: u64 = recovered_per_class.iter().map(|(_, n)| n).sum();
    let still_failed = failed.max(missing.len() as u64).saturating_sub(recovered);
    for (class, instances) in &recovered_per_class {
        learned.learn(class, *instances);
    }

    info!(missing = missing.len(), unproposed_classes = %classes.join(", "), recovered, still_failed,
          "C-GET recovery of instances whose SOP class was not proposed");
    learned.record_recovery(RecoveryRecord {
        unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        scope_uid: scope_uid(id).to_string(),
        missing: missing.len() as u64,
        unproposed_classes: classes,
        recovered,
        still_failed,
    });

    failed_subops(clamped(still_failed))
}

/// IMAGE-level C-GET identifiers for `items`, one per series, naming the
/// instances as a UID list (PS3.4 C.4.2.2.1) — with one identifier per
/// instance as the fallback.
///
/// Used both by a recovery pass and by a split retrieve's shares: in each case
/// the caller knows exactly which instances one association should ask for.
fn uid_list_requests(study_uid: &str, items: &[&InventoryItem]) -> Vec<CGetRequest> {
    let mut series: Vec<(&str, Vec<&str>)> = Vec::new();
    for item in items {
        match series.iter_mut().find(|(s, _)| *s == item.series_uid) {
            Some((_, uids)) => uids.push(&item.sop_instance_uid),
            None => series.push((&item.series_uid, vec![&item.sop_instance_uid])),
        }
    }
    series
        .into_iter()
        .map(|(series_uid, uids)| {
            let identifier = |uid_list: &str| encode_identifier_dataset(&[
                (0x0008, 0x0052, encode_str("IMAGE")),
                (0x0020, 0x000D, encode_uid(study_uid)),
                (0x0020, 0x000E, encode_uid(series_uid)),
                (0x0008, 0x0018, encode_uid(uid_list)),
            ]);
            CGetRequest {
                identifier: identifier(&uids.join("\\")),
                per_instance: if uids.len() > 1 { uids.iter().map(|uid| identifier(uid)).collect() } else { Vec::new() },
            }
        })
        .collect()
}

fn scope_study_uid(id: &InstanceId) -> &str {
    match id {
        InstanceId::Study { study_uid }
        | InstanceId::Series { study_uid, .. }
        | InstanceId::Instance { study_uid, .. } => study_uid,
    }
}

/// The scope a retrieve names, as a row shows it. UIDs are not patient data,
/// so nothing is redacted.
pub(super) fn scope_path(id: &InstanceId) -> String {
    match id {
        InstanceId::Study { study_uid } => format!("study/{study_uid}"),
        InstanceId::Series { series_uid, .. } => format!("series/{series_uid}"),
        InstanceId::Instance { sop_uid, .. } => format!("instance/{sop_uid}"),
    }
}

/// The most specific UID naming the scope.
fn scope_uid(id: &InstanceId) -> &str {
    match id {
        InstanceId::Study { study_uid } => study_uid,
        InstanceId::Series { series_uid, .. } => series_uid,
        InstanceId::Instance { sop_uid, .. } => sop_uid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(series: &str, sop: &str) -> InventoryItem {
        InventoryItem {
            series_uid: series.to_string(),
            sop_instance_uid: sop.to_string(),
            sop_class_uid: Some("1.2.840.10008.5.1.4.1.1.2".to_string()),
        }
    }

    fn scope(items: &[InventoryItem], associations: usize) -> Vec<Vec<String>> {
        share_out(items, associations)
            .into_iter()
            .map(|share| share.iter().map(|i| i.sop_instance_uid.clone()).collect())
            .collect()
    }

    /// One series per association where the series fit, so each association
    /// asks one series for its own instances.
    #[test]
    fn series_are_shared_out_whole_where_they_fit() {
        let items: Vec<InventoryItem> = ["a", "b", "c"]
            .iter()
            .flat_map(|s| (1..=2).map(move |n| item(s, &format!("{s}.{n}"))))
            .collect();
        let shares = scope(&items, 3);
        assert_eq!(shares.len(), 3);
        for share in &shares {
            assert_eq!(share.len(), 2, "{shares:?}");
            let series: Vec<&str> = share.iter().map(|uid| &uid[..1]).collect();
            assert_eq!(series[0], series[1], "a share of one series: {share:?}");
        }
    }

    /// A series larger than one share is cut into runs of one share, so a study
    /// that is all one series still spreads over every association.
    #[test]
    fn a_series_larger_than_its_share_is_cut_up() {
        let items: Vec<InventoryItem> =
            (1..=7).map(|n| item("s", &format!("s.{n}"))).collect();
        let shares = scope(&items, 3);
        assert_eq!(shares.len(), 3);
        let mut sizes: Vec<usize> = shares.iter().map(Vec::len).collect();
        sizes.sort();
        assert_eq!(sizes, [1, 3, 3], "seven instances in runs of three");
        let mut all: Vec<&String> = shares.iter().flatten().collect();
        all.sort();
        assert_eq!(all.len(), 7, "every instance is asked for exactly once");
        all.dedup();
        assert_eq!(all.len(), 7);
    }

    /// Never more shares than instances, and never an empty one: a scope
    /// smaller than `retrieve_associations` opens fewer associations than the
    /// ceiling allows.
    #[test]
    fn a_small_scope_opens_no_more_associations_than_it_has_instances() {
        let items = vec![item("s", "s.1"), item("s", "s.2")];
        let shares = scope(&items, 4);
        assert!(shares.len() <= items.len(), "{shares:?}");
        assert!(shares.iter().all(|share| !share.is_empty()), "{shares:?}");
    }

    /// The threshold decides, and `0` switches splitting off altogether.
    #[test]
    fn the_threshold_decides_how_many_associations_a_retrieve_uses() {
        let mut cfg = DimseClientConfig {
            host: "h".into(),
            port: 104,
            calling_ae_title: "A".into(),
            called_ae_title: "B".into(),
            max_connections: 10,
            acquire_timeout_secs: 300,
            max_pdu_length: 262_144,
            parallel_retrieve_threshold: 50,
            retrieve_associations: 4,
            idle_association_secs: 0,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            retrieve_method: RetrieveMethod::CGet,
            move_aet: None,
            move_port: None,
            extra_sop_classes: Vec::new(),
            disabled_services: Vec::new(),
            cache: crate::config::RetrieveCacheConfig::off(),
        };
        assert_eq!(cfg.retrieve_associations_for(49), 1);
        assert_eq!(cfg.retrieve_associations_for(50), 4);
        assert!(cfg.splits_retrieves());

        cfg.parallel_retrieve_threshold = 0;
        assert_eq!(cfg.retrieve_associations_for(5000), 1);
        assert!(!cfg.splits_retrieves(), "nothing is asked of the PACS up front");

        // Without C-FIND there is no inventory to split by.
        cfg.parallel_retrieve_threshold = 50;
        cfg.disabled_services = vec![DimseService::CFind];
        assert!(!cfg.splits_retrieves());
    }
}
