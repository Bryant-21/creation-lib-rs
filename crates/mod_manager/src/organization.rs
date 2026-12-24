use crate::error::{Error, Result};
use crate::fs::relative_path;
use crate::op::Op;
use crate::encoding;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use unicode_casefold::UnicodeCaseFold;

pub fn entries(connection: &Connection, profile: &str) -> Result<Vec<Value>> {
    let mut statement = connection.prepare("SELECT mod_id,priority,enabled,group_name FROM entries WHERE profile_id=? ORDER BY priority,mod_id")?;
    statement
        .query_map([profile], |row| Ok(json!({"mod_id": row.get::<_,String>(0)?, "priority": row.get::<_,i64>(1)?, "enabled": row.get::<_,i64>(2)?, "group_name": row.get::<_,String>(3)?})))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Error::from)
}

pub fn history(connection: &Connection, profile: &str, before: &[Value], kind: &str) -> Result<()> {
    let after = entries(connection, profile)?;
    if before != after {
        connection.execute("INSERT INTO organization_history(id,profile_id,kind,snapshot,expected) VALUES (?,?,?,?,?)",
            params![uuid::Uuid::new_v4().simple().to_string(), profile, kind, serde_json::to_string(before).unwrap(), encoding::digest(&json!(after), true, true)])?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn bulk(
    connection: &Connection,
    profile: &str,
    selected: Vec<String>,
    enabled: Option<bool>,
    group: Option<&str>,
    priority: Option<i64>,
    expected: Option<&str>,
    op: &Op,
) -> Result<()> {
    let selected: BTreeSet<_> = selected.into_iter().collect();
    if selected.is_empty() {
        return Err(Error::invalid("Select one or more mods first."));
    }
    let group = group
        .map(|value| relative_path(value.trim(), true))
        .transpose()?;
    crate::db::begin_immediate(connection)?;
    let before = entries(connection, profile)?;
    if expected.is_some_and(|value| value != encoding::digest(&json!(before), true, true)) {
        return Err(Error::invalid(
            "Profile entries changed during the reviewed operation. Refresh and try again.",
        ));
    }
    let known: BTreeSet<_> = before.iter().map(|row| row["mod_id"].as_str().unwrap()).collect();
    if !selected.iter().all(|id| known.contains(id.as_str())) {
        return Err(Error::invalid("Selected mods no longer belong to this profile."));
    }
    op.check()?;
    for id in &selected {
        if let Some(enabled) = enabled {
            connection.execute("UPDATE entries SET enabled=? WHERE profile_id=? AND mod_id=? AND mod_id IN (SELECT id FROM mods WHERE kind!='separator')", params![enabled,profile,id])?;
        }
        if let Some(group) = &group {
            connection.execute(
                "UPDATE entries SET group_name=? WHERE profile_id=? AND mod_id=?",
                params![group, profile, id],
            )?;
        }
    }
    if let Some(priority) = priority {
        let (moving, mut remaining): (Vec<_>, Vec<_>) = before
            .iter()
            .map(|row| row["mod_id"].as_str().unwrap())
            .partition(|id| selected.contains(*id));
        let target = priority.clamp(0, remaining.len() as i64) as usize;
        remaining.splice(target..target, moving);
        for (index, id) in remaining.iter().enumerate() {
            connection.execute(
                "UPDATE entries SET priority=? WHERE profile_id=? AND mod_id=?",
                params![index as i64, profile, id],
            )?;
        }
    }
    sync_plugins(connection, profile, &before)?;
    history(connection, profile, &before, "bulk")?;
    op.hit("organization")?;
    op.check()
}

pub fn separator(
    connection: &Connection,
    profile: &str,
    name: &str,
    group: &str,
    op: &Op,
) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 200 || name.chars().any(|c| c < ' ') {
        return Err(Error::invalid(
            "Give the group a short name without control characters.",
        ));
    }
    let group = relative_path(
        if group.trim().is_empty() {
            name
        } else {
            group.trim()
        },
        false,
    )?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    crate::db::begin_immediate(connection)?;
    if !connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM profiles WHERE id=?)",
        [profile],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(Error::invalid("Select a local profile first."));
    }
    let before = entries(connection, profile)?;
    connection.execute(
        "INSERT INTO mods(id,name,source,kind) VALUES (?,?,'','separator')",
        params![id, name],
    )?;
    connection.execute(
        "INSERT INTO entries VALUES (?,?,?,0,?)",
        params![profile, id, before.len() as i64, group],
    )?;
    history(connection, profile, &before, "group")?;
    op.check()?;
    Ok(id)
}

