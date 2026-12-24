//! Master-list operations (port of `editor/masters_ops.py`): Add, Sort and Clean Masters.
//!
//! `Plugin::set_masters` swaps the list and remaps every FormID high byte atomically; this module only decides the
//! new list. Clean Masters never drops the game's primary master; Add Masters refuses masters that load after the
//! target.

use std::collections::HashSet;

use crate::editor::session::{EditorSession, exc_name};
use crate::error::{EspError, EspResult};
use crate::plugin_api::HeaderView;
use crate::plugin_runtime as rt;

fn game_master(game: &str) -> &'static str {
    match game {
        "fo4" => "fallout4.esm",
        "fo76" => "seventysix.esm",
        "skyrimse" => "skyrim.esm",
        "starfield" => "starfield.esm",
        "fo3" => "fallout3.esm",
        "fnv" => "falloutnv.esm",
        "oblivion" => "oblivion.esm",
        _ => "",
    }
}

fn unknown_handle(handle: u64) -> EspError {
    EspError::runtime(format!("unknown handle {handle}"))
}

/// Adds `names` as masters of `handle` and returns those actually added. Skips names already present, the target
/// itself, and masters that load after the target.
pub fn add_masters(session: &mut EditorSession, handle: u64, names: &[&str]) -> EspResult<Vec<String>> {
    let target = session.get_by_handle(handle).ok_or_else(|| unknown_handle(handle))?;
    let mut existing: HashSet<String> = target.plugin().header()?.masters.iter().map(|m| m.to_lowercase()).collect();
    let target_index = target.load_order_index;
    let target_name = target.plugin_name.clone();
    let target_name_lower = target_name.to_lowercase();
    let mut log = Vec::new();
    let mut added = Vec::new();
    for name in names {
        let key = name.to_lowercase();
        if existing.contains(&key) || key == target_name_lower {
            continue;
        }
        if session.get_by_name(name).is_some_and(|owning| owning.load_order_index >= target_index) {
            log.push(format!("WARNING: add_masters: skipping {name} (loads after target {target_name})"));
            continue;
        }
        let target = session.get_by_handle(handle).ok_or_else(|| unknown_handle(handle))?;
        if let Err(err) = target.plugin().add_master(name, 0) {
            log.push(format!("ERROR: add_masters: native add_master failed for {name} [exc {}]", exc_name(&err)));
            continue;
        }
        existing.insert(key);
        added.push((*name).to_owned());
    }
    for line in log {
        session.push_log(line);
    }
    if !added.is_empty() {
        session.invalidate_cache();
    }
    Ok(added)
}

fn master_pairs(header: HeaderView) -> Vec<(String, u64)> {
    let mut sizes = header.master_sizes;
    sizes.resize(header.masters.len(), 0);
    header.masters.into_iter().zip(sizes).collect()
}

/// Reorders the target's masters to match the current load order; masters that are not loaded keep their relative
/// order at the end.
pub fn sort_masters(session: &mut EditorSession, handle: u64) -> EspResult<()> {
    let target = session.get_by_handle(handle).ok_or_else(|| unknown_handle(handle))?;
    let current = master_pairs(target.plugin().header()?);
    let mut indexed: Vec<(usize, &(String, u64))> = current.iter().enumerate().collect();
    indexed.sort_by_key(|(index, (name, _))| {
        let order = session.get_by_name(name).map_or(1_000_000_000 + *index, |p| p.load_order_index);
        (order, *index)
    });
    let sorted: Vec<(String, u64)> = indexed.into_iter().map(|(_, pair)| pair.clone()).collect();
    if sorted == current {
        return Ok(());
    }
    target.plugin().set_masters(&sorted)?;
    session.invalidate_cache();
    Ok(())
}

/// Drops masters that no FormID references and returns their names.
pub fn clean_masters(session: &mut EditorSession, handle: u64) -> EspResult<Vec<String>> {
    let target = session.get_by_handle(handle).ok_or_else(|| unknown_handle(handle))?;
    let masters = master_pairs(target.plugin().header()?);
    if masters.is_empty() {
        return Ok(Vec::new());
    }
    // An unreadable usage scan counts as "nothing used".
    let used: HashSet<u8> =
        rt::plugin_handle_used_master_indices_native(handle).unwrap_or_default().into_iter().collect();
    let game_master = game_master(&target.game);
    let (mut keep, mut dropped) = (Vec::new(), Vec::new());
    for (index, (name, size)) in masters.into_iter().enumerate() {
        if u8::try_from(index).is_ok_and(|i| used.contains(&i)) || name.to_lowercase() == game_master {
            keep.push((name, size));
        } else {
            dropped.push(name);
        }
    }
    if dropped.is_empty() {
        return Ok(dropped);
    }
    target.plugin().set_masters(&keep)?;
    session.invalidate_cache();
    Ok(dropped)
}
