//! Cleanup operations (port of `editor/cleanup.py`): Remove ITM records, and Undelete and Disable References.
//!
//! The ITM check is the native deep validator (injected master records are never ITM); NAVM is never undeleted.

use crate::editor::session::{EditorSession, exc_name};
use crate::error::EspResult;
use crate::plugin_runtime as rt;
use crate::validate::validate_plugin_deep_native;

/// Reference signatures eligible for Undelete & Disable (NAVM is excluded, as in xEdit).
const UNDELETE_SIGNATURES: [&str; 11] =
    ["ACHR", "ACRE", "PARW", "PBAR", "PBEA", "PCON", "PFLA", "PGRE", "PHZD", "PMIS", "REFR"];

fn target_handles(session: &EditorSession, handles: Option<&[u64]>) -> Vec<u64> {
    match handles {
        Some(handles) => handles.to_vec(),
        None => session.active().map(|p| p.handle).into_iter().collect(),
    }
}

/// Removes every ITM record from `handles` (default: the active plugin) and returns the removed FormIDs.
pub fn remove_itm_records(session: &mut EditorSession, handles: Option<&[u64]>) -> EspResult<Vec<u32>> {
    let load_order: Vec<(u64, String)> = session.plugins().iter().map(|p| (p.handle, p.plugin_name.clone())).collect();
    let mut removed = Vec::new();
    let mut log = Vec::new();
    for handle in target_handles(session, handles) {
        let Some(target) = session.get_by_handle(handle) else {
            continue;
        };
        for (_, category, issue_handle, _, _, form_id, _, _) in validate_plugin_deep_native(handle, load_order.clone())? {
            let Some(form_id) = form_id.filter(|_| category == "itm" && issue_handle == handle) else {
                continue;
            };
            match target.plugin().remove_record(form_id) {
                Ok(true) => removed.push(form_id),
                Ok(false) => {}
                Err(err) => log.push(format!("ERROR: remove_record failed for 0x{form_id:08X} [exc {}]", exc_name(&err))),
            }
        }
    }
    for line in log {
        session.push_log(line);
    }
    if !removed.is_empty() {
        session.invalidate_cache();
    }
    Ok(removed)
}

/// Undeletes deleted REFR/ACHR/etc. records of `handles` (default: the active plugin) and marks them initially
/// disabled; returns the fixed FormIDs.
pub fn undelete_and_disable_refs(session: &mut EditorSession, handles: Option<&[u64]>) -> EspResult<Vec<u32>> {
    let signatures: Vec<String> = UNDELETE_SIGNATURES.iter().map(|s| (*s).to_owned()).collect();
    let mut fixed = Vec::new();
    for handle in target_handles(session, handles) {
        match rt::plugin_handle_undelete_and_disable_refs_native(handle, signatures.clone()) {
            Ok(ids) => fixed.extend(ids),
            Err(err) => session.push_log(format!(
                "ERROR: undelete_and_disable_refs failed for handle {handle} [exc {}]",
                exc_name(&err)
            )),
        }
    }
    if !fixed.is_empty() {
        session.invalidate_cache();
    }
    Ok(fixed)
}