pub fn undo(connection: &Connection, profile: &str, op: &Op) -> Result<()> {
    crate::db::begin_immediate(connection)?;
    let (id,kind,snapshot,expected)=connection.query_row("SELECT id,kind,snapshot,expected FROM organization_history WHERE profile_id=? ORDER BY sequence DESC LIMIT 1",[profile],|r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?))).optional()?.ok_or_else(|| Error::invalid("This profile has no organization operation to undo."))?;
    let current = entries(connection, profile)?;
    if encoding::digest(&json!(current), true, true) != expected {
        return Err(Error::invalid(
            "Profile entries changed after this operation. Undo is blocked to preserve later installs/imports/edits.",
        ));
    }
    let saved = encoding::parse_json(&snapshot)?;
    let saved = saved
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid organization snapshot."))?;
    for row in saved {
        let metadata = connection
            .query_row(
                "SELECT source,kind FROM mods WHERE id=?",
                [row["mod_id"].as_str().unwrap_or("")],
                |r| Ok(json!({"source":r.get::<_,String>(0)?,"kind":r.get::<_,String>(1)?})),
            )
            .optional()?
            .ok_or_else(|| {
                Error::invalid("A mod needed by this undo is unavailable. Restore its content first.")
            })?;
        if let Some(removed) = row.get("removed_metadata") {
            if removed != &metadata {
                return Err(Error::invalid(
                    "Removed reference source or ownership changed. Undo is blocked to preserve the new target.",
                ));
            }
        }
    }
    op.check()?;
    connection.execute("DELETE FROM entries WHERE profile_id=?", [profile])?;
    for row in saved {
        connection.execute(
            "INSERT INTO entries VALUES (?,?,?,?,?)",
            params![
                profile,
                row["mod_id"].as_str(),
                row["priority"].as_i64(),
                row["enabled"].as_i64(),
                row["group_name"].as_str()
            ],
        )?;
        if kind == "reference-removal"
            && !current
                .iter()
                .any(|r| row["mod_id"] == r["mod_id"])
        {
            connection.execute(
                "DELETE FROM reference_exclusions WHERE profile_id=? AND mod_id=?",
                params![profile, row["mod_id"].as_str()],
            )?;
        }
    }
    connection.execute("DELETE FROM organization_history WHERE id=?", [id])?;
    sync_plugins(connection, profile, &current)?;
    op.check()
}

/// Applies `toggle_plugins` to the profile and to the launch targets that keep their own plugin
/// files. `before` is the entry list prior to the change.
pub fn sync_plugins(connection: &Connection, profile: &str, before: &[Value]) -> Result<()> {
    let toggled: Vec<(String, bool)> = entries(connection, profile)?
        .iter()
        .filter_map(|r| {
            let id = r["mod_id"].as_str()?;
            let now = r["enabled"].as_i64() == Some(1);
            let was = before.iter().find(|b| b["mod_id"] == id).map(|b| b["enabled"].as_i64() == Some(1));
            (was != Some(now)).then(|| (id.to_string(), now))
        })
        .collect();
    if toggled.is_empty() {
        return Ok(());
    }
    let mut sources = Vec::new();
    for (id, now) in &toggled {
        let source: String = connection
            .query_row("SELECT source FROM mods WHERE id=? AND kind!='separator'", [id], |r| r.get(0))
            .optional()?
            .unwrap_or_default();
        sources.push((source, *now));
    }
    let stored: String = connection.query_row("SELECT files FROM profiles WHERE id=?", [profile], |r| r.get(0))?;
    let mut files = encoding::parse_json(&stored)?;
    toggle_plugins(&mut files, &sources)?;
    connection.execute("UPDATE profiles SET files=? WHERE id=?", params![files.to_string(), profile])?;
    crate::target_sources::follow_profile(connection, profile, &toggled)
}

