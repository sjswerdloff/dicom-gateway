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

//! C-STORE to the PACS: one instance, a batch over one association, or a
//! stream of instances delivered as they arrive.

use super::*;

/// Deliver a whole batch of instances over **one** C-STORE association.
///
/// The association proposes the deduplicated (SOP class, transfer syntax)
/// pairs of the batch; each instance is sent with an incrementing message ID
/// and gets its own outcome. A failed association fails every instance; a
/// failed sub-operation fails only that instance.
pub(in crate::backend) async fn store_batch(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    assocs: &OutboundAssocs,
    instances: &[InstanceData],
    token: Option<&str>,
) -> Vec<Result<()>> {
    if instances.is_empty() {
        return Vec::new();
    }
    let n = instances.len();
    let all_err = |msg: String| -> Vec<Result<()>> {
        (0..n).map(|_| Err(anyhow!("{msg}"))).collect()
    };

    let phases = BackendPhases::dimse();
    let mut req = phases.request(RequestKind::CStore);
    req.scope(&format!("{n} instances"));
    let permit = match phases.permit(acquire_permit(config, pool)).await {
        Ok(p) => p,
        Err(e) => {
            note(&mut req, &Err::<(), _>(e.context("C-STORE batch")));
            return all_err("no outbound DIMSE association free".to_string());
        }
    };
    let cfg = Arc::clone(config);
    let assocs = assocs.clone();
    let tok = token.map(String::from);

    let mut sop_pairs: Vec<(String, String)> = instances
        .iter()
        .map(|i| (i.sop_class_uid.clone(), i.transfer_syntax.clone()))
        .collect();
    sop_pairs.sort();
    sop_pairs.dedup();

    let items: Vec<InstanceData> = instances.to_vec(); // Bytes clones — no payload copy

    let joined = phases
        .spawn_blocking(move || -> Vec<Result<()>> {
            let _permit = permit;
            let _driving = req.driver().enter();
            // TLS and plain associations carry different socket types, hence
            // the two arms; both feed the same generic delivery loop.
            let out = if cfg.use_tls_enabled() {
                on_association(
                    &cfg, &assocs,
                    || establish_association_cstore_tls(&cfg, &sop_pairs, tok.as_deref()),
                    |assoc| Ok(deliver_batch(assoc, items)),
                )
            } else {
                on_association(
                    &cfg, &assocs,
                    || establish_association_cstore(&cfg, &sop_pairs, tok.as_deref()),
                    |assoc| Ok(deliver_batch(assoc, items)),
                )
            };
            note(&mut req, &out);
            out.unwrap_or_else(|e| {
                (0..n).map(|_| Err(anyhow!("C-STORE association failed: {e}"))).collect()
            })
        })
        .await;

    joined.unwrap_or_else(|e| all_err(format!("C-STORE batch task failed: {e}")))
}

/// Send every instance of a batch over one established association.
fn deliver_batch<S>(mut assoc: ClientAssociation<S>, items: Vec<InstanceData>) -> Vec<Result<()>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let mut outcomes = Vec::with_capacity(items.len());
    for (idx, instance) in items.into_iter().enumerate() {
        outcomes.push(store_one(&mut assoc, &instance, (idx as u16).wrapping_add(1)));
    }
    let _ = assoc.release();
    outcomes
}

/// The presentation context to send `instance` on: the one negotiated for its
/// own transfer syntax where there is one — distinct syntaxes of one SOP class
/// propose distinct contexts — otherwise any context for its SOP class.
fn context_for<S>(
    assoc: &ClientAssociation<S>,
    instance: &InstanceData,
) -> Option<(u8, String)>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let contexts = assoc.presentation_contexts();
    contexts
        .iter()
        .find(|pc| {
            pc.abstract_syntax == instance.sop_class_uid
                && pc.transfer_syntax == instance.transfer_syntax
        })
        .or_else(|| contexts.iter().find(|pc| pc.abstract_syntax == instance.sop_class_uid))
        .map(|pc| (pc.id, pc.transfer_syntax.clone()))
}

