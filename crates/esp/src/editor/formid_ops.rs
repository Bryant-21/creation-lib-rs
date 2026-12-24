//! FormID operations (port of `editor/formid_ops.py`): Change, Renumber, Compact-for-ESL, Inject into Master.
//!
//! All four go through [`apply_object_id_mapping`], which rewrites in every loaded plugin each record's own FormID
//! and each reference whose object id is in the map and whose high byte points at the owning plugin. Inject also
//! moves ownership to the target master, so the high byte is rewritten per plugin.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;

use crate::editor::session::{EditorSession, exc_name};
use crate::error::{EspError, EspResult};
use crate::plugin_runtime as rt;

const OBJECT_ID_MASK: u32 = 0x00FF_FFFF;
const FIRST_FREE_OBJECT_ID: u32 = 0x800;

/// The high byte `owner` has in `plugin`'s master space (`plugin`'s own index when they are the same plugin).
fn master_index(session: &EditorSession, plugin_handle: u64, owner_handle: u64) -> EspResult<Option<u8>> {
    let plugin = session.get_by_handle(plugin_handle).expect("handle comes from the session");
    let masters = plugin.plugin().header()?.masters;
    if plugin_handle == owner_handle {
        return Ok(Some((masters.len() & 0xFF) as u8));
    }
    let owner_name = session.get_by_handle(owner_handle).expect("handle checked by caller").plugin_name.to_lowercase();
    Ok(masters.iter().position(|m| m.to_lowercase() == owner_name).map(|i| i as u8))
}

fn ensure_master_present(session: &mut EditorSession, plugin_handle: u64, master_handle: u64) -> EspResult<()> {
    if plugin_handle == master_handle {
        return Ok(());
    }
    let plugin = session.get_by_handle(plugin_handle).expect("handle comes from the session");
    let master_name = session.get_by_handle(master_handle).expect("handle checked by caller").plugin_name.clone();
    let lowered = master_name.to_lowercase();
    if plugin.plugin().header()?.masters.iter().any(|m| m.to_lowercase() == lowered) {
        return Ok(());
    }
    if let Err(err) = plugin.plugin().add_master(&master_name, 0) {
        session.push_log(format!(
            "ERROR: ensure_master_present: add_master {master_name} failed [exc {}]",
            exc_name(&err)
        ));
    }
    Ok(())
}

fn owned_object_ids(handle: u64) -> BTreeSet<u32> {
    rt::plugin_handle_owned_object_ids_native(handle).unwrap_or_default().into_iter().collect()
}

/// Applies `object_id_map` (24-bit keys) to every record/reference pointing at `owning_handle`. With a
/// `new_owning_handle` other than the owner (the Inject case) each referenced high byte moves to it and the target
/// plugins gain it as a master. Returns the number of records rewritten across all plugins.
pub fn apply_object_id_mapping(
    session: &mut EditorSession,
    owning_handle: u64,
    object_id_map: &BTreeMap<u32, u32>,
    new_owning_handle: Option<u64>,
) -> EspResult<usize> {
    if object_id_map.is_empty() {
        return Ok(0);
    }
    if session.get_by_handle(owning_handle).is_none() {
        return Err(EspError::runtime(format!("unknown owning handle {owning_handle}")));
    }
    let target_handle = new_owning_handle.unwrap_or(owning_handle);
    if session.get_by_handle(target_handle).is_none() {
        return Err(EspError::runtime(format!("unknown target handle {target_handle}")));
    }
    let target_name = session.get_by_handle(target_handle).expect("checked above").plugin_name.clone();
    let pairs: Vec<(u32, u32)> = object_id_map.iter().map(|(k, v)| (*k, *v)).collect();

    let mut rewritten = 0;
    let handles: Vec<u64> = session.plugins().iter().map(|p| p.handle).collect();
    for handle in handles {
        let Some(old_high) = master_index(session, handle, owning_handle)? else {
            continue;
        };
        let new_high = if target_handle != owning_handle {
            ensure_master_present(session, handle, target_handle)?;
            match master_index(session, handle, target_handle)? {
                Some(high) => high,
                None => {
                    let name = session.get_by_handle(handle).expect("handle comes from the session").plugin_name.clone();
                    session.push_log(format!("WARNING: skipping {name} \u{2014} could not add target master {target_name}"));
                    continue;
                }
            }
        } else {
            old_high
        };
        rewritten += rt::plugin_handle_apply_object_id_mapping_native(handle, old_high, new_high, pairs.clone())?;
    }
    session.invalidate_cache();
    Ok(rewritten)
}

