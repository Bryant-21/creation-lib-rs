//! Shared and per-variant toolkit settings (`shared_settings.json` + `variants/<id>.json`).
//!
//! Files are written in a fixed format (key order, 2-space indent, ASCII-only
//! escapes, `repr` floats, platform line endings) so they re-save byte-equal. Unknown top-level
//! keys are dropped on save. Scalar settings whose stored JSON type is wrong
//! fall back to their default instead of keeping the foreign value.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::game_profiles;
use crate::path_detector::path_text;
use crate::paths::AppPaths;
use crate::py_json::dumps_indent2;

type Object = Map<String, Value>;

const AVAILABLE_ENGINES: [&str; 2] = ["claude_code", "opencode"];
const GAME_KEYS: [&str; 8] = ["fo4", "fo76", "skyrimse", "starfield", "fo3", "fnv", "oblivionremastered", "folon"];
const LEGACY_KEY_MAP: [(&str, &str); 2] = [("fallout4", "fo4"), ("fallout76", "fo76")];
const INDEX_KEYS: [&str; 7] = ["fo4_data", "scripts", "wiki", "nifs", "behaviors", "swf", "voice_reference"];

fn label_to_engine(label: &str) -> Option<&'static str> {
    match label {
        "Claude Code" => Some("claude_code"),
        "OpenCode" => Some("opencode"),
        _ => None,
    }
}

fn object(value: Value) -> Object {
    match value {
        Value::Object(map) => map,
        _ => Object::new(),
    }
}

