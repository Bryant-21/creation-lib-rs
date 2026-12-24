//! LOOT sorting of a profile's plugin draft through the native Rust `libloot`, with the
//! official masterlist cached under the library. The result is a proposal for the draft.

use crate::error::{Error, Result};
use crate::executables::launch_local_path;
use crate::keys::transaction_key;
use crate::op::Op;
use crate::plugin_inventory::Scope;
use crate::plugin_state::Catalog;
use crate::text::fold;
use libloot::metadata::{File, select_message_content};
use libloot::{EvalMode, Game, GameType, MergeMode};
use serde::Serialize;
use std::collections::BTreeSet;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Masterlist branch matching the libloot 0.29 metadata syntax.
pub const MASTERLIST_BRANCH: &str = "v0.29";

#[derive(Debug, Clone)]
pub struct Draft {
    pub catalog: Arc<Catalog>,
    pub order: Vec<String>,
    /// Folded names of the active plugins.
    pub active: BTreeSet<String>,
    pub locked: Vec<(String, usize)>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Message {
    /// Empty for general (non-plugin) messages.
    pub plugin: String,
    /// `say`, `warn`, `error`, `dirty`, `incompatible` or `requirement`.
    pub level: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Sorted {
    pub current: Vec<String>,
    pub order: Vec<String>,
    pub moved: usize,
    pub masterlist: String,
    pub messages: Vec<Message>,
}

/// The metadata files libloot reads; `None` sorts by masters, flags and record overlaps only.
pub struct Lists {
    pub masterlist: PathBuf,
    pub prelude: Option<PathBuf>,
    pub userlist: Option<PathBuf>,
}

fn failed(what: &str, e: impl Display) -> Error {
    Error::invalid(format!("{what}: {e}"))
}

fn note(plugin: &str, level: &str, text: impl Into<String>) -> Message {
    Message { plugin: plugin.into(), level: level.into(), text: text.into() }
}

fn game_type(game: &str) -> Result<(GameType, &'static str)> {
    Ok(match game {
        "fo4" => (GameType::Fallout4, "fallout4"),
        "skyrimse" => (GameType::SkyrimSE, "skyrimse"),
        "skyrim" => (GameType::Skyrim, "skyrim"),
        "fo3" => (GameType::Fallout3, "fallout3"),
        "fnv" => (GameType::FalloutNV, "falloutnv"),
        "starfield" => (GameType::Starfield, "starfield"),
        _ => return Err(Error::invalid(format!("LOOT does not support game {game}."))),
    })
}

/// Downloads the official masterlist and prelude into `dir`, replacing the cache only on success.
pub fn update_masterlist(dir: &Path, game: &str) -> Result<()> {
    let (_, repo) = game_type(game)?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent("ModBox21")
        .build()
        .map_err(|e| failed("HTTP client", e))?;
    let fetch = |url: String| -> Result<Vec<u8>> {
        let response = client.get(&url).send().map_err(|e| failed(&url, e))?;
        let response = response.error_for_status().map_err(|e| failed(&url, e))?;
        let bytes = response.bytes().map_err(|e| failed(&url, e))?;
        if bytes.is_empty() || bytes.len() > 64 * 1024 * 1024 {
            return Err(Error::invalid(format!("{url}: unexpected size {}", bytes.len())));
        }
        Ok(bytes.to_vec())
    };
    let base = "https://raw.githubusercontent.com/loot";
    let masterlist = fetch(format!("{base}/{repo}/{MASTERLIST_BRANCH}/masterlist.yaml"))?;
    let prelude = fetch(format!("{base}/prelude/{MASTERLIST_BRANCH}/prelude.yaml"))?;
    std::fs::create_dir_all(dir)?;
    for (name, bytes) in [("prelude.yaml", prelude), ("masterlist.yaml", masterlist)] {
        let temp = dir.join(format!("{name}.part"));
        std::fs::write(&temp, bytes)?;
        std::fs::rename(&temp, dir.join(name))?;
    }
    Ok(())
}

/// The cached lists in `dir`, if a masterlist is there.
pub fn cached_lists(dir: &Path) -> Option<Lists> {
    let existing = |name: &str| Some(dir.join(name)).filter(|p| p.is_file());
    Some(Lists {
        masterlist: existing("masterlist.yaml")?,
        prelude: existing("prelude.yaml"),
        userlist: existing("userlist.yaml"),
    })
}

fn is_plugin_name(name: &str) -> bool {
    [".esp", ".esm", ".esl"].iter().any(|s| fold(name).ends_with(s))
}

/// Sorts the draft's active, readable plugins. `data_paths` are the virtual Data providers,
/// highest priority first; the game's own Data is implied by `game_root`.
pub fn sort(draft: &Draft, game_root: &Path, data_paths: Vec<PathBuf>, lists: Option<&Lists>) -> Result<Sorted> {
    let (kind, _) = game_type(&draft.catalog.game)?;
    let mut messages = Vec::new();
    let locked = draft.locked.iter().map(|(n, _)| fold(n)).collect::<BTreeSet<_>>();
    let by_name = draft
        .catalog
        .plugins
        .iter()
        .map(|p| (fold(&p.name), p))
        .collect::<std::collections::BTreeMap<_, _>>();
    let active = draft
        .order
        .iter()
        .filter(|n| draft.active.contains(&fold(n)))
        .filter_map(|n| by_name.get(&fold(n)).copied())
        .collect::<Vec<_>>();

    // libloot evaluates active() conditions against this plugins.txt, not the real game's.
    let local = tempfile::tempdir()?;
    let stars = !["fo3", "fnv", "skyrim"].contains(&draft.catalog.game.as_str());
    let text = active
        .iter()
        .map(|p| format!("{}{}\r\n", if stars { "*" } else { "" }, p.name))
        .collect::<String>();
    std::fs::write(local.path().join("Plugins.txt"), text)?;
    let mut game = Game::with_local_path(kind, game_root, local.path()).map_err(|e| failed("LOOT game handle", e))?;
    game.set_additional_data_paths(data_paths).map_err(|e| failed("LOOT data paths", e))?;
    game.load_current_load_order_state().map_err(|e| failed("LOOT load order state", e))?;

    let masterlist = match lists {
        None => "none".to_owned(),
        Some(lists) => {
            let db = game.database();
            let mut db = db.write().map_err(|e| failed("LOOT database", e))?;
            let loaded = match &lists.prelude {
                Some(prelude) => db.load_masterlist_with_prelude(&lists.masterlist, prelude),
                None => db.load_masterlist(&lists.masterlist),
            };
            match loaded {
                Ok(()) => {
                    if let Some(userlist) = &lists.userlist
                        && let Err(e) = db.load_userlist(userlist)
                    {
                        messages.push(note("", "warn", format!("The LOOT userlist could not be read and was ignored: {e}")));
                    }
                    lists.masterlist.display().to_string()
                }
                Err(e) => {
                    messages.push(note("", "warn", format!("The LOOT masterlist could not be read; sorted by masters and record overlaps only: {e}")));
                    "unreadable".to_owned()
                }
            }
        }
    };

    let mut paths = Vec::new();
    for plugin in &active {
        let path = Path::new(&plugin.path);
        if plugin.path.is_empty() || plugin.ghosted || !game.is_valid_plugin(path) {
            messages.push(note(&plugin.name, "warn", "Not sorted: the plugin file is missing, ghosted or unreadable; it keeps its position."));
        } else {
            paths.push(path);
        }
    }
    game.load_plugins(&paths).map_err(|e| failed("LOOT plugin load", e))?;
    let names = active
        .iter()
        .filter(|p| game.plugin(&p.name).is_some())
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>();
    let sorted = game.sort_plugins(&names).map_err(|e| failed("LOOT could not sort this load order", e))?;

    // Sorted plugins refill the slots the sorted set held; locked and inactive ones stay put.
    let movable = |n: &String| !locked.contains(&fold(n));
    let sorted_set = sorted.iter().map(|n| fold(n)).collect::<BTreeSet<_>>();
    let mut fill = sorted.iter().filter(|n| movable(n));
    let order = draft
        .order
        .iter()
        .map(|n| {
            if sorted_set.contains(&fold(n)) && movable(n) {
                // Same set and count, so a slot always has a sorted plugin to take.
                fill.next().cloned().unwrap_or_else(|| n.clone())
            } else {
                n.clone()
            }
        })
        .collect::<Vec<_>>();
    if !locked.is_empty() {
        messages.push(note("", "say", "Locked plugins kept their priorities; Save checks the result."));
    }

    let db = game.database();
    let db = db.read().map_err(|e| failed("LOOT database", e))?;
    let text = |content: &[libloot::metadata::MessageContent]| {
        select_message_content(content, "en").map(|c| c.text().to_owned()).unwrap_or_default()
    };
    for message in db.general_messages(MergeMode::WithUserMetadata, EvalMode::Evaluate).map_err(|e| failed("LOOT messages", e))? {
        messages.push(note("", &format!("{:?}", message.message_type()).to_lowercase(), text(message.content())));
    }
    let present = |file: &File| -> bool {
        let name = file.name().as_str();
        if is_plugin_name(name) {
            draft.active.contains(&fold(name))
        } else {
            !name.contains('"') && db.evaluate(&format!("file(\"{name}\")")).unwrap_or(false)
        }
    };
    let label = |file: &File| file.display_name().unwrap_or(file.name().as_str()).to_owned();
    for name in &names {
        let Some(meta) = db
            .plugin_metadata(name, MergeMode::WithUserMetadata, EvalMode::Evaluate)
            .map_err(|e| failed("LOOT metadata", e))?
        else {
            continue;
        };
        for message in meta.messages() {
            messages.push(note(name, &format!("{:?}", message.message_type()).to_lowercase(), text(message.content())));
        }
        for dirty in meta.dirty_info() {
            messages.push(note(name, "dirty", format!(
                "{} ITM, {} deleted references, {} deleted navmeshes. Clean with {}. {}",
                dirty.itm_count(),
                dirty.deleted_reference_count(),
                dirty.deleted_navmesh_count(),
                dirty.cleaning_utility(),
                text(dirty.detail()),
            ).trim_end().to_owned()));
        }
        for file in meta.incompatibilities().iter().filter(|f| present(f)) {
            messages.push(note(name, "incompatible", format!("Incompatible with {}.", label(file))));
        }
        for file in meta.requirements().iter().filter(|f| !present(f)) {
            messages.push(note(name, "requirement", format!("Requires {}, which is missing or inactive.", label(file))));
        }
    }
    let moved = draft.order.iter().zip(&order).filter(|(a, b)| a != b).count();
    Ok(Sorted { current: draft.order.clone(), order, moved, masterlist, messages })
}

/// Sorts the draft through the profile's virtual Data: game Data, enabled mods, overwrite.
/// Fetches the masterlist when `refresh` is set or none is cached; offline uses the cache.
pub fn sort_profile(scope: &Scope, profile: &str, draft: &Draft, refresh: bool, op: &Op) -> Result<Sorted> {
    let game = draft.catalog.game.clone();
    game_type(&game)?;
    let data = scope.snapshot(profile, false)?;
    let root = data.configuration["game"]["gamepath"].as_str().unwrap_or("");
    if root.is_empty() {
        return Err(Error::invalid("Set this profile's game directory before sorting plugins."));
    }
    let game_root = launch_local_path(root, "Plugin game directory", true)?;
    let overwrite = scope.root().join("runtime").join("profiles").join(transaction_key(profile)?).join("overwrite");
    let mut paths = vec![overwrite];
    paths.extend(
        data.rows
            .iter()
            .rev()
            .filter(|r| r.enabled && r.kind != "separator" && !r.source.is_empty())
            .map(|r| PathBuf::from(&r.source)),
    );
    paths.retain(|p| p.is_dir());
    op.check()?;
    let dir = scope.library.root().join("loot").join(&game);
    let mut notes = Vec::new();
    if refresh || cached_lists(&dir).is_none() {
        op.report(None, "Downloading the LOOT masterlist");
        if let Err(e) = update_masterlist(&dir, &game) {
            notes.push(note("", "warn", format!("Could not download the LOOT masterlist{}: {e}", if cached_lists(&dir).is_some() { "; using the cached copy" } else { "" })));
        }
    }
    let lists = cached_lists(&dir);
    if lists.is_none() {
        notes.push(note("", "warn", "No LOOT masterlist is available; sorted by masters, flags and record overlaps only."));
    }
    op.report(None, "Sorting plugins with LOOT");
    let mut sorted = sort(draft, &game_root, paths, lists.as_ref())?;
    notes.append(&mut sorted.messages);
    sorted.messages = notes;
    Ok(sorted)
}