/// Reassigns `old_form_id` to `new_form_id`; the owner is the load-order winner of `old_form_id`.
pub fn change_form_id(session: &mut EditorSession, old_form_id: u32, new_form_id: u32) -> EspResult<usize> {
    if new_form_id == 0 || new_form_id == 0x14 {
        return Err(EspError::value(format!("refusing to assign reserved FormID 0x{new_form_id:08X}")));
    }
    let Some((owning_handle, _)) = session.resolve_form_id(old_form_id, None)? else {
        return Err(EspError::value(format!("FormID 0x{old_form_id:08X} not found")));
    };
    let map = BTreeMap::from([(old_form_id & OBJECT_ID_MASK, new_form_id & OBJECT_ID_MASK)]);
    apply_object_id_mapping(session, owning_handle, &map, None)
}

fn set_next_object_id(session: &EditorSession, handle: u64, next: u32) -> EspResult<()> {
    let plugin = session.get_by_handle(handle).ok_or_else(|| EspError::runtime(format!("unknown handle {handle}")))?;
    plugin.plugin().set_header_field("next_object_id", &json!(next))
}

/// Renumbers every record owned by `handle` to sequential object ids starting at `base_object_id`.
pub fn renumber_form_ids_from(session: &mut EditorSession, handle: u64, base_object_id: u32) -> EspResult<usize> {
    if !(FIRST_FREE_OBJECT_ID..=OBJECT_ID_MASK).contains(&base_object_id) {
        return Err(EspError::value(format!("base_object_id 0x{base_object_id:06X} out of range")));
    }
    let owned = owned_object_ids(handle);
    let Some(count) = u32::try_from(owned.len()).ok().filter(|c| *c > 0) else {
        return Ok(0);
    };
    let max_new = u64::from(base_object_id) + u64::from(count) - 1;
    if max_new > u64::from(OBJECT_ID_MASK) {
        return Err(EspError::value(format!("renumber overflows: would need up to 0x{max_new:06X}")));
    }
    // The destination range is the plugin's own ids, so it cannot collide with ids outside the source set.
    let mapping: BTreeMap<u32, u32> =
        owned.iter().zip(base_object_id..).filter(|(old, new)| old != &new).map(|(old, new)| (*old, new)).collect();
    if mapping.is_empty() {
        return Ok(0);
    }
    let rewritten = apply_object_id_mapping(session, handle, &mapping, None)?;
    set_next_object_id(session, handle, (max_new + 1) as u32)?;
    Ok(rewritten)
}

/// Packs owned object ids into `[0x800, 0x1000)`; refuses plugins owning more than 2048 records.
pub fn compact_for_esl(session: &mut EditorSession, handle: u64) -> EspResult<usize> {
    let owned = owned_object_ids(handle).len();
    if owned > 0x800 {
        return Err(EspError::value(format!(
            "too many records for ESL: {owned} > 2048 (ESL object_id range is 0x800..0xFFF)"
        )));
    }
    renumber_form_ids_from(session, handle, FIRST_FREE_OBJECT_ID)
}

/// Moves every record owned by `source_handle` into `target_handle`'s namespace with fresh object ids.
pub fn inject_into_master(session: &mut EditorSession, source_handle: u64, target_handle: u64) -> EspResult<usize> {
    if source_handle == target_handle {
        return Ok(0);
    }
    let (Some(target), Some(_)) = (session.get_by_handle(target_handle), session.get_by_handle(source_handle)) else {
        return Err(EspError::runtime("unknown source/target handle"));
    };
    let source_ids = owned_object_ids(source_handle);
    if source_ids.is_empty() {
        return Ok(0);
    }
    let mut taken = owned_object_ids(target_handle);
    let mut next_id = Some(target.plugin().header()?.next_object_id).filter(|n| *n != 0).unwrap_or(FIRST_FREE_OBJECT_ID);
    let mut mapping = BTreeMap::new();
    for old in source_ids {
        while taken.contains(&next_id) || next_id < FIRST_FREE_OBJECT_ID {
            next_id += 1;
        }
        mapping.insert(old, next_id);
        taken.insert(next_id);
        next_id += 1;
    }
    let rewritten = apply_object_id_mapping(session, source_handle, &mapping, Some(target_handle))?;
    set_next_object_id(session, target_handle, next_id)?;
    Ok(rewritten)
}
