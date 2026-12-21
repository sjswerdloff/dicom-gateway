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

//! What the PACS holds for a retrieve scope, asked by C-FIND: the plan a
//! split C-GET shares out and the list recovery checks against.

use super::*;

/// The instances the PACS holds for `id`, with their SOP classes: IMAGE level
/// for an instance or a series; SERIES level, then IMAGE level per series, for
/// a study — the Study Root model needs the series UID below study level.
pub(super) fn inventory(scu: &Scu<'_>, id: &InstanceId) -> Result<Vec<InventoryItem>> {
    let mut req = scu.phases.request(RequestKind::CFind);
    req.scope(&scope_path(id));
    let _driving = req.driver().enter();
    let out = own_inventory(scu, id);
    note(&mut req, &out);
    out
}

/// The inventory on an association opened for it alone, under the row the
/// caller has entered.
pub(super) fn own_inventory(scu: &Scu<'_>, id: &InstanceId) -> Result<Vec<InventoryItem>> {
    let Scu { cfg, assocs, token, .. } = *scu;
    let mut assoc = Open::establish(cfg, assocs, || open_find(cfg, token))?;
    let items = assoc.drive(|a| do_inventory(a, id))?;
    assoc.release();
    Ok(items)
}

/// The inventory on `assoc`, an association that accepted Study Root FIND,
/// as a row of its own; the association is released after it.
pub(super) fn inventory_on(scu: &Scu<'_>, id: &InstanceId, mut assoc: Open) -> Result<Vec<InventoryItem>> {
    let mut req = scu.phases.request(RequestKind::CFind);
    req.scope(&scope_path(id));
    let _driving = req.driver().enter();
    let out = assoc.drive(|a| do_inventory(a, id));
    note(&mut req, &out);
    match &out {
        Ok(_) => assoc.release(),
        Err(e) if refused(e) => assoc.release(),
        Err(_) => drop(assoc),
    }
    out
}

pub(super) fn do_inventory(assoc: &mut Open, id: &InstanceId) -> Result<Vec<InventoryItem>> {
    let Open { conn, message_id, .. } = assoc;
    on_conn!(conn, a => inventory_on_assoc(a, message_id, id))
}

fn inventory_on_assoc<S>(
    assoc: &mut ClientAssociation<S>,
    message_id: &mut u16,
    id: &InstanceId,
) -> Result<Vec<InventoryItem>>
where S: Read + Write + CloseSocket, ClientAssociation<S>: SyncAssociation<S>
{
    const SERIES_UID: dicom_core::Tag = dicom_core::Tag(0x0020, 0x000E);
    const SOP_INSTANCE_UID: dicom_core::Tag = dicom_core::Tag(0x0008, 0x0018);
    const SOP_CLASS_UID: dicom_core::Tag = dicom_core::Tag(0x0008, 0x0016);

    let pc_id = find_study_root_pc(assoc)?;
    let mut query = |assoc: &mut ClientAssociation<S>, identifier: Vec<u8>| {
        *message_id = message_id.wrapping_add(1);
        execute_cfind(assoc, pc_id, *message_id, identifier)
    };

    let (study_uid, series, sop_uid) = match id {
        InstanceId::Study { study_uid } => {
            let found = query(assoc, encode_identifier_dataset(&[
                (0x0008, 0x0052, encode_str("SERIES")),
                (0x0020, 0x000D, encode_uid(study_uid)),
                (0x0020, 0x000E, encode_empty()),
            ]))?;
            let series: Vec<String> = found.iter().filter_map(|o| uid_of(o, SERIES_UID)).collect();
            (study_uid, series, None)
        }
        InstanceId::Series { study_uid, series_uid } => (study_uid, vec![series_uid.clone()], None),
        InstanceId::Instance { study_uid, series_uid, sop_uid } =>
            (study_uid, vec![series_uid.clone()], Some(sop_uid.as_str())),
    };

    let mut items = Vec::new();
    for series_uid in &series {
        let found = query(assoc, encode_identifier_dataset(&[
            (0x0008, 0x0016, encode_empty()),
            (0x0008, 0x0018, sop_uid.map(encode_uid).unwrap_or_default()),
            (0x0008, 0x0052, encode_str("IMAGE")),
            (0x0020, 0x000D, encode_uid(study_uid)),
            (0x0020, 0x000E, encode_uid(series_uid)),
        ]))?;
        for obj in &found {
            let Some(sop_instance_uid) = uid_of(obj, SOP_INSTANCE_UID) else { continue };
            items.push(InventoryItem {
                series_uid: uid_of(obj, SERIES_UID).unwrap_or_else(|| series_uid.clone()),
                sop_instance_uid,
                sop_class_uid: uid_of(obj, SOP_CLASS_UID),
            });
        }
    }
    debug!(series = series.len(), instances = items.len(), "C-FIND inventory of a retrieve scope");
    Ok(items)
}

fn uid_of(obj: &InMemDicomObject, tag: dicom_core::Tag) -> Option<String> {
    obj.element_opt(tag)
        .ok()
        .flatten()
        .and_then(|e| e.to_str().ok().map(|s| s.trim_end_matches('\0').trim().to_string()))
        .filter(|s| !s.is_empty())
}