/// Send one instance on an established association, transcoded to the syntax
/// its context was accepted with.
fn store_one<S>(
    assoc: &mut ClientAssociation<S>,
    instance: &InstanceData,
    message_id: u16,
) -> Result<()>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let Some((pc_id, accepted_ts)) = context_for(assoc, instance) else {
        return Err(anyhow!("No presentation context for {}", instance.sop_class_uid));
    };
    let bytes = instance
        .payload
        .bytes()
        .map_err(|e| anyhow!("Cannot read instance {}: {e}", instance.sop_instance_uid))
        .and_then(|bytes| transcode_dataset(bytes, &instance.transfer_syntax, &accepted_ts))?;
    execute_cstore(
        assoc,
        pc_id,
        &instance.sop_class_uid,
        &instance.sop_instance_uid,
        bytes,
        message_id,
        None,
    )
    .map_err(anyhow::Error::from)
}

/// Store instances as they arrive, one outcome per instance in order.
///
/// A STOW-RS is parsed as its body arrives, so the first C-STORE leaves the
/// gateway while the client is still uploading, and nothing but what the
/// read-ahead budget admits is held in memory. The whole stream goes over as few
/// associations as the instances allow — see [`deliver_stream`].
pub(in crate::backend) async fn store_stream(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    assocs: &OutboundAssocs,
    instances: mpsc::Receiver<InstanceData>,
    outcomes: mpsc::Sender<Result<Stored>>,
    token: Option<&str>,
) {
    let phases = BackendPhases::dimse();
    let mut req = phases.request(RequestKind::CStore);
    req.scope("streamed");
    let slot = phases.permit(acquire_permit(config, pool)).await;
    let cfg = Arc::clone(config);
    let assocs = assocs.clone();
    let tok = token.map(String::from);
    let handoffs = phases.clone();

    let _ = phases
        .spawn_blocking(move || {
            let mut instances = instances;
            // Every instance gets an answer, so a client whose request the pool
            // turned away still hears about each one rather than hanging.
            let _slot = match slot {
                Ok(slot) => slot,
                Err(e) => {
                    note(&mut req, &Err::<(), _>(anyhow!("{e}")));
                    while instances.blocking_recv().is_some() {
                        handoffs.handoff();
                        if outcomes.blocking_send(Err(anyhow!("{e}"))).is_err() {
                            return;
                        }
                    }
                    return;
                }
            };
            let _driving = req.driver().enter();
            let answer = |outcome: Result<()>| {
                handoffs.handoff();
                outcomes.blocking_send(outcome.map(|()| Stored::New)).is_ok()
            };
            let out = if cfg.use_tls_enabled() {
                deliver_stream(
                    |pairs| establish_association_cstore_tls(&cfg, pairs, tok.as_deref())
                        .map_err(anyhow::Error::from),
                    &cfg, &assocs, &mut instances, &answer,
                )
            } else {
                deliver_stream(
                    |pairs| establish_association_cstore(&cfg, pairs, tok.as_deref())
                        .map_err(anyhow::Error::from),
                    &cfg, &assocs, &mut instances, &answer,
                )
            };
            note(&mut req, &out);
        })
        .await;
}

