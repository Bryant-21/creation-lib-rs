//! Launch-time INI overrides (`FILE:SECTION:KEY=VALUE`), applied only to owned runtime copies,
//! never to the profile, the MO2 instance, the game folder or the user's Documents.

use super::session_name;
use crate::error::{Error, Result};
use crate::executables::file_signature;
use crate::fs::{reject_links, relative_path};
use crate::library_runtime::Library;
use crate::profile_state::{local_settings, read_text, runtime_ini};
use crate::runtime::{MappedFile, RuntimePlan};
use crate::text::fold;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

pub const AGENT_DEFAULTS: [&str; 7] = [
    "Fallout4Custom.ini:General:bAlwaysActive=1",
    "Fallout4Custom.ini:Controls:bBackgroundMouse=1",
    "Fallout4Prefs.ini:Display:bFull Screen=0",
    "Fallout4Prefs.ini:Display:iSize W=1920",
    "Fallout4Prefs.ini:Display:iSize H=1080",
    "F4SE/Plugins/HighFPSPhysicsFix.ini:Window:LockCursor=false",
    // read after the main INI when present
    "F4SE/Plugins/HighFPSPhysicsFix_custom.ini:Window:LockCursor=false",
];

const LIMIT: u64 = 2 * 1024 * 1024;

