//! Orphan-record detection by reachability BFS (port of `editor/reachable.py`; xEdit's `mniNavBuildReachable`).
//!
//! BFS over outbound references from record types the engine always loads plus a few hardcoded FormIDs; unvisited
//! records are orphans. The native back-reference index also answers forward-reference queries, so no pre-build is
//! needed.

use std::collections::{HashSet, VecDeque};

use crate::editor::session::EditorSession;
use crate::plugin_runtime as rt;

/// Game-agnostic entry points: loaded by the engine whether or not anything references them.
const ENTRY_POINT_SIGS: [&str; 17] = [
    "ADDN", "ANIO", "AVIF", "BSGN", "CAMS", "COBJ", "CPTH", "DFOB", "DLVW", "DOBJ", "GMST", "IDLE", "LSCR", "NAVI",
    "RADS", "SKIL", "CLAS",
];
const MODERN_EXTRA_SIGS: [&str; 4] = ["QUST", "PERK", "MGEF", "WRLD"];
const HARDCODED_FORM_IDS: [u32; 10] = [0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D];

/// Sorted entry-point signatures for `game`.
pub fn entry_points_for_game(game: &str) -> Vec<&'static str> {
    let mut sigs = ENTRY_POINT_SIGS.to_vec();
    if matches!(game, "fo4" | "fo76" | "skyrimse" | "starfield") {
        sigs.extend(MODERN_EXTRA_SIGS);
    }
    sigs.sort_unstable();
    sigs
}

/// FormIDs reachable from the entry points, across all plugins or only `handle`'s seeds.
pub fn build_reachable_set(session: &mut EditorSession, handle: Option<u64>) -> HashSet<u32> {
    let targets: Vec<u64> = match handle {
        Some(h) => vec![h],
        None => session.plugins().iter().map(|p| p.handle).collect(),
    };

    let mut queue: VecDeque<(u64, u32)> = VecDeque::new();
    for h in targets {
        let Some(plugin) = session.get_by_handle(h) else { continue };
        let sigs = entry_points_for_game(&plugin.game).into_iter().map(str::to_owned).collect();
        if let Ok(ids) = rt::plugin_handle_record_form_ids_native(h, Some(sigs)) {
            queue.extend(ids.into_iter().map(|id| (h, id)));
        }
    }
    for fid in HARDCODED_FORM_IDS {
        if let Ok(Some((h, _))) = session.resolve_form_id(fid, None) {
            queue.push_back((h, fid));
        }
    }

    let mut visited: HashSet<u32> = HashSet::new();
    while let Some((handle_id, fid)) = queue.pop_front() {
        if !visited.insert(fid) {
            continue;
        }
        let Ok(refs) = rt::plugin_handle_get_referenced_form_ids_native(handle_id, fid) else { continue };
        for reference in refs {
            if visited.contains(&reference) {
                continue;
            }
            if let Ok(Some((owner, _))) = session.resolve_form_id(reference, None) {
                queue.push_back((owner, reference));
            }
        }
    }
    visited
}

/// FormIDs of records in `handle` (default: the active plugin) that are not reachable from any loaded plugin.
pub fn find_orphan_records(session: &mut EditorSession, handle: Option<u64>) -> Vec<u32> {
    let Some(target) = handle.or_else(|| session.active().map(|p| p.handle)) else { return Vec::new() };
    if session.get_by_handle(target).is_none() {
        return Vec::new();
    }
    let reachable = build_reachable_set(session, None);
    let ids = rt::plugin_handle_record_form_ids_native(target, None).unwrap_or_default();
    ids.into_iter().filter(|id| !reachable.contains(id)).collect()
}
