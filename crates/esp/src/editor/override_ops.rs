//! Copy-as-override and copy-as-new-record, as in xEdit (port of `editor/override.py`).
//!
//! An override keeps the FormID and adds the source plugin plus the owners of the record's outbound FormIDs as
//! masters; a new record gets a fresh FormID in the target and only needs masters for what it still references.
//! `deep` also copies everything reachable through outbound FormIDs (BFS, deduped). Like xEdit's
//! `AddRequiredMasters`, a master that loads at or after the target is refused and the record skipped.

use std::collections::{HashSet, VecDeque};

use crate::editor::session::EditorSession;
use crate::error::{EspError, EspResult};
use crate::plugin_runtime as rt;

/// Copies `source_form_id` into the target (default: the active plugin) as an override; returns the inserted ids.
pub fn copy_as_override(
    session: &mut EditorSession,
    source_form_id: u32,
    deep: bool,
    target_handle: Option<u64>,
    source_handle: Option<u64>,
) -> EspResult<Vec<u32>> {
    copy_records(session, source_form_id, target_handle, source_handle, false, deep)
}

/// Copies `source_form_id` into the target as a brand-new record under a fresh FormID of the target's own slot.
pub fn copy_as_new(
    session: &mut EditorSession,
    source_form_id: u32,
    deep: bool,
    target_handle: Option<u64>,
    source_handle: Option<u64>,
) -> EspResult<Vec<u32>> {
    copy_records(session, source_form_id, target_handle, source_handle, true, deep)
}

fn copy_records(
    session: &mut EditorSession,
    source_form_id: u32,
    target_handle: Option<u64>,
    source_handle: Option<u64>,
    as_new: bool,
    deep: bool,
) -> EspResult<Vec<u32>> {
    let target_handle = match target_handle {
        Some(handle) => handle,
        None => session
            .active()
            .map(|p| p.handle)
            .ok_or_else(|| EspError::runtime("No active plugin to receive overrides"))?,
    };
    if session.get_by_handle(target_handle).is_none() {
        return Err(EspError::runtime(format!("Unknown target handle: {target_handle}")));
    }

    let mut queue = VecDeque::from([(source_handle, source_form_id, true)]);
    let mut seen: HashSet<(u64, u32)> = HashSet::new();
    let mut inserted = Vec::new();

    while let Some((context_handle, fid, is_root)) = queue.pop_front() {
        let located: Option<(u64, u32)> = match (is_root, context_handle) {
            (true, Some(context)) => match rt::plugin_handle_record_summary_native(context, fid) {
                Ok(Some((form_id, _, _))) if form_id == fid => Some((context, form_id)),
                _ => None,
            },
            _ => session.resolve_form_id(fid, context_handle)?.map(|(h, record)| (h, record.form_id)),
        };
        let Some((source, source_id)) = located else {
            session.push_log(format!("WARNING: copy: source FormID 0x{fid:08X} not found in load order"));
            continue;
        };
        if !seen.insert((source, source_id)) {
            continue;
        }
        if source == target_handle && !as_new {
            if deep {
                queue.extend(outbound(source, source_id).into_iter().map(|r| (Some(target_handle), r, false)));
            }
            continue;
        }
        if session.get_by_handle(source).is_none() {
            continue;
        }

        let required = collect_required_masters(session, source, source_id, !as_new)?;
        if let Err(message) = ensure_masters(session, target_handle, &required) {
            session.push_log(format!("ERROR: copy: {message}"));
            continue;
        }

        match rt::plugin_handle_copy_record_native(source, source_id, target_handle, as_new) {
            Ok(Some(copied)) => inserted.push(copied),
            Ok(None) => continue,
            Err(_) => {
                session.push_log(format!("ERROR: copy: native copy failed for source 0x{fid:08X}"));
                continue;
            }
        }
        if deep {
            queue.extend(outbound(source, source_id).into_iter().map(|r| (Some(source), r, false)));
        }
    }
    session.invalidate_cache();
    Ok(inserted)
}

/// Plugin names that must be masters of the target: the source (overrides only) and every owner of an outbound id.
fn collect_required_masters(
    session: &mut EditorSession,
    source_handle: u64,
    source_form_id: u32,
    include_source: bool,
) -> EspResult<Vec<String>> {
    let mut required: Vec<String> = Vec::new();
    let mut seen_lower: HashSet<String> = HashSet::new();
    let mut add = |name: &str| {
        if seen_lower.insert(name.to_lowercase()) {
            required.push(name.to_owned());
        }
    };
    if include_source
        && let Some(source) = session.get_by_handle(source_handle)
    {
        add(&source.plugin_name);
    }
    for reference in outbound(source_handle, source_form_id) {
        let Some((owner, _)) = session.resolve_form_id(reference, None)? else { continue };
        if let Some(owning) = session.get_by_handle(owner) {
            add(&owning.plugin_name);
        }
    }
    Ok(required)
}

/// Adds each missing master to the target; refuses (per xEdit) one that loads at or after the target.
fn ensure_masters(session: &mut EditorSession, target_handle: u64, required: &[String]) -> Result<(), String> {
    if required.is_empty() {
        return Ok(());
    }
    let target = session.get_by_handle(target_handle).ok_or("unknown target")?;
    let (target_index, target_name) = (target.load_order_index, target.plugin_name.clone());
    let mut existing: Vec<String> =
        target.plugin().masters().unwrap_or_default().iter().map(|m| m.to_lowercase()).collect();
    for name in required {
        let key = name.to_lowercase();
        if key == target_name.to_lowercase() || existing.contains(&key) {
            continue;
        }
        if session.get_by_name(name).is_some_and(|owning| owning.load_order_index >= target_index) {
            return Err(format!("required master '{name}' loads after target '{target_name}' — refusing to add"));
        }
        if rt::plugin_handle_add_master_native(target_handle, name, Some(0)).is_err() {
            session.push_log(format!("ERROR: Failed to add master {name} to {target_name}"));
            continue;
        }
        existing.push(key);
    }
    Ok(())
}

pub(crate) fn outbound(handle: u64, form_id: u32) -> Vec<u32> {
    rt::plugin_handle_get_referenced_form_ids_native(handle, form_id).unwrap_or_default()
}
