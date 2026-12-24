//! `.env` import/export for the setup flow.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::game_profiles::PROFILES;
use crate::paths::AppPaths;
use crate::settings::ToolkitSettings;

/// `(game id, root key, extracted key)`; the order is the export order.
pub const ENV_KEY_MAP: [(&str, &str, &str); 6] = [
    ("fo4", "FO4_DIR", "FO4_EXTRACTED_DIR"),
    ("skyrimse", "SKYRIMSE_DIR", "SKYRIMSE_EXTRACTED_DIR"),
    ("starfield", "STARFIELD_DIR", "STARFIELD_EXTRACTED_DIR"),
    ("fo76", "FO76_DIR", "FO76_EXTRACTED_DIR"),
    ("fo3", "FO3_DIR", "FO3_EXTRACTED_DIR"),
    ("fnv", "FONV_DIR", "FONV_EXTRACTED_DIR"),
];

pub fn default_env_path() -> PathBuf {
    AppPaths::discover().app_root().join(".env")
}

/// Python `str.splitlines()`.
fn split_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if !matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            continue;
        }
        lines.push(&text[start..i]);
        start = i + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|&(_, next)| next == '\n') {
            chars.next();
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn assignment(line: &str) -> Option<(&str, &str)> {
    let stripped = line.trim();
    if stripped.is_empty() || stripped.starts_with('#') {
        return None;
    }
    stripped.split_once('=')
}

/// Key/value pairs in file order; a later duplicate overwrites the earlier value. A missing file is empty.
pub fn parse_env_file(path: &Path) -> io::Result<Vec<(String, String)>> {
    if !source_vfs::is_file(&path) {
        return Ok(Vec::new());
    }
    let mut result: Vec<(String, String)> = Vec::new();
    for line in split_lines(&source_vfs::read_to_string(path)?) {
        let Some((key, value)) = assignment(line) else { continue };
        let value = value.trim();
        let quoted = |q: char| value.len() >= 2 && value.starts_with(q) && value.ends_with(q);
        let value = if quoted('"') || quoted('\'') { &value[1..value.len() - 1] } else { value };
        match result.iter_mut().find(|(k, _)| k == key.trim()) {
            Some(slot) => slot.1 = value.to_string(),
            None => result.push((key.trim().to_string(), value.to_string())),
        }
    }
    Ok(result)
}

pub fn env_value<'a>(values: &'a [(String, String)], key: &str) -> Option<&'a str> {
    values.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn format_env_line(key: &str, value: &str) -> String {
    format!("{key}=\"{}\"", value.replace('"', "\\\""))
}

/// Existing `KEY=...` lines are rewritten in place (every duplicate), other lines are kept,
/// missing keys are appended in `updates` order. The file ends in one newline; like Python's
/// text-mode `write_text`, newlines are `\r\n` on Windows.
pub fn update_env_file(updates: &[(String, String)], path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing = if source_vfs::exists(&path) { source_vfs::read_to_string(path)? } else { String::new() };
    let mut written: Vec<&str> = Vec::new();
    let mut output: Vec<String> = Vec::new();
    for line in split_lines(&existing) {
        if let Some((key, _)) = assignment(line)
            && let Some((key, value)) = updates.iter().find(|(k, _)| k == key.trim())
        {
            output.push(format_env_line(key, value));
            written.push(key);
            continue;
        }
        output.push(line.to_string());
    }
    for (key, value) in updates {
        if !written.contains(&key.as_str()) {
            output.push(format_env_line(key, value));
        }
    }
    let mut text = output.join("\n").trim_end().to_string();
    text.push('\n');
    if cfg!(windows) {
        text = text.replace('\n', "\r\n");
    }
    fs::write(path, text)
}

pub fn settings_to_env_updates(settings: &ToolkitSettings) -> Vec<(String, String)> {
    let text = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or_default().to_string();
    let mut updates = Vec::new();
    for (game, root_key, extracted_key) in ENV_KEY_MAP {
        let paths = settings.get_game_paths(game);
        updates.push((root_key.to_string(), text(paths.get("root_dir"))));
        updates.push((extracted_key.to_string(), text(paths.get("extracted_dir"))));
    }
    for profile in PROFILES.iter().filter(|p| p.unreal_content_subpath.is_some()) {
        let paths = settings.get_game_paths(profile.id);
        let stem = profile.env_var_name.strip_suffix("_EXTRACTED_DIR").unwrap_or(profile.env_var_name);
        for (field, suffix) in [("root_dir", "DIR"), ("extracted_dir", "EXTRACTED_DIR"), ("usmap_path", "USMAP")] {
            let value = text(paths.get(field));
            if !value.is_empty() { updates.push((format!("{stem}_{suffix}"), value)); }
        }
    }
    updates.push(("DEFAULT_GAME".into(), settings.get_active_game().to_string()));
    updates.push(("MOD_PREFIX".into(), settings.mod_prefix.clone()));
    updates.push(("ADDON_NODE_INDEX_START".into(), settings.addon_node_index_start.to_string()));
    updates.push(("CONVERSION_ADDON_NODE_INDEX_START".into(), settings.conversion_addon_node_index_start.to_string()));
    updates.push(("GITEA_URL".into(), text(settings.gitea.get("url"))));
    updates.push(("GITEA_USER".into(), text(settings.gitea.get("username"))));
    updates.push(("GITEA_TOKEN".into(), text(settings.gitea.get("token"))));
    let orgs = settings.gitea.get("orgs").and_then(Value::as_object);
    for profile in PROFILES.iter().filter(|p| p.unreal_content_subpath.is_none()
        || orgs.and_then(|o| o.get(p.id)).and_then(Value::as_str).is_some_and(|s| !s.is_empty())) {
        updates.push((format!("GITEA_ORG_{}", profile.id.to_uppercase()), text(orgs.and_then(|o| o.get(profile.id)))));
    }
    updates
}

