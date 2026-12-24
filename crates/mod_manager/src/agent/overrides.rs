//! Launch-scoped mod and plugin overrides: an edited copy of the profile snapshot that only the
//! launch reads. Nothing here writes to the library, the profile or an MO2 instance.

use super::launch::LaunchOptions;
use crate::error::{Error, Result};
use crate::fs::{FileTree, relative_path};
use crate::library::{ModRow, ProfileSnapshot};
use crate::plugin_state::lines;
use crate::runtime::RuntimePlan;
use crate::text::fold;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// `(name, enabled)` per entry of an MO2 `modlist.txt` or a plain list, first line = highest
/// priority. `+`/`-` set the state, `*` (unmanaged) entries, separators and `#` lines are skipped.
pub fn parse_modlist(text: &str) -> Vec<(String, bool)> {
    let mut entries = Vec::new();
    for raw in text.lines() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') || line.starts_with('*') {
            continue;
        }
        let (name, enabled) = match line.as_bytes()[0] {
            b'+' => (&line[1..], true),
            b'-' => (&line[1..], false),
            _ => (line, true),
        };
        let name = name.trim();
        if !name.is_empty() && !fold(name).ends_with("_separator") {
            entries.push((name.to_owned(), enabled));
        }
    }
    entries
}

fn read(path: &Path, flag: &str) -> Result<String> {
    std::fs::read_to_string(path).map_err(|e| Error::invalid(format!("Cannot read {flag} {}: {e}", path.display())))
}

fn missing(kind: &str, names: &[String], allow: bool) -> Result<()> {
    if names.is_empty() || allow {
        return Ok(());
    }
    Err(Error::invalid(format!(
        "Unknown {kind} for this launch: {}. Pass --allow-missing to skip them.",
        names.join(", ")
    )))
}

pub fn has_overrides(options: &LaunchOptions) -> bool {
    options.mods.is_some()
        || options.plugins.is_some()
        || !options.add_mods.is_empty()
        || !options.enable.is_empty()
        || !options.disable.is_empty()
}

/// The stored snapshot with the launch's overrides applied; `overwrite` is the profile's
/// runtime overwrite folder, searched for plugins like the game's Data folder.
pub fn apply(mut snapshot: ProfileSnapshot, options: &LaunchOptions, overwrite: &Path) -> Result<ProfileSnapshot> {
    let mut unknown = Vec::new();
    let position = |rows: &[ModRow], name: &str| rows.iter().position(|r| r.kind != "separator" && fold(&r.name) == fold(name));
    if let Some(path) = &options.mods {
        let mut rest = std::mem::take(&mut snapshot.rows);
        let mut listed = Vec::new();
        for (name, enabled) in parse_modlist(&read(path, "--mods")?) {
            match position(&rest, &name) {
                Some(at) => {
                    let mut row = rest.remove(at);
                    row.enabled = enabled;
                    listed.push(row);
                }
                None => unknown.push(name),
            }
        }
        listed.reverse();
        for row in &mut rest {
            row.enabled = false;
        }
        rest.extend(listed);
        snapshot.rows = rest;
    }
    for (names, enabled) in [(&options.enable, true), (&options.disable, false)] {
        for name in names {
            match position(&snapshot.rows, name) {
                Some(at) => snapshot.rows[at].enabled = enabled,
                None => unknown.push(name.clone()),
            }
        }
    }
    missing("mods", &unknown, options.allow_missing)?;
    for (index, folder) in options.add_mods.iter().enumerate() {
        let source = std::path::absolute(folder)?;
        if !source.is_dir() {
            return Err(Error::invalid(format!("--add-mod {} is not a folder.", folder.display())));
        }
        let name = source.file_name().unwrap_or_default().to_string_lossy().into_owned();
        snapshot.rows.push(ModRow {
            id: format!("launch-add-mod-{index}"),
            name,
            source: source.to_string_lossy().into_owned(),
            kind: "referenced".into(),
            version: String::new(),
            category: String::new(),
            notes: String::new(),
            tags: String::new(),
            priority: 0,
            enabled: true,
            group: String::new(),
            nexus_game: String::new(),
            nexus_mod_id: 0,
            nexus_file_id: 0,
            categories: vec![],
        });
    }
    for (priority, row) in snapshot.rows.iter_mut().enumerate() {
        row.priority = priority as i64;
    }
    if let Some(path) = &options.plugins {
        let text = read(path, "--plugins")?;
        let plugins = lines(&text, true)?;
        let data = Path::new(snapshot.configuration["game"]["gamepath"].as_str().unwrap_or("")).join("Data");
        let mut roots: Vec<&Path> = snapshot.rows.iter().filter(|r| r.enabled).map(|r| Path::new(&r.source)).collect();
        roots.extend([data.as_path(), overwrite]);
        let absent: Vec<String> = plugins
            .iter()
            .filter(|(name, _)| !roots.iter().any(|root| root.join(name).is_file()))
            .map(|(name, _)| name.clone())
            .collect();
        missing("plugins", &absent, options.allow_missing)?;
        let files = snapshot.profile.files.as_object_mut().ok_or_else(|| Error::invalid("Invalid profile files."))?;
        let render = |stars: bool| {
            plugins.iter().map(|(name, on)| format!("{}{name}\n", if stars && *on { "*" } else { "" })).collect::<String>()
        };
        let keys: Vec<String> = files.keys().cloned().collect();
        let key = keys.iter().find(|k| fold(k) == "plugins.txt").cloned().unwrap_or_else(|| "plugins.txt".into());
        files.insert(key, json!(render(true)));
        if let Some(key) = keys.iter().find(|k| fold(k) == "loadorder.txt") {
            files.insert(key.clone(), json!(render(false)));
        }
    }
    Ok(snapshot)
}