fn paths_template() -> Object {
    object(json!({
        "fo4": {"root_dir": "", "extracted_dir": "", "additional_paths": [], "scripts_user_dir": "", "scripts_base_dir": "", "installs": []},
        "fo76": {"root_dir": "", "pts_root_dir": "", "extracted_dir": "", "additional_paths": [], "scripts_user_dir": "", "scripts_base_dir": ""},
        "skyrimse": {"root_dir": "", "extracted_dir": "", "additional_paths": [], "scripts_user_dir": "", "scripts_base_dir": ""},
        "starfield": {"root_dir": "", "extracted_dir": "", "additional_paths": [], "content_resources_zip": "", "scripts_user_dir": "", "scripts_base_dir": ""},
        "fo3": {"root_dir": "", "extracted_dir": "", "additional_paths": [], "scripts_user_dir": "", "scripts_base_dir": ""},
        "fnv": {"root_dir": "", "extracted_dir": "", "additional_paths": [], "scripts_user_dir": "", "scripts_base_dir": ""},
        "oblivionremastered": {"root_dir": "", "extracted_dir": "", "additional_paths": [], "usmap_path": "", "scripts_user_dir": "", "scripts_base_dir": ""},
        // Fallout: London, a separate FO4 install BACUP's London Immigration converts; not a toolkit game
        "folon": {"root_dir": "", "extracted_dir": ""},
        "script_source_paths": [],
    }))
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str()` of a JSON scalar, for fields that are blindly stringified.
fn py_str(value: Option<&Value>) -> String {
    match value {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "None".into(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(other) => other.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fo4Install {
    pub label: String,
    pub root_dir: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fo4InstallChoice {
    pub label: String,
    pub root_dir: String,
    pub primary: bool,
}

/// Where the settings live. Unset locations fall back to the discovered app root.
#[derive(Debug, Clone)]
pub struct SettingsOptions {
    /// Variant file; its sibling `shared_settings.json` is the shared file unless `shared_path` is set.
    pub path: Option<PathBuf>,
    pub shared_path: Option<PathBuf>,
    pub variant_path: Option<PathBuf>,
    pub editor_settings_path: Option<PathBuf>,
    pub variant_id: String,
}

impl Default for SettingsOptions {
    fn default() -> Self {
        Self { path: None, shared_path: None, variant_path: None, editor_settings_path: None, variant_id: "full".into() }
    }
}

#[derive(Debug, Clone)]
pub struct ToolkitSettings {
    pub variant_id: String,
    shared_path: PathBuf,
    variant_path: PathBuf,
    editor_settings_path: PathBuf,

    pub active_workspace: String,
    pub active_game: String,
    pub window_width: i64,
    pub window_height: i64,
    pub setup_complete: bool,
    pub mod_prefix: String,
    pub addon_node_index_start: i64,
    pub conversion_addon_node_index_start: i64,
    pub ai_engines_enabled: Value,
    pub ai_engines_default: Value,
    pub tools: Object,
    pub paths: Object,
    workspaces: Object,
    indexes: Object,
    section_data: Object,
    pub theme: String,
    pub theme_colors: Object,
    pub gitea: Object,
}

fn string_or(data: &Object, key: &str, default: &str) -> String {
    data.get(key).and_then(Value::as_str).unwrap_or(default).to_string()
}

fn int_or(data: &Object, key: &str, default: i64) -> i64 {
    data.get(key).and_then(Value::as_i64).unwrap_or(default)
}

/// A file that is there but not a JSON object is copied to `<name>.bad` first, so the next save cannot lose it.
fn read_json_object(path: &Path) -> Option<Object> {
    let bytes = source_vfs::read(path).ok()?;
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(map)) => Some(map),
        _ => {
            let _ = fs::write(path.with_file_name(format!("{}.bad", path.file_name()?.to_string_lossy())), &bytes);
            None
        }
    }
}

/// Written beside `path` and renamed over it, so a crash mid-write leaves the old file whole.
fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let tmp = path.with_file_name(format!("{}.tmp", path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

impl ToolkitSettings {
    pub fn open(options: SettingsOptions) -> Self {
        let app = AppPaths::discover();
        let shared_path = options.shared_path.unwrap_or_else(|| match &options.path {
            Some(path) => path.with_file_name("shared_settings.json"),
            None => app.shared_settings_path(),
        });
        let variant_path = options.variant_path.unwrap_or_else(|| {
            options.path.clone().unwrap_or_else(|| app.variant_settings_path(&options.variant_id))
        });
        let editor_settings_path = options
            .editor_settings_path
            .unwrap_or_else(|| app.app_root().join("ui").join("editor").join("editor_settings.json"));

        let mut settings = Self {
            variant_id: options.variant_id,
            shared_path,
            variant_path,
            editor_settings_path,
            active_workspace: "nif".into(),
            active_game: "fo4".into(),
            window_width: 1600,
            window_height: 900,
            setup_complete: false,
            mod_prefix: String::new(),
            addon_node_index_start: 21000,
            conversion_addon_node_index_start: 31000,
            ai_engines_enabled: json!(["claude_code"]),
            ai_engines_default: json!("claude_code"),
            tools: Object::new(),
            paths: paths_template(),
            workspaces: Object::new(),
            indexes: INDEX_KEYS.iter().map(|k| ((*k).to_string(), json!(true))).collect(),
            section_data: Object::new(),
            theme: "falloutnv".into(),
            theme_colors: Object::new(),
            gitea: object(json!({"url": "", "username": "", "orgs": {}, "token": ""})),
        };
        settings.load();
        settings
    }

    /// Variant file at `path`, shared file beside it.
    pub fn from_path(path: impl Into<PathBuf>, editor_settings_path: impl Into<PathBuf>) -> Self {
        Self::open(SettingsOptions {
            path: Some(path.into()),
            editor_settings_path: Some(editor_settings_path.into()),
            ..Default::default()
        })
    }

    pub fn shared_path(&self) -> &Path {
        &self.shared_path
    }

    pub fn variant_path(&self) -> &Path {
        &self.variant_path
    }

    fn load(&mut self) {
        if source_vfs::exists(&self.shared_path) {
            self.load_shared_file(&self.shared_path.clone());
        } else if source_vfs::exists(&self.variant_path) {
            self.load_shared_file(&self.variant_path.clone());
        } else {
            self.migrate_paths();
        }
        if source_vfs::exists(&self.variant_path) {
            self.load_variant_file(&self.variant_path.clone());
        }
    }

    fn load_shared_file(&mut self, path: &Path) {
        let Some(data) = read_json_object(path) else { return };

        self.active_game = string_or(&data, "active_game", &self.active_game);
        self.setup_complete = data.get("setup_complete").and_then(Value::as_bool).unwrap_or(self.setup_complete);
        self.mod_prefix = string_or(&data, "mod_prefix", &self.mod_prefix);
        self.addon_node_index_start = int_or(&data, "addon_node_index_start", self.addon_node_index_start);
        self.conversion_addon_node_index_start =
            int_or(&data, "conversion_addon_node_index_start", self.conversion_addon_node_index_start);
        self.theme = string_or(&data, "theme", &self.theme);
        if let Some(Value::Object(colors)) = data.get("theme_colors") {
            self.theme_colors = colors.iter().filter(|(_, v)| v.is_object()).map(|(k, v)| (k.clone(), v.clone())).collect();
        }

        if let Some(stored) = data.get("ai_engines") {
            if let Some(enabled) = stored.get("enabled") {
                self.ai_engines_enabled = enabled.clone();
            }
            if let Some(default) = stored.get("default") {
                self.ai_engines_default = default.clone();
            }
        } else if let Some(engine) = data
            .get("ai_chat")
            .and_then(|chat| chat.get("backend"))
            .and_then(Value::as_str)
            .and_then(label_to_engine)
        {
            self.ai_engines_default = json!(engine);
        }

        if let Some(Value::Object(tools)) = data.get("tools") {
            self.tools.extend(tools.clone());
        }

        if let Some(raw_paths) = data.get("paths") {
            self.load_paths(raw_paths);
        }
        let raw_indexes = data.get("indexes").and_then(Value::as_object);
        self.indexes = INDEX_KEYS
            .iter()
            .map(|key| {
                let enabled = raw_indexes.and_then(|raw| raw.get(*key)).is_none_or(py_truthy);
                ((*key).to_string(), json!(enabled))
            })
            .collect();
        if let Some(Value::Object(gitea)) = data.get("gitea") {
            self.gitea.extend(gitea.clone());
        }
        if let Some(Value::Object(sections)) = data.get("section_data") {
            self.section_data = sections.iter().filter(|(_, v)| v.is_object()).map(|(k, v)| (k.clone(), v.clone())).collect();
        }
    }

    fn load_variant_file(&mut self, path: &Path) {
        let Some(data) = read_json_object(path) else { return };
        self.active_workspace = string_or(&data, "active_workspace", &self.active_workspace);
        self.window_width = int_or(&data, "window_width", self.window_width);
        self.window_height = int_or(&data, "window_height", self.window_height);
        self.workspaces = data.get("workspaces").and_then(Value::as_object).cloned().unwrap_or_default();
    }

    fn load_paths(&mut self, raw: &Value) {
        let Some(raw) = raw.as_object().filter(|map| !map.is_empty()) else { return };
        let mut raw = raw.clone();
        for (old_key, new_key) in LEGACY_KEY_MAP {
            if raw.contains_key(old_key) && !raw.contains_key(new_key) {
                if let Some(moved) = raw.shift_remove(old_key) {
                    raw.insert(new_key.into(), moved);
                }
            } else if let Some(Value::Object(legacy)) = raw.shift_remove(old_key)
                && let Some(Value::Object(target)) = self.paths.get_mut(new_key) {
                    target.extend(legacy);
                }
        }
        for game in GAME_KEYS {
            if let (Some(Value::Object(update)), Some(Value::Object(target))) = (raw.get(game), self.paths.get_mut(game)) {
                target.extend(update.clone());
            }
        }
        if let Some(Value::Array(sources)) = raw.get("script_source_paths") {
            self.paths.insert("script_source_paths".into(), Value::Array(sources.clone()));
        }
    }

    fn migrate_paths(&mut self) {
        let Some(data) = read_json_object(&self.editor_settings_path) else { return };
        if let Some(Value::Array(extra)) = data.get("extra_paths").filter(|v| py_truthy(v))
            && let Some(Value::Object(fo4)) = self.paths.get_mut("fo4") {
                fo4.insert("additional_paths".into(), Value::Array(extra.clone()));
            }
    }

    pub fn indexes(&self) -> Object {
        self.indexes.clone()
    }

    pub fn set_indexes(&mut self, value: &Object) {
        self.indexes = INDEX_KEYS
            .iter()
            .map(|key| ((*key).to_string(), json!(value.get(*key).is_none_or(py_truthy))))
            .collect();
    }

    fn shared_json(&self) -> Value {
        json!({
            "active_game": self.active_game,
            "setup_complete": self.setup_complete,
            "mod_prefix": self.mod_prefix,
            "addon_node_index_start": self.addon_node_index_start,
            "conversion_addon_node_index_start": self.conversion_addon_node_index_start,
            "ai_engines": {
                "available": AVAILABLE_ENGINES,
                "enabled": self.ai_engines_enabled,
                "default": self.ai_engines_default,
            },
            "tools": self.tools,
            "paths": self.paths,
            "theme": self.theme,
            "theme_colors": self.theme_colors,
            "indexes": self.indexes,
            "gitea": self.gitea,
            "section_data": self.section_data,
        })
    }

    fn variant_json(&self) -> Value {
        json!({
            "variant_id": self.variant_id,
            "active_workspace": self.active_workspace,
            "window_width": self.window_width,
            "window_height": self.window_height,
            "workspaces": self.workspaces,
        })
    }

    pub fn save(&self) -> io::Result<()> {
        for path in [&self.shared_path, &self.variant_path] {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
        }
        write_atomic(&self.shared_path, &file_text(&self.shared_json()))?;
        write_atomic(&self.variant_path, &file_text(&self.variant_json()))
    }

    pub fn get_game_paths(&self, game_id: &str) -> Object {
        match self.paths.get(game_id) {
            Some(Value::Object(map)) => map.clone(),
            _ => Object::new(),
        }
    }

    fn game_paths_mut(&mut self, game_id: &str) -> Option<&mut Object> {
        match self.paths.get_mut(game_id) {
            Some(Value::Object(map)) => Some(map),
            _ => None,
        }
    }

    /// Unknown game ids are ignored.
    pub fn set_game_extracted_dir(&mut self, game_id: &str, path: &str) -> io::Result<()> {
        let Some(game) = self.game_paths_mut(game_id) else { return Ok(()) };
        game.insert("extracted_dir".into(), json!(path));
        self.save()
    }

    pub fn set_game_root_dir(&mut self, game_id: &str, path: &str) -> io::Result<()> {
        let Some(game) = self.game_paths_mut(game_id) else { return Ok(()) };
        game.insert("root_dir".into(), json!(path));
        self.save()
    }

    /// A plugin the player picked by hand for a required master (`xdi_esm`); empty clears it.
    pub fn set_game_master_path(&mut self, game_id: &str, key: &str, path: &str) -> io::Result<()> {
        let Some(game) = self.game_paths_mut(game_id) else { return Ok(()) };
        game.insert(key.into(), json!(path));
        self.save()
    }

    pub fn set_game_usmap_path(&mut self, game_id: &str, path: &str) -> io::Result<()> {
        let Some(game) = self.game_paths_mut(game_id) else { return Ok(()) };
        game.insert("usmap_path".into(), json!(path));
        self.save()
    }

    pub fn get_fo4_paths(&self) -> Object {
        self.get_game_paths("fo4")
    }

    pub fn get_fo76_paths(&self) -> Object {
        self.get_game_paths("fo76")
    }

    /// Extra FO4 installs configured as deploy targets (excludes the primary).
    pub fn get_fo4_extra_installs(&self) -> Vec<Fo4Install> {
        let raw = self.paths.get("fo4").and_then(|fo4| fo4.get("installs")).and_then(Value::as_array);
        raw.into_iter()
            .flatten()
            .map(|entry| Fo4Install { label: py_str(entry.get("label")), root_dir: py_str(entry.get("root_dir")) })
            .collect()
    }

    /// Persist the extra FO4 install list; drops empty roots, fills blank labels.
    pub fn set_fo4_extra_installs(&mut self, installs: &[Fo4Install]) -> io::Result<()> {
        let normalized: Vec<Value> = installs
            .iter()
            .filter_map(|entry| {
                let root = entry.root_dir.trim();
                if root.is_empty() {
                    return None;
                }
                let label = match entry.label.trim() {
                    "" => Path::new(root)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| "Fallout 4".into()),
                    label => label.to_string(),
                };
                Some(json!({"label": label, "root_dir": root}))
            })
            .collect();
        match self.paths.entry("fo4").or_insert_with(|| json!({})) {
            Value::Object(fo4) => {
                fo4.insert("installs".into(), Value::Array(normalized));
            }
            _ => return Ok(()),
        }
        self.save()
    }

    /// Deploy-target pick list: the primary install first, then extras.
    pub fn get_fo4_install_choices(&self) -> Vec<Fo4InstallChoice> {
        let primary_root = py_str(self.paths.get("fo4").and_then(|fo4| fo4.get("root_dir")));
        let primary = Fo4InstallChoice { label: "Primary install".into(), root_dir: primary_root, primary: true };
        std::iter::once(primary)
            .chain(
                self.get_fo4_extra_installs()
                    .into_iter()
                    .map(|extra| Fo4InstallChoice { label: extra.label, root_dir: extra.root_dir, primary: false }),
            )
            .collect()
    }

    pub fn get_active_game(&self) -> &str {
        &self.active_game
    }

    /// Unknown game ids are ignored; returns whether the game was set.
    pub fn set_active_game(&mut self, game_id: &str) -> bool {
        let known = game_profiles::get_profile(game_id).is_some();
        if known {
            self.active_game = game_id.to_string();
        }
        known
    }

    pub fn get_script_source_paths(&self) -> Vec<Value> {
        self.paths.get("script_source_paths").and_then(Value::as_array).cloned().unwrap_or_default()
    }

    pub fn set_script_source_paths(&mut self, paths: Vec<Value>) {
        self.paths.insert("script_source_paths".into(), Value::Array(paths));
    }

    /// `(user, base)` Papyrus source directories configured for a game.
    pub fn get_script_source_dirs(&self, game_id: &str) -> (String, String) {
        let game = self.get_game_paths(game_id);
        let dir = |key: &str| game.get(key).filter(|v| py_truthy(v)).map(|v| py_str(Some(v))).unwrap_or_default();
        (dir("scripts_user_dir"), dir("scripts_base_dir"))
    }

    pub fn get_scripts_source_dir(&self, game_id: &str) -> Option<String> {
        let profile = game_profiles::get_profile(game_id)?;
        profile.papyrus_compiler_dir?;
        let subpath = profile.papyrus_source_subpath.filter(|s| !s.is_empty())?;
        let root_dir = py_str(self.paths.get(game_id).and_then(|game| game.get("root_dir")));
        if root_dir.is_empty() {
            return None;
        }
        Some(path_text(&Path::new(&root_dir).join(subpath)))
    }

    pub fn get_settings_section(&self, section_id: &str) -> Object {
        self.section_data.get(section_id).and_then(Value::as_object).cloned().unwrap_or_default()
    }

    pub fn set_settings_section(&mut self, section_id: &str, value: Object) -> io::Result<()> {
        self.section_data.insert(section_id.into(), Value::Object(value));
        self.save()
    }

    pub fn get_workspace_settings(&self, workspace_id: &str) -> Object {
        self.workspaces.get(workspace_id).and_then(Value::as_object).cloned().unwrap_or_default()
    }

    /// Merges into the workspace's existing settings.
    pub fn set_workspace_settings(&mut self, workspace_id: &str, settings: Object) {
        let mut existing = self.get_workspace_settings(workspace_id);
        existing.extend(settings);
        self.workspaces.insert(workspace_id.into(), Value::Object(existing));
    }

    /// Fills keys the workspace does not have yet; never overwrites.
    pub fn apply_defaults(&mut self, workspace_id: &str, defaults: Object) {
        let mut existing = self.get_workspace_settings(workspace_id);
        for (key, value) in defaults {
            existing.entry(key).or_insert(value);
        }
        self.workspaces.insert(workspace_id.into(), Value::Object(existing));
    }
}

/// `Path.write_text(json.dumps(value, indent=2) + "\n")`: text mode turns `\n` into the platform line ending.
fn file_text(value: &Value) -> String {
    let text = dumps_indent2(value) + "\n";
    if cfg!(windows) { text.replace('\n', "\r\n") } else { text }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(value: Value) -> Object {
        object(value)
    }

    fn open_at(dir: &Path) -> ToolkitSettings {
        ToolkitSettings::from_path(dir.join("toolkit_settings.json"), dir.join("editor_settings.json"))
    }

    #[test]
    fn save_and_load_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s1 = open_at(tmp.path());
        s1.active_workspace = "behavior".into();
        s1.set_workspace_settings("nif", obj(json!({"fov": 60.0})));
        s1.set_workspace_settings("behavior", obj(json!({"recent_files": ["a.json"]})));
        s1.save().unwrap();

        let s2 = open_at(tmp.path());
        assert_eq!(s2.active_workspace, "behavior");
        assert_eq!(s2.get_workspace_settings("nif"), obj(json!({"fov": 60.0})));
        assert_eq!(s2.get_workspace_settings("behavior"), obj(json!({"recent_files": ["a.json"]})));
    }

    #[test]
    fn a_save_that_cannot_finish_leaves_the_previous_file_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = open_at(tmp.path());
        s.set_workspace_settings("falltalk", obj(json!({"huggingface_key": "hf_x"})));
        s.save().unwrap();
        let before = source_vfs::read_to_string(s.variant_path()).unwrap();
        fs::create_dir(tmp.path().join("toolkit_settings.json.tmp")).unwrap();
        s.set_workspace_settings("falltalk", obj(json!({"huggingface_key": "hf_y"})));
        assert!(s.save().is_err(), "the new content could not be written whole");
        assert_eq!(source_vfs::read_to_string(s.variant_path()).unwrap(), before);
    }

    #[test]
    fn a_corrupt_settings_file_is_kept_as_bad_before_the_defaults_load() {
        let tmp = tempfile::tempdir().unwrap();
        let cut_off = r#"{"workspaces": {"falltalk": {"huggingface_key": "hf_x""#;
        fs::write(tmp.path().join("toolkit_settings.json"), cut_off).unwrap();
        let s = open_at(tmp.path());
        assert!(s.get_workspace_settings("falltalk").is_empty());
        assert_eq!(source_vfs::read_to_string(tmp.path().join("toolkit_settings.json.bad")).unwrap(), cut_off);
    }

    #[test]
    fn merge_workspace_settings_and_apply_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = open_at(tmp.path());
        s.set_workspace_settings("nif", obj(json!({"fov": 45.0})));
        s.set_workspace_settings("nif", obj(json!({"nav_style": "blender"})));
        assert_eq!(s.get_workspace_settings("nif"), obj(json!({"fov": 45.0, "nav_style": "blender"})));

        s.set_workspace_settings("nif", obj(json!({"fov": 60.0})));
        s.apply_defaults("nif", obj(json!({"fov": 45.0, "nav_style": "3dsmax", "extra": 1})));
        let ws = s.get_workspace_settings("nif");
        assert_eq!(ws["fov"], json!(60.0));
        assert_eq!(ws["nav_style"], json!("blender"));
        assert_eq!(ws["extra"], json!(1));
    }

    #[test]
    fn paths_migrate_from_editor_settings_only_when_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("editor_settings.json"), r#"{"extra_paths": ["C:/mod1", "C:/mod2"]}"#).unwrap();
        let s = open_at(tmp.path());
        assert_eq!(s.get_fo4_paths()["additional_paths"], json!(["C:/mod1", "C:/mod2"]));

        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("editor_settings.json"), r#"{"extra_paths": ["C:/mod1"]}"#).unwrap();
        fs::write(
            other.path().join("toolkit_settings.json"),
            r#"{"paths": {"fallout4": {"root_dir": "", "extracted_dir": "", "additional_paths": []}, "fallout76": {"root_dir": "", "extracted_dir": "", "additional_paths": []}}}"#,
        )
        .unwrap();
        let s = open_at(other.path());
        assert_eq!(s.get_fo4_paths()["additional_paths"], json!([]));
        assert_eq!(s.get_script_source_paths(), Vec::<Value>::new());
    }

    #[test]
    fn persists_shared_and_variant_files_separately() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared_settings.json");
        let variant = tmp.path().join("variants").join("materials.json");
        let mut s = ToolkitSettings::open(SettingsOptions {
            shared_path: Some(shared.clone()),
            variant_path: Some(variant.clone()),
            variant_id: "materials".into(),
            editor_settings_path: Some(tmp.path().join("missing.json")),
            ..Default::default()
        });
        s.active_game = "starfield".into();
        s.mod_prefix = "B21".into();
        s.window_width = 1280;
        s.window_height = 720;
        s.active_workspace = "materials".into();
        s.game_paths_mut("starfield").unwrap().insert("root_dir".into(), json!("C:/Games/Starfield"));
        s.set_workspace_settings("materials", obj(json!({"recent_files": ["a.bgsm"]})));
        s.save().unwrap();

        let shared: Value = serde_json::from_slice(&source_vfs::read(&shared).unwrap()).unwrap();
        let variant: Value = serde_json::from_slice(&source_vfs::read(&variant).unwrap()).unwrap();
        assert_eq!(shared["active_game"], "starfield");
        assert_eq!(shared["paths"]["starfield"]["root_dir"], "C:/Games/Starfield");
        assert!(shared.get("window_width").is_none() && shared.get("workspaces").is_none());
        assert_eq!(variant["variant_id"], "materials");
        assert_eq!(variant["window_width"], 1280);
        assert_eq!(variant["workspaces"]["materials"], json!({"recent_files": ["a.bgsm"]}));
        assert!(variant.get("paths").is_none());
    }

    #[test]
    fn shared_values_load_across_variants() {
        let tmp = tempfile::tempdir().unwrap();
        let open = |name: &str| {
            ToolkitSettings::open(SettingsOptions {
                shared_path: Some(tmp.path().join("shared_settings.json")),
                variant_path: Some(tmp.path().join("variants").join(format!("{name}.json"))),
                variant_id: name.into(),
                editor_settings_path: Some(tmp.path().join("missing.json")),
                ..Default::default()
            })
        };
        let mut nif = open("nif");
        nif.active_game = "fo76".into();
        nif.mod_prefix = "B21".into();
        nif.game_paths_mut("fo76").unwrap().insert("root_dir".into(), json!("C:/Games/Fallout76"));
        nif.set_workspace_settings("nif", obj(json!({"fov": 60.0})));
        nif.save().unwrap();

        let papyrus = open("papyrus");
        assert_eq!(papyrus.active_game, "fo76");
        assert_eq!(papyrus.mod_prefix, "B21");
        assert_eq!(papyrus.get_game_paths("fo76")["root_dir"], json!("C:/Games/Fallout76"));
        assert!(papyrus.get_workspace_settings("nif").is_empty());
    }

    fn fo4_settings(dir: &Path) -> ToolkitSettings {
        ToolkitSettings::open(SettingsOptions {
            shared_path: Some(dir.join("shared_settings.json")),
            variant_path: Some(dir.join("variant.json")),
            editor_settings_path: Some(dir.join("missing.json")),
            ..Default::default()
        })
    }

    #[test]
    fn extra_installs_round_trip_and_normalisation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = fo4_settings(tmp.path());
        assert!(s.get_fo4_extra_installs().is_empty());

        let install = |label: &str, root: &str| Fo4Install { label: label.into(), root_dir: root.into() };
        s.set_fo4_extra_installs(&[install("NextGen 1.10.984", r"D:\Games\Fallout4_NG")]).unwrap();
        assert_eq!(fo4_settings(tmp.path()).get_fo4_extra_installs(), [install("NextGen 1.10.984", r"D:\Games\Fallout4_NG")]);

        s.set_fo4_extra_installs(&[install("  ", r"D:\Games\Fallout4_NG"), install("Dropped", "   ")]).unwrap();
        let expected = if cfg!(windows) { "Fallout4_NG" } else { r"D:\Games\Fallout4_NG" };
        assert_eq!(s.get_fo4_extra_installs(), [install(expected, r"D:\Games\Fallout4_NG")]);
    }

    #[test]
    fn install_choices_primary_first() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = fo4_settings(tmp.path());
        s.game_paths_mut("fo4").unwrap().insert("root_dir".into(), json!(r"C:\Games\Fallout 4"));
        let only = s.get_fo4_install_choices();
        assert_eq!(only, [Fo4InstallChoice { label: "Primary install".into(), root_dir: r"C:\Games\Fallout 4".into(), primary: true }]);

        s.set_fo4_extra_installs(&[Fo4Install { label: "NextGen".into(), root_dir: r"D:\FO4NG".into() }]).unwrap();
        let choices = s.get_fo4_install_choices();
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[1], Fo4InstallChoice { label: "NextGen".into(), root_dir: r"D:\FO4NG".into(), primary: false });
    }

    fn shared_with(data: Value) -> ToolkitSettings {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared_settings.json");
        fs::write(&shared, data.to_string()).unwrap();
        ToolkitSettings::open(SettingsOptions {
            shared_path: Some(shared),
            variant_path: Some(tmp.path().join("full.json")),
            editor_settings_path: Some(tmp.path().join("missing.json")),
            ..Default::default()
        })
    }

    #[test]
    fn indexes_default_true_and_partial_loads() {
        let all = Value::Object(INDEX_KEYS.iter().map(|k| ((*k).to_string(), json!(true))).collect());
        assert_eq!(Value::Object(shared_with(json!({})).indexes()), all);

        let s = shared_with(json!({"indexes": {"fo4_data": false, "scripts": false, "nifs": true, "behaviors": false}}));
        let idx = s.indexes();
        assert_eq!((idx["fo4_data"].clone(), idx["scripts"].clone(), idx["wiki"].clone(), idx["behaviors"].clone()), (json!(false), json!(false), json!(true), json!(false)));
        assert_eq!(idx["nifs"], json!(true));

        let partial = shared_with(json!({"indexes": {"fo4_data": false}})).indexes();
        assert_eq!(partial["scripts"], json!(true));
    }

    #[test]
    fn scripts_source_dir_comes_from_profile_and_root() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = open_at(tmp.path());
        assert_eq!(s.get_scripts_source_dir("fo4"), None);
        s.game_paths_mut("fo4").unwrap().insert("root_dir".into(), json!("C:/Games/Fallout 4"));
        let dir = s.get_scripts_source_dir("fo4").unwrap();
        assert_eq!(dir.replace('\\', "/"), "C:/Games/Fallout 4/Data/Scripts/Source");
        assert_eq!(s.get_scripts_source_dir("fnv"), None);
        assert_eq!(s.get_script_source_dirs("fo4"), (String::new(), String::new()));
    }

    #[test]
    fn legacy_keys_and_ai_chat_backend_migrate() {
        let s = shared_with(json!({
            "ai_chat": {"backend": "OpenCode"},
            "paths": {"fallout4": {"root_dir": "C:/old"}, "fo76": {"root_dir": "C:/new"}, "fallout76": {"root_dir": "C:/ignored"}}
        }));
        assert_eq!(s.ai_engines_default, json!("opencode"));
        assert_eq!(s.get_fo4_paths()["root_dir"], json!("C:/old"));
        assert_eq!(s.get_game_paths("fo76")["root_dir"], json!("C:/new"));
    }

    #[test]
    fn baseline_files_resave_byte_equal() {
        let Some(dir) = std::env::var_os("MK_PARITY_DIR") else { return };
        let dir = PathBuf::from(dir).join("c1");
        for case in ["default", "populated"] {
            let case_dir = dir.join("settings").join(case);
            let tmp = tempfile::tempdir().unwrap();
            for name in ["shared_settings.json", "full.json"] {
                source_vfs::copy(case_dir.join(name), tmp.path().join(name)).unwrap();
            }
            let s = ToolkitSettings::open(SettingsOptions {
                shared_path: Some(tmp.path().join("shared_settings.json")),
                variant_path: Some(tmp.path().join("full.json")),
                editor_settings_path: Some(tmp.path().join("missing.json")),
                ..Default::default()
            });
            s.save().unwrap();
            for name in ["shared_settings.json", "full.json"] {
                assert_eq!(
                    source_vfs::read(tmp.path().join(name)).unwrap(),
                    source_vfs::read(case_dir.join(name)).unwrap(),
                    "{case}/{name} re-save differs from the recorded file"
                );
            }
        }
    }

    #[test]
    fn rust_built_files_match_baseline_bytes() {
        let Some(dir) = std::env::var_os("MK_PARITY_DIR") else { return };
        let dir = PathBuf::from(dir).join("c1").join("settings");
        let build = |populate: bool| {
            let tmp = tempfile::tempdir().unwrap();
            let mut s = ToolkitSettings::open(SettingsOptions {
                shared_path: Some(tmp.path().join("shared_settings.json")),
                variant_path: Some(tmp.path().join("full.json")),
                editor_settings_path: Some(tmp.path().join("missing.json")),
                ..Default::default()
            });
            if populate {
                s.active_game = "skyrimse".into();
                s.setup_complete = true;
                s.mod_prefix = "B21_caf\u{e9}".into();
                s.theme = "falloutnv".into();
                s.theme_colors = obj(json!({"falloutnv": {"accent": [0.25, 1.0, 1e-5, 1e16], "name": "Vault \u{1f600}"}}));
                s.tools.insert("texconv".into(), json!("C:/tools/texconv.exe"));
                s.game_paths_mut("fo4").unwrap().insert("root_dir".into(), json!("C:/Games/Fallout 4"));
                s.game_paths_mut("fo4").unwrap().insert("custom_key".into(), json!({"nested": [1, 2.5, null, true]}));
                s.set_fo4_extra_installs(&[Fo4Install { label: String::new(), root_dir: r"D:\Games\Fallout4_NG".into() }]).unwrap();
                s.set_script_source_paths(vec![json!("C:/scripts")]);
                s.set_settings_section("general", obj(json!({"ui_scale": 1.5, "tabs": ["a", "b"]}))).unwrap();
                s.set_indexes(&obj(json!({"fo4_data": false, "wiki": 0})));
                s.gitea.insert("url".into(), json!("https://git.example"));
                s.active_workspace = "materials".into();
                s.window_width = 1280;
                s.set_workspace_settings("nif", obj(json!({"fov": 60.0, "recent_files": ["a.nif", "b\\c.nif"]})));
                s.set_workspace_settings("materials", obj(json!({"zoom": 0.1})));
            }
            s.save().unwrap();
            tmp
        };
        for (case, populate) in [("default", false), ("populated", true)] {
            let tmp = build(populate);
            for name in ["shared_settings.json", "full.json"] {
                assert_eq!(
                    source_vfs::read(tmp.path().join(name)).unwrap(),
                    source_vfs::read(dir.join(case).join(name)).unwrap(),
                    "{case}/{name}"
                );
            }
        }
    }
}