pub fn export_settings_to_env(settings: &ToolkitSettings, path: &Path) -> io::Result<()> {
    update_env_file(&settings_to_env_updates(settings), path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exports_configured_unreal_install_and_mapping() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = settings(dir.path());
        settings.paths.insert("oblivionremastered".into(), json!({
            "root_dir":"C:/Games/Oblivion Remastered", "extracted_dir":"D:/Extracted/Remaster", "usmap_path":"D:/Mappings/game.usmap"
        }));
        let updates = settings_to_env_updates(&settings);
        assert_eq!(env_value(&updates, "OBLIVION_REMASTERED_DIR"), Some("C:/Games/Oblivion Remastered"));
        assert_eq!(env_value(&updates, "OBLIVION_REMASTERED_USMAP"), Some("D:/Mappings/game.usmap"));
    }

    const TAIL: &str = "FO4_EXTRACTED_DIR=\"\"\nSKYRIMSE_DIR=\"\"\nSKYRIMSE_EXTRACTED_DIR=\"\"\nSTARFIELD_DIR=\"\"\nSTARFIELD_EXTRACTED_DIR=\"\"\nFO76_DIR=\"\"\nFO76_EXTRACTED_DIR=\"\"\nFO3_DIR=\"\"\nFO3_EXTRACTED_DIR=\"\"\nFONV_DIR=\"D:\u{7}\\\"b\"\nFONV_EXTRACTED_DIR=\"E:/x\"\n";
    const GITEA: &str = "ADDON_NODE_INDEX_START=\"21000\"\nCONVERSION_ADDON_NODE_INDEX_START=\"31000\"\nGITEA_URL=\"https://g.x\"\nGITEA_USER=\"u\"\nGITEA_TOKEN=\"t\\\"k\"\nGITEA_ORG_FO4=\"acme org\"\nGITEA_ORG_SKYRIMSE=\"\"\nGITEA_ORG_FO76=\"\"\nGITEA_ORG_STARFIELD=\"\"\nGITEA_ORG_OBLIVION=\"\"\nGITEA_ORG_FO3=\"\"\nGITEA_ORG_FNV=\"\"\n";
    const INPUT: &[u8] = b"# keep me\r\nFOO=bar baz\r\nFO4_DIR=\"old\"\nDEFAULT_GAME=skyrimse\n\nFO4_DIR=dup\n  MOD_PREFIX = x  \n# tail\n\n\n";

    fn settings(dir: &Path) -> ToolkitSettings {
        let mut s = ToolkitSettings::from_path(dir.join("v.json"), dir.join("e.json"));
        s.mod_prefix = "B21".into();
        for (game, field, value) in [
            ("fo4", "root_dir", "C:\\Games\\Fallout 4"),
            ("fnv", "root_dir", "D:\u{7}\"b"),
            ("fnv", "extracted_dir", "E:/x"),
        ] {
            s.paths.get_mut(game).unwrap().as_object_mut().unwrap().insert(field.into(), json!(value));
        }
        s.gitea.insert("url".into(), json!("https://g.x"));
        s.gitea.insert("username".into(), json!("u"));
        s.gitea.insert("token".into(), json!("t\"k"));
        s.gitea.insert("orgs".into(), json!({"fo4": "acme org"}));
        s
    }

    fn native_newlines(text: &str) -> String {
        if cfg!(windows) { text.replace('\n', "\r\n") } else { text.to_string() }
    }

    #[test]
    fn export_matches_baseline_bytes_for_merge_and_fresh_file() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(dir.path());
        let merged = dir.path().join("in1.env");
        fs::write(&merged, INPUT).unwrap();
        export_settings_to_env(&s, &merged).unwrap();
        let fresh = dir.path().join("sub").join("new.env");
        export_settings_to_env(&s, &fresh).unwrap();

        let expected_merged = format!(
            "# keep me\nFOO=bar baz\nFO4_DIR=\"C:\\Games\\Fallout 4\"\nDEFAULT_GAME=\"fo4\"\n\nFO4_DIR=\"C:\\Games\\Fallout 4\"\nMOD_PREFIX=\"B21\"\n# tail\n\n\n{TAIL}{GITEA}"
        );
        let expected_fresh = format!(
            "FO4_DIR=\"C:\\Games\\Fallout 4\"\n{TAIL}DEFAULT_GAME=\"fo4\"\nMOD_PREFIX=\"B21\"\n{GITEA}"
        );
        assert_eq!(source_vfs::read_to_string(&merged).unwrap(), native_newlines(&expected_merged));
        assert_eq!(source_vfs::read_to_string(&fresh).unwrap(), native_newlines(&expected_fresh));
    }

    #[test]
    fn parse_unquotes_and_skips_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        fs::write(&path, "# c\nA=\"x y\"\nB='z'\nbad line\nA = last \nC=\"\"\n").unwrap();
        let values = parse_env_file(&path).unwrap();
        assert_eq!(env_value(&values, "A"), Some("last"));
        assert_eq!(env_value(&values, "B"), Some("z"));
        assert_eq!(env_value(&values, "C"), Some(""));
        assert!(parse_env_file(&dir.path().join("none")).unwrap().is_empty());
    }
}