fn glob(pattern: &str) -> Result<regex::Regex> {
    let mut expression = String::from("^");
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                expression.push_str(if chars.next_if_eq(&'/').is_some() { "(.*/)?" } else { ".*" });
            }
            '*' => expression.push_str("[^/]*"),
            '?' => expression.push_str("[^/]"),
            _ => expression.push_str(&regex::escape(&c.to_string())),
        }
    }
    expression.push('$');
    regex::Regex::new(&expression).map_err(|e| Error::invalid(format!("Invalid --hide {pattern}: {e}")))
}

/// Removes every mod mapping matching `patterns` (Data-relative paths or `*`/`?`/`**` globs) and
/// records each matching mod or base-game file in `plan.hidden`, which the filespace shows as absent.
pub fn hide(plan: &mut RuntimePlan, patterns: &[String], allow: bool) -> Result<()> {
    let data = Path::new(&plan.game_root).join("Data");
    let (mut hidden, mut unmatched) = (BTreeMap::new(), Vec::new());
    for raw in patterns {
        // Wildcards stand in for one safe character so the Data-relative path checks still apply.
        relative_path(&raw.replace(['*', '?'], "x"), false)?;
        let pattern = raw.replace('\\', "/");
        let matcher = glob(&fold(&pattern))?;
        let mut candidates: Vec<String> = plan.files.iter().map(|(name, _, _)| name.clone()).collect();
        let literal: Vec<&str> = pattern.split('/').take_while(|part| !part.contains(['*', '?'])).collect();
        // Canonical paths carry the on-disk casing, so the report names files as they are.
        let on_disk = |path: &Path| -> Option<String> {
            let (path, data) = (std::fs::canonicalize(path).ok()?, std::fs::canonicalize(&data).ok()?);
            Some(path.strip_prefix(data).ok()?.to_string_lossy().replace('\\', "/"))
        };
        if literal.len() == pattern.split('/').count() {
            if data.join(&pattern).is_file() {
                candidates.extend(on_disk(&data.join(&pattern)));
            }
        } else {
            let folder = data.join(literal.join("/"));
            if folder.is_dir() {
                let prefix = on_disk(&folder).unwrap_or_default();
                for item in FileTree::new(&folder)? {
                    let name = item?.0;
                    candidates.push(if prefix.is_empty() { name } else { format!("{prefix}/{name}") });
                }
            }
        }
        let mut any = false;
        for name in candidates {
            let folded = fold(&name);
            if matcher.is_match(&folded) {
                any = true;
                hidden.entry(folded).or_insert(name);
            }
        }
        if !any {
            unmatched.push(raw.clone());
        }
    }
    missing("hide paths", &unmatched, allow)?;
    plan.files.retain(|(name, _, _)| !hidden.contains_key(&fold(name)));
    plan.hidden = hidden.into_values().collect();
    Ok(())
}

/// Enabled mods, highest priority first (the `modlist.txt` order).
pub fn mod_order(snapshot: &ProfileSnapshot) -> Value {
    let rows = snapshot.rows.iter().rev().filter(|r| r.enabled && r.kind != "separator");
    Value::Array(rows.map(|r| json!({"name": r.name, "source": r.source})).collect())
}