/// MO2 parity: a mod turned on activates its root plugins (new ones join the load order, known
/// ones keep their slot); a mod turned off drops its plugins from the active list but keeps
/// their load-order slot. `toggled` holds each switched mod's folder and new state. A changed list
/// drops its saved review: launch refuses a list that differs from it, and the Plugins pane saves
/// a new one only while it is on screen.
pub fn toggle_plugins(files: &mut Value, toggled: &[(String, bool)]) -> Result<()> {
    use crate::plugin_state::{domain_game, lines, plugin_name, snapshot};
    use crate::text::fold;
    let Some(game) = domain_game(&crate::nexus::game_domain(files["_modbox_game"].as_str().unwrap_or(""))) else {
        return Ok(());
    };
    let modern = !["fo3", "fnv", "skyrim"].contains(&game);
    let mut order: Vec<String> = lines(&snapshot(files, "loadorder.txt"), false)?.into_iter().map(|v| v.0).collect();
    let mut state: Vec<(String, bool)> = lines(&snapshot(files, "plugins.txt"), modern)?;
    if order.is_empty() {
        order = state.iter().map(|v| v.0.clone()).collect();
    }
    for (source, now) in toggled {
        let Ok(dir) = std::fs::read_dir(source) else { continue };
        let mut names: Vec<(String, std::path::PathBuf)> = dir
            .flatten()
            .filter(|e| e.path().is_file())
            .filter_map(|e| Some((plugin_name(&e.file_name().to_string_lossy()).ok()?, e.path())))
            .collect();
        names.sort_by_key(|v| fold(&v.0));
        for (name, path) in names {
            let in_order = order.iter().any(|v| fold(v) == fold(&name));
            // An inactive line must not survive a turn-on: the Plugins pane auto-save writes one for every hidden plugin.
            state.retain(|v| fold(&v.0) != fold(&name));
            if !now {
                continue;
            }
            if !in_order {
                let by_extension = [".esm", ".esl"].iter().any(|s| fold(&name).ends_with(s));
                let master = by_extension
                    || crate::plugin_inventory::metadata(&path, game, &Op::none()).is_ok_and(|(h, _)| h["flags"]["esm"] == true);
                let at = if master {
                    order.iter().rposition(|v| [".esm", ".esl"].iter().any(|s| fold(v).ends_with(s))).map_or(0, |i| i + 1)
                } else {
                    order.len()
                };
                order.insert(at, name.clone());
            }
            state.push((name, true));
        }
    }
    let plugins = order
        .iter()
        .filter_map(|n| state.iter().find(|v| fold(&v.0) == fold(n)).map(|v| (n, v.1)))
        .filter(|(_, active)| modern || *active)
        .map(|(n, active)| format!("{}{n}\n", if modern && active { "*" } else { "" }))
        .collect::<String>();
    let loadorder = order.iter().map(|n| format!("{n}\n")).collect::<String>();
    for (name, body) in [("plugins.txt", plugins), ("loadorder.txt", loadorder)] {
        let key = files.as_object().and_then(|o| o.keys().find(|k| fold(k) == name).cloned()).unwrap_or(name.into());
        if files[&key] != body
            && let Some(fields) = files.as_object_mut()
        {
            fields.remove("_modbox_plugin_validation");
        }
        files[key] = json!(body);
    }
    Ok(())
}

fn groups(rows: &[Value]) -> BTreeSet<String> {
    let mut result = BTreeSet::new();
    for row in rows {
        let parts: Vec<_> = row["group_name"].as_str().unwrap_or("").split('/').collect();
        for length in 1..=parts.len() {
            let value = parts[..length].join("/");
            if !value.is_empty() {
                result.insert(value);
            }
        }
    }
    result
}

/// Returns the number of entries in the group (including descendants) and the profile digest.
pub fn group_review(
    connection: &Connection,
    profile: &str,
    original: &str,
    op: &Op,
) -> Result<(usize, String)> {
    let rows = entries(connection, profile)?;
    if !groups(&rows).contains(original) {
        return Err(Error::invalid("Choose an existing local organization group."));
    }
    op.check()?;
    Ok((
        rows.iter()
            .filter(|row| {
                let value = row["group_name"].as_str().unwrap();
                value == original || value.starts_with(&format!("{original}/"))
            })
            .count(),
        encoding::digest(&json!(rows), true, true),
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn group_apply(
    connection: &Connection,
    profile: &str,
    original: &str,
    replacement: &str,
    expected: &str,
    library_id: &str,
    reviewed_library_id: &str,
    op: &Op,
) -> Result<()> {
    if replacement.chars().count() > 200 {
        return Err(Error::invalid("Use a group path of at most 200 characters."));
    }
    let replacement = relative_path(replacement.trim(), false)?;
    if library_id != reviewed_library_id {
        return Err(Error::invalid("Library changed; review the group again."));
    }
    crate::db::begin_immediate(connection)?;
    let before = entries(connection, profile)?;
    if encoding::digest(&json!(before), true, true) != expected {
        return Err(Error::invalid("Profile entries changed; review this group again."));
    }
    let all = groups(&before);
    let included = |value: &str| value == original || value.starts_with(&format!("{original}/"));
    let mapping: BTreeMap<_, _> = all
        .iter()
        .filter(|v| included(v))
        .map(|v| (v.clone(), format!("{replacement}{}", &v[original.len()..])))
        .collect();
    if mapping.is_empty() {
        return Err(Error::invalid("The reviewed group no longer exists."));
    }
    let remaining: BTreeSet<String> = all
        .iter()
        .filter(|v| !included(v))
        .map(|v| v.case_fold().collect())
        .collect();
    let new_names: BTreeSet<String> = mapping.values().map(|v| v.case_fold().collect()).collect();
    if !remaining.is_disjoint(&new_names) || new_names.len() != mapping.len() {
        return Err(Error::invalid(
            "Renamed hierarchy would collide with another group. Choose a distinct path.",
        ));
    }
    if mapping.values().any(|v| v.chars().count() > 200) {
        return Err(Error::invalid(
            "A renamed descendant path would exceed 200 characters.",
        ));
    }
    op.check()?;
    for row in &before {
        if let Some(replacement) = mapping.get(row["group_name"].as_str().unwrap()) {
            connection.execute(
                "UPDATE entries SET group_name=? WHERE profile_id=? AND mod_id=?",
                params![replacement, profile, row["mod_id"].as_str().unwrap()],
            )?;
        }
    }
    history(connection, profile, &before, "group-rename")?;
    op.hit("organization")?;
    op.check()
}