/// Send instances as they arrive over as few associations as possible.
///
/// One association carries every instance whose `(SOP class, transfer syntax)`
/// pair it negotiated. An instance of a pair it does not carry is sent on a new
/// association proposing every pair seen so far, so a STOW-RS of one series
/// costs one association and a mixed one costs a handful — never one per
/// instance, and never a buffer of the whole request.
fn deliver_stream<S, O>(
    mut open: O,
    cfg: &DimseClientConfig,
    assocs: &OutboundAssocs,
    instances: &mut mpsc::Receiver<InstanceData>,
    answer: &dyn Fn(Result<()>) -> bool,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ClientAssociation<S>: SyncAssociation<S>,
    O: FnMut(&[(String, String)]) -> Result<ClientAssociation<S>>,
{
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut open_assoc: Option<(ClientAssociation<S>, Option<AssocMeter>)> = None;
    let mut message_id: u16 = 0;
    let mut stored: u64 = 0;
    let mut last_error: Option<anyhow::Error> = None;

    while let Some(instance) = instances.blocking_recv() {
        let carried = open_assoc
            .as_ref()
            .is_some_and(|(assoc, _)| context_for(assoc, &instance).is_some());
        if !carried {
            // Release the one in hand before proposing a wider set: a PACS at
            // its association limit would otherwise refuse the replacement.
            if let Some((assoc, mut meter)) = open_assoc.take() {
                let _ = assoc.release();
                if let Some(meter) = &mut meter {
                    meter.set_outcome(AssocOutcome::Released);
                }
            }
            let pair = (instance.sop_class_uid.clone(), instance.transfer_syntax.clone());
            if !pairs.contains(&pair) {
                pairs.push(pair);
            }
            let mut meter = assocs.start(format!("{}:{}", cfg.host, cfg.port), &cfg.called_ae_title);
            match perf::dimse::associating(|| open(&pairs)) {
                Ok(assoc) => {
                    if let Some(meter) = &mut meter {
                        meter.established(&cfg.called_ae_title);
                    }
                    open_assoc = Some((assoc, meter));
                }
                Err(e) => {
                    let reported = anyhow!("C-STORE association failed: {e}");
                    last_error = Some(anyhow!("{reported}"));
                    if !answer(Err(reported)) {
                        return Err(e);
                    }
                    continue;
                }
            }
        }
        let Some((assoc, meter)) = open_assoc.as_mut() else { continue };
        message_id = message_id.wrapping_add(1);
        let outcome = store_one(assoc, &instance, message_id);
        match &outcome {
            Ok(()) => {
                stored += 1;
                if let Some(meter) = meter {
                    meter.stored(Some(instance.payload.len()));
                }
            }
            Err(e) => last_error = Some(anyhow!("{e}")),
        }
        if !answer(outcome) {
            break;
        }
    }

    if let Some((assoc, mut meter)) = open_assoc.take() {
        let _ = assoc.release();
        if let Some(meter) = &mut meter {
            meter.set_outcome(AssocOutcome::Released);
        }
    }
    // The row is the stream as a whole: a failure only when nothing was stored.
    match last_error {
        Some(e) if stored == 0 => Err(e),
        _ => Ok(()),
    }
}

pub(in crate::backend) async fn store(
    config: &Arc<DimseClientConfig>,
    pool: &Arc<FairPool>,
    assocs: &OutboundAssocs,
    instance: &InstanceData,
    token: Option<&str>,
) -> Result<()> {
    let phases = BackendPhases::dimse();
    let mut req = phases.request(RequestKind::CStore);
    req.scope(&format!("instance/{}", instance.sop_instance_uid));
    let permit = phases.permit(acquire_permit(config, pool)).await?;
    let cfg = Arc::clone(config);
    let assocs = assocs.clone();
    let tok = token.map(String::from);
    let sop_classes = vec![(
        instance.sop_class_uid.clone(),
        instance.transfer_syntax.clone(),
    )];
    let instance = instance.clone(); // no payload copy
    phases
        .spawn_blocking(move || -> Result<()> {
            let _permit = permit;
            let _driving = req.driver().enter();
            let out = if cfg.use_tls_enabled() {
                on_association(
                    &cfg, &assocs,
                    || establish_association_cstore_tls(&cfg, &sop_classes, tok.as_deref()),
                    |a| do_cstore_single(a, &instance),
                )
            } else {
                on_association(
                    &cfg, &assocs,
                    || establish_association_cstore(&cfg, &sop_classes, tok.as_deref()),
                    |a| do_cstore_single(a, &instance),
                )
            };
            note(&mut req, &out);
            out
        })
        .await??;
    Ok(())
}

fn do_cstore_single<S>(mut assoc: ClientAssociation<S>, instance: &InstanceData) -> Result<()>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    let InstanceData { sop_class_uid, sop_instance_uid, transfer_syntax, payload } = instance;
    let (pc_id, accepted_ts) = assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == *sop_class_uid)
        .map(|pc| (pc.id, pc.transfer_syntax.clone()))
        .ok_or_else(|| anyhow!("No presentation context for {sop_class_uid}"))?;
    let bytes = transcode_dataset(payload.bytes()?, transfer_syntax, &accepted_ts)?;
    execute_cstore(&mut assoc, pc_id, sop_class_uid, sop_instance_uid, bytes, 1, None)?;
    let _ = assoc.release();
    Ok(())
}
