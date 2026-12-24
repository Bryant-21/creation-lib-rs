//! Compatibility-patch authoring on top of `EditorSession` (port of `editor/patch.py`).
//!
//! A patch plugin is a new in-memory plugin that masters the conflicting plugins and holds overrides combining their
//! edits. `add_winner_to_patch` copies a conflict's load-order winner; `automerge_to_patch` runs the native merge and
//! falls back to copy-winner for non-mergeable signatures. The Python `PatchError` is a `RuntimeError`, so it surfaces
//! as `EspError::Runtime` with the same message.

use std::collections::BTreeSet;

use crate::editor::conflicts_view::ConflictReport;
use crate::editor::override_ops::copy_as_override;
use crate::editor::session::EditorSession;
use crate::error::{EspError, EspResult};
use crate::plugin_api::Plugin;
use crate::plugin_runtime as rt;

/// Creates an empty patch plugin, registers it in the session load order and returns its handle. The game defaults to
/// the active plugin's, then the first plugin's, then `fo4`. With `set_as_target` it becomes the patch target and the
/// active plugin.
pub fn create_patch_plugin(
    session: &mut EditorSession,
    plugin_name: &str,
    game: Option<&str>,
    set_as_target: bool,
) -> EspResult<u64> {
    if plugin_name.is_empty() {
        return Err(EspError::runtime("plugin_name is required"));
    }
    let game = match game {
        Some(game) => game.to_owned(),
        None => session
            .active()
            .or_else(|| session.plugins().first())
            .map_or_else(|| "fo4".to_owned(), |p| p.game.clone()),
    };
    let plugin = Plugin::new(plugin_name, &game)?;
    let handle = session.push_virtual_plugin(plugin, game, plugin_name.to_owned());
    if set_as_target {
        session.patch = Some(handle);
        session.set_active(handle);
    }
    Ok(handle)
}

/// Forgets the patch target; the plugin stays loaded.
pub fn clear_patch_target(session: &mut EditorSession) {
    session.patch = None;
}

/// Adds each name to the patch's master table unless it is empty or already present (case-insensitive).
pub fn ensure_patch_masters<'a>(
    session: &mut EditorSession,
    patch_handle: u64,
    plugin_names: impl IntoIterator<Item = &'a str>,
) {
    let mut existing: BTreeSet<String> = masters_of(patch_handle).iter().map(|m| m.to_lowercase()).collect();
    for name in plugin_names {
        if name.is_empty() || existing.contains(&name.to_lowercase()) {
            continue;
        }
        match rt::plugin_handle_add_master_native(patch_handle, name, Some(0)) {
            Ok(()) => {
                existing.insert(name.to_lowercase());
            }
            Err(_) => session.push_log(format!("ERROR: Failed to add master {name} to patch handle {patch_handle}")),
        }
    }
}

/// Copies the load-order winner of `form_id` into the patch as an override; `true` if a record was inserted.
pub fn add_winner_to_patch(session: &mut EditorSession, patch_handle: u64, form_id: u32) -> EspResult<bool> {
    let Some((source_handle, _)) = session.resolve_form_id(form_id, None)? else {
        session.push_log(format!("WARNING: add_winner_to_patch: form_id 0x{form_id:08X} not found"));
        return Ok(false);
    };
    if source_handle == patch_handle {
        return Ok(false);
    }
    Ok(!copy_as_override(session, form_id, false, Some(patch_handle), None)?.is_empty())
}

/// Copies the winner of each report into the patch, first mastering every chain plugin so the patch depends on all
/// sources (xEdit's default compatibility patch). Returns how many winners were inserted.
pub fn add_winners_to_patch(session: &mut EditorSession, patch_handle: u64, reports: &[ConflictReport]) -> usize {
    let names: BTreeSet<&str> = reports.iter().flat_map(|r| r.chain.iter().map(|e| e.plugin_name.as_str())).collect();
    ensure_patch_masters(session, patch_handle, names);
    let mut count = 0;
    for report in reports {
        match add_winner_to_patch(session, patch_handle, report.form_id) {
            Ok(true) => count += 1,
            Ok(false) => {}
            Err(_) => session.push_log(format!("ERROR: Failed to add winner 0x{:08X}", report.form_id)),
        }
    }
    count
}

/// Merges a report into the patch when the native merge supports it, otherwise copies the winner.
pub fn automerge_to_patch(session: &mut EditorSession, patch_handle: u64, report: &ConflictReport) -> EspResult<bool> {
    ensure_patch_masters(session, patch_handle, report.chain.iter().map(|e| e.plugin_name.as_str()));
    if report.mergeable {
        let chain = report
            .chain
            .iter()
            .map(|e| (e.plugin_handle, e.plugin_name.clone(), e.load_order_index, e.form_id))
            .collect();
        if rt::plugin_handle_merge_conflict_to_patch_native(patch_handle, report.signature.clone(), chain)? {
            session.invalidate_cache();
            return Ok(true);
        }
    }
    add_winner_to_patch(session, patch_handle, report.form_id)
}

fn masters_of(handle: u64) -> Vec<String> {
    rt::plugin_handle_get_meta_native(handle, false).map(|meta| meta.4.5).unwrap_or_default()
}