fn game_ini(name: &str) -> Option<&'static str> {
    match fold(name).as_str() {
        "fallout4.ini" => Some("Fallout4.ini"),
        "fallout4prefs.ini" => Some("Fallout4Prefs.ini"),
        "fallout4custom.ini" => Some("Fallout4Custom.ini"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IniOverride {
    pub file: String,
    pub section: String,
    pub key: String,
    pub value: String,
    /// `game` for the three Documents INIs, `data` for a path relative to Data.
    pub scope: &'static str,
}

pub fn parse_override(spec: &str) -> Result<IniOverride> {
    let shape = || Error::invalid(format!("INI override must be FILE:SECTION:KEY=VALUE: {}", super::py_repr(spec)));
    let parts: Vec<_> = spec.splitn(3, ':').collect();
    let [file, section, assignment] = parts[..] else { return Err(shape()) };
    let (key, value) = assignment.split_once('=').ok_or_else(shape)?;
    let (key, value, section) = (key.trim(), value.trim(), section.trim());
    if section.is_empty()
        || key.is_empty()
        || section.contains(['[', ']'])
        || [section, key, value].iter().any(|s| s.contains(['\r', '\n', '\0']))
    {
        return Err(Error::invalid(format!(
            "INI override needs a section and key without control characters: {}",
            super::py_repr(spec)
        )));
    }
    if fold(key) == "slocalsavepath" || fold(key).starts_with("stestfile") {
        return Err(Error::invalid(
            "Save isolation and plugin activation keys cannot be overridden at launch.",
        ));
    }
    let name = relative_path(file.trim(), false)?;
    if !fold(&name).ends_with(".ini") {
        return Err(Error::invalid(format!("Only INI files can be overridden: {name}")));
    }
    let known = game_ini(&name);
    Ok(IniOverride {
        file: known.map_or(name, str::to_owned),
        section: section.to_owned(),
        key: key.to_owned(),
        value: value.to_owned(),
        scope: if known.is_some() { "game" } else { "data" },
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub values: Vec<(String, String)>,
}

fn split_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let mut end = at + c.len_utf8();
        match c {
            '\r' => {
                if let Some(&(next, '\n')) = chars.peek() {
                    chars.next();
                    end = next + 1;
                }
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}' => {}
            _ => continue,
        }
        lines.push(&text[start..end]);
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn flush(
    output: &mut String,
    done: &mut HashSet<(String, String)>,
    current: &str,
    sections: &[Section],
    newline: &str,
) {
    if let Some(section) = sections.iter().find(|s| fold(&s.name) == current) {
        for (key, value) in &section.values {
            if done.insert((current.into(), fold(key))) {
                output.push_str(&format!("{key}={value}{newline}"));
            }
        }
    }
}

/// Replaces every duplicate of each wanted key in place, adds the missing keys at the end of
/// their section and appends the missing sections. Keeps the file's line endings and comments.
pub fn set_ini_values(text: &str, sections: &[Section]) -> String {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut done = HashSet::new();
    let mut output = String::new();
    let mut current = String::new();
    for line in split_lines(text) {
        let mut line = line.to_owned();
        if !line.ends_with(['\n', '\r']) {
            line.push_str(newline);
        }
        let stripped = line.trim();
        if stripped.starts_with('[') && stripped.ends_with(']') {
            flush(&mut output, &mut done, &current, sections, newline);
            current = fold(stripped[1..stripped.len() - 1].trim());
        } else if !stripped.starts_with([';', '#'])
            && let Some((key, _)) = stripped.split_once('=')
            && let Some(section) = sections.iter().find(|s| fold(&s.name) == current)
        {
            let key = key.trim();
            if let Some((_, value)) = section.values.iter().find(|(k, _)| fold(k) == fold(key)) {
                output.push_str(&format!("{key}={value}{newline}"));
                done.insert((current.clone(), fold(key)));
                continue;
            }
        }
        output.push_str(&line);
    }
    flush(&mut output, &mut done, &current, sections, newline);
    for section in sections {
        let folded = fold(&section.name);
        if section.values.iter().any(|(k, _)| !done.contains(&(folded.clone(), fold(k)))) {
            output.push_str(&format!("[{}]{newline}", section.name));
            for (key, value) in &section.values {
                output.push_str(&format!("{key}={value}{newline}"));
            }
        }
    }
    output
}

/// Overrides grouped by folded file name, then folded section name.
struct Group {
    name: String,
    sections: Vec<Section>,
}

fn group(specs: &[IniOverride]) -> Vec<(String, Group)> {
    let mut grouped: Vec<(String, Group)> = Vec::new();
    for spec in specs {
        let key = fold(&spec.file);
        let at = match grouped.iter().position(|(k, _)| *k == key) {
            Some(at) => at,
            None => {
                grouped.push((key, Group { name: spec.file.clone(), sections: vec![] }));
                grouped.len() - 1
            }
        };
        let sections = &mut grouped[at].1.sections;
        let section = match sections.iter().position(|s| fold(&s.name) == fold(&spec.section)) {
            Some(at) => &mut sections[at],
            None => {
                sections.push(Section { name: spec.section.clone(), values: vec![] });
                sections.last_mut().expect("just pushed")
            }
        };
        match section.values.iter_mut().find(|(k, _)| *k == spec.key) {
            Some(slot) => slot.1 = spec.value.clone(),
            None => section.values.push((spec.key.clone(), spec.value.clone())),
        }
    }
    grouped
}

#[derive(Debug, Clone)]
pub struct LaunchSettings {
    pub plan: RuntimePlan,
    /// Canonical game INI name to `global`, `profile` or `minimal`.
    pub ini_sources: BTreeMap<String, &'static str>,
    pub overrides: Vec<IniOverride>,
    pub skipped: Vec<Value>,
}

/// Rewrites the plan's INI snapshots and mapped files with `specs`. `ini_source` picks the base text:
/// the Documents INIs (`global`), the profile's own (`profile`) or MO2's `LocalSettings` (`auto`).
/// Output goes under the session's `launch-overrides`.
pub fn apply_launch_settings(
    library: &Library,
    plan: &RuntimePlan,
    profile_files: &Value,
    specs: &[IniOverride],
    ini_source: &str,
) -> Result<LaunchSettings> {
    if !["auto", "profile", "global"].contains(&ini_source) {
        return Err(Error::invalid("INI source must be auto, profile or global."));
    }
    let grouped = group(specs);
    let use_global = ini_source == "global" || ini_source == "auto" && !local_settings(profile_files)?;
    let namespace = if plan.isolate_documents {
        plan.save_subpath.strip_prefix("__ModBox21Saves_").unwrap_or(&plan.save_subpath)
    } else {
        ""
    };
    let mut minimal: BTreeMap<String, String> =
        plan.minimal_ini.iter().map(|name| (fold(name), name.clone())).collect();
    let mut snapshots = Vec::new();
    let mut sources = BTreeMap::new();
    for (name, text, kind) in &plan.snapshots {
        let mut text = text.clone();
        let folded = fold(name);
        if kind == "ini" {
            let mut source = if minimal.contains_key(&folded) { "minimal" } else { "profile" };
            let canonical = game_ini(name).ok_or_else(|| Error::invalid("Unknown game INI snapshot."))?;
            let physical = PathBuf::from(&plan.ini_target).join(canonical);
            reject_links(&physical)?;
            if use_global && physical.is_file() {
                text = runtime_ini(name, &read_text(&physical, LIMIT)?, namespace)?;
                source = "global";
                minimal.remove(&folded);
            } else if plan.main_inis
                && let Some(own) = profile_files
                    .as_object()
                    .into_iter()
                    .flatten()
                    .find(|(key, _)| fold(key) == folded)
                    .and_then(|(_, v)| v.as_str())
            {
                // A main-INI plan snapshots the Documents INIs; `profile` asks for the profile's own.
                text = runtime_ini(name, own, namespace)?;
            }
            if let Some((_, group)) = grouped.iter().find(|(k, _)| *k == folded) {
                text = set_ini_values(&text, &group.sections);
            }
            sources.insert(canonical.to_owned(), source);
        }
        snapshots.push((name.clone(), text, kind.clone()));
    }
    let mut files = plan.files.clone();
    let session = library
        .root()
        .join("runtime")
        .join("sessions")
        .join(session_name(&plan.session_id)?);
    let (mut skipped, mut skipped_names) = (Vec::new(), HashSet::new());
    for (folded, group) in &grouped {
        if game_ini(folded).is_some() {
            continue;
        }
        let name = &group.name;
        let position = files.iter().position(|(file, _, _)| fold(file) == *folded);
        let base = match position {
            Some(at) => PathBuf::from(&files[at].1),
            None => PathBuf::from(&plan.game_root).join("Data").join(name),
        };
        reject_links(&base)?;
        if !base.is_file() {
            skipped.push(json!({
                "file": name,
                "reason": "not present in mods or game Data (paths are relative to Data)",
            }));
            skipped_names.insert(folded.clone());
            continue;
        }
        let shadow = library
            .root()
            .join("runtime")
            .join("profiles")
            .join(relative_path(&plan.launch.profile_id, false)?)
            .join("overwrite")
            .join(name);
        reject_links(&shadow)?;
        if shadow.exists() {
            return Err(Error::invalid(format!(
                "{name} exists in this profile's owned overwrite and would shadow the launch override. Move or edit it there first."
            )));
        }
        let target = session.join("launch-overrides").join(name);
        reject_links(&target)?;
        std::fs::create_dir_all(target.parent().expect("a joined path has a parent"))?;
        let temporary = target.with_file_name(format!(
            "{}.new",
            target.file_name().expect("a joined path has a name").to_string_lossy()
        ));
        reject_links(&temporary)?;
        std::fs::write(&temporary, set_ini_values(&read_text(&base, LIMIT)?, &group.sections))?;
        std::fs::rename(&temporary, &target)?;
        let entry: MappedFile = (
            position.map_or_else(|| name.clone(), |at| files[at].0.clone()),
            target.to_string_lossy().into_owned(),
            file_signature(&target)?,
        );
        match position {
            Some(at) => files[at] = entry,
            None => files.push(entry),
        }
    }
    let overrides = specs
        .iter()
        .filter(|spec| spec.scope == "game" || !skipped_names.contains(&fold(&spec.file)))
        .cloned()
        .collect();
    let mut updated = plan.clone();
    updated.minimal_ini =
        plan.minimal_ini.iter().filter(|name| minimal.contains_key(&fold(name))).cloned().collect();
    updated.snapshots = snapshots;
    updated.files = files;
    // Overridden or profile INIs only reach the game when mapped over the Documents ones.
    updated.main_inis = plan.main_inis && use_global && !grouped.iter().any(|(k, _)| game_ini(k).is_some());
    Ok(LaunchSettings { plan: updated, ini_sources: sources, overrides, skipped })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_keep_their_endings() {
        assert_eq!(split_lines("a\r\nb\rc\nd"), ["a\r\n", "b\r", "c\n", "d"]);
        assert!(split_lines("").is_empty());
    }
}
