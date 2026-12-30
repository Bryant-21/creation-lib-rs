//! Mod authoring orchestration: authoring dir <-> plugin, scaffolds and validation. Wires the native pipeline
//! (`export`, `import`, `authoring_validate`, plugin handles).
//!
//! The `mk_build::hooks::BuildHooks` shapes this module is called through:
//!
//! ```
//! use std::path::Path;
//! use esp_authoring_core::error::EspResult;
//! use esp_authoring_core::mod_authoring::{build_plugin, get_plugin_ext, validate_authoring};
//!
//! // `validate_authoring(&self, &Path) -> Result<Vec<String>, _>`: render the rows to strings.
//! fn validate_hook(dir: &Path) -> EspResult<Vec<String>> {
//!     Ok(validate_authoring(dir)?.0.iter().map(|row| row.to_string()).collect())
//! }
//! // `build_plugin(&self, &Path, &Path) -> Result<(), _>` carries no game: the hook supplies it.
//! fn build_hook(dir: &Path, out: &Path, game: &str) -> EspResult<()> {
//!     build_plugin(dir, out, game, None, None).map(|_| ())
//! }
//! // `plugin_ext(&self, &Path, Option<&str>) -> String`.
//! fn ext_hook(mod_dir: &Path, yaml_dir: Option<&Path>) -> String {
//!     get_plugin_ext(mod_dir, yaml_dir)
//! }
//! let _: fn(&Path) -> EspResult<Vec<String>> = validate_hook;
//! let _: fn(&Path, &Path, &str) -> EspResult<()> = build_hook;
//! let _: fn(&Path, Option<&Path>) -> String = ext_hook;
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

use crate::error::{EspError, EspResult};
use crate::export::{ExportOptions, TextFormat, export_plugin_to_dir};
use crate::import::{ImportOptions, import_dir_to_plugin, text_to_value};
use crate::plugin_runtime;

const FLAG_MASTER: u32 = 0x0000_0001;
const FLAG_LOCALIZED: u32 = 0x0000_0080;
const FLAG_LIGHT: u32 = 0x0000_0200;
const FLAG_MEDIUM: u32 = 0x0000_0400;
const FLAG_UPDATE: u32 = 0x0000_1000;
const FLAG_LABELS: [(u32, &str); 5] = [
    (FLAG_MASTER, "Master"),
    (FLAG_LOCALIZED, "Localized"),
    (FLAG_LIGHT, "Light"),
    (FLAG_MEDIUM, "Medium"),
    (FLAG_UPDATE, "Update"),
];

/// Base master per game id (mirrors `GameProfile.master_esm`; `esp` cannot depend on `mk_core`).
const GAME_MASTERS: [(&str, &str); 7] = [
    ("fo4", "Fallout4.esm"),
    ("skyrimse", "Skyrim.esm"),
    ("fo76", "SeventySix.esm"),
    ("starfield", "Starfield.esm"),
    ("oblivion", "Oblivion.esm"),
    ("fo3", "Fallout3.esm"),
    ("fnv", "FalloutNV.esm"),
];

/// Base master of `game`; an unknown game is a key error.
fn base_master(game: &str) -> EspResult<&'static str> {
    GAME_MASTERS
        .iter()
        .find(|(id, _)| *id == game)
        .map(|(_, master)| *master)
        .ok_or_else(|| EspError::key(game))
}

fn report(on_progress: &mut Option<&mut dyn FnMut(&str)>, message: &str) {
    if let Some(callback) = on_progress {
        callback(message);
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

struct HandleGuard(u64);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        plugin_runtime::plugin_handle_close_native(self.0);
    }
}

fn plugin_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^plugin:\s*(\S+)").unwrap())
}

/// Plugin extension from `plugin.yaml` (preferred), else the first sibling plugin file
/// by name, else `"esp"`.
pub fn get_plugin_ext(mod_dir: &Path, yaml_dir: Option<&Path>) -> String {
    let yaml_root = yaml_dir.map(Path::to_path_buf).unwrap_or_else(|| mod_dir.join("yaml"));
    let plugin_yaml = yaml_root.join("plugin.yaml");
    if source_vfs::is_file(&plugin_yaml) {
        let text = source_vfs::read_to_string(&plugin_yaml).unwrap_or_default();
        let head: String = text.chars().take(2048).collect();
        if let Some(captures) = plugin_line_re().captures(&head) {
            let value = captures[1].to_ascii_lowercase();
            if let Some(ext) = [".esl", ".esp", ".esm"].iter().find(|ext| value.ends_with(*ext)) {
                return ext[1..].to_string();
            }
        }
    }
    if source_vfs::is_dir(&mod_dir) {
        let mut candidates: Vec<(String, String)> = fs::read_dir(mod_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
                matches!(ext.as_str(), "esl" | "esp" | "esm").then(|| (name.to_ascii_lowercase(), ext))
            })
            .collect();
        candidates.sort();
        if let Some((_, ext)) = candidates.into_iter().next() {
            return ext;
        }
    }
    "esp".to_string()
}

/// `.esp/.esm/.esl` -> `<output_dir>/yaml/` authoring dir; returns that path.
pub fn serialize_plugin(
    esp: &Path,
    output_dir: &Path,
    game: &str,
    mut on_progress: Option<&mut dyn FnMut(&str)>,
) -> EspResult<PathBuf> {
    if !source_vfs::is_file(&esp) {
        return Err(EspError::io(format!("Plugin not found: {}", esp.display())));
    }
    base_master(game)?;
    let yaml_dir = output_dir.join("yaml");
    fs::create_dir_all(&yaml_dir)
        .map_err(|err| EspError::io(format!("failed to create '{}': {err}", yaml_dir.display())))?;
    report(&mut on_progress, &format!("Serializing {} to YAML ({game})...", file_name(esp)));
    export_plugin_to_dir(
        esp,
        &yaml_dir,
        &ExportOptions { game: Some(game.to_string()), format: TextFormat::Yaml, ..Default::default() },
    )?;
    Ok(yaml_dir)
}

fn legacy_authoring_format_error(yaml_dir: &Path) -> EspError {
    EspError::runtime(format!(
        "Legacy authoring YAML format detected at {}.\nRe-import the mod from its built .esp:\n    modkit mod import <path-to-built-esp> --game <game>\nThe old yaml/ directory will need to be removed or renamed first.",
        yaml_dir.display()
    ))
}

/// Master ESMs named in the manifest that exist in `data_folder`; `None` when there are none.
fn resolve_master_esm_paths(yaml_dir: &Path, data_folder: Option<&Path>) -> Option<Vec<String>> {
    let data_folder = data_folder?;
    let manifest = ["plugin.yaml", "plugin.json"]
        .iter()
        .map(|name| yaml_dir.join(name))
        .find(|path| source_vfs::is_file(&path))?;
    let format = if manifest.extension().is_some_and(|ext| ext == "yaml") { TextFormat::Yaml } else { TextFormat::Json };
    let doc = text_to_value(&source_vfs::read_to_string(&manifest).ok()?, format).ok()?;
    let resolved: Vec<String> = doc
        .get("header")?
        .get("masters")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(|name| data_folder.join(name))
        .filter(|candidate| source_vfs::is_file(&candidate))
        .map(|candidate| candidate.to_string_lossy().into_owned())
        .collect();
    (!resolved.is_empty()).then_some(resolved)
}

fn build_from_whole_file(
    source: &Path,
    output: &Path,
    game: &str,
    on_progress: &mut Option<&mut dyn FnMut(&str)>,
) -> EspResult<PathBuf> {
    base_master(game)?;
    let suffix = source.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if !matches!(suffix.as_str(), "yaml" | "yml" | "json") {
        return Err(EspError::value(format!("Expected whole-plugin YAML or JSON: {}", source.display())));
    }
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|err| EspError::io(format!("failed to create '{}': {err}", parent.display())))?;
    let staging = tempfile::tempdir_in(parent)
        .map_err(|err| EspError::io(format!("failed to stage in '{}': {err}", parent.display())))?;
    let staged = staging.path().join(file_name(output));
    let format = if suffix == "json" { "json" } else { "yaml" };
    plugin_runtime::import_plugin_text(
        &source.to_string_lossy(),
        &staged.to_string_lossy(),
        Some(game),
        Some(format),
    )?;
    let strings = staging.path().join("Strings");
    if source_vfs::is_dir(&strings) {
        let destination = parent.join("Strings");
        fs::create_dir_all(&destination).map_err(|err| EspError::io(err.to_string()))?;
        for table in fs::read_dir(&strings).map_err(|err| EspError::io(err.to_string()))?.flatten() {
            fs::rename(table.path(), destination.join(table.file_name()))
                .map_err(|err| EspError::io(err.to_string()))?;
        }
    }
    if source_vfs::exists(&output) {
        fs::remove_file(output).map_err(|err| EspError::io(format!("failed to replace '{}': {err}", output.display())))?;
    }
    fs::rename(&staged, output)
        .map_err(|err| EspError::io(format!("failed to write '{}': {err}", output.display())))?;
    report(on_progress, &format!("Built {} from {}", file_name(output), file_name(source)));
    Ok(output.to_path_buf())
}

/// Builds a plugin from an authoring directory or a whole-plugin YAML/JSON file.
/// With `data_folder`, manifest masters resolved there supply the canonical top-level GRUP order.
pub fn build_plugin(
    yaml_dir: &Path,
    output: &Path,
    game: &str,
    data_folder: Option<&Path>,
    mut on_progress: Option<&mut dyn FnMut(&str)>,
) -> EspResult<PathBuf> {
    if source_vfs::is_file(&yaml_dir) {
        return build_from_whole_file(yaml_dir, output, game, &mut on_progress);
    }
    if source_vfs::is_dir(&yaml_dir) && (source_vfs::is_file(yaml_dir.join("spriggit-meta.json")) || source_vfs::is_file(&yaml_dir.join("RecordData.yaml"))) {
        return Err(legacy_authoring_format_error(yaml_dir));
    }
    if !source_vfs::is_file(&yaml_dir.join("plugin.yaml")) && !source_vfs::is_file(&yaml_dir.join("plugin.json")) {
        return Err(EspError::runtime(format!(
            "No plugin.yaml or plugin.json found in {}. This does not look like an ESP authoring directory.",
            yaml_dir.display()
        )));
    }
    base_master(game)?;
    if source_vfs::is_file(&output) {
        fs::remove_file(output).map_err(|err| EspError::io(format!("failed to remove '{}': {err}", output.display())))?;
    }
    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|err| EspError::io(format!("failed to create '{}': {err}", parent.display())))?;
    }
    report(&mut on_progress, &format!("Building {} from YAML ({game})...", file_name(output)));
    let master_esm_paths = resolve_master_esm_paths(yaml_dir, data_folder).unwrap_or_default();
    import_dir_to_plugin(
        yaml_dir,
        output,
        &ImportOptions { game: Some(game.to_string()), master_esm_paths, ..Default::default() },
    )?;
    if !source_vfs::is_file(&output) {
        return Err(EspError::runtime(format!("Build completed but output file was not created: {}", output.display())));
    }
    if let Some(data_folder) = data_folder.filter(|_| game == "fo4") {
        for warning in crate::master_dates::keep_master_dates(output, data_folder)? {
            report(&mut on_progress, &warning);
        }
    }
    Ok(output.to_path_buf())
}

/// Header version a fresh plugin of `game` carries (mirrors `empty_parsed_plugin`).
fn default_header_version(game: &str) -> f64 {
    f64::from(match game {
        "oblivion" => 0.8_f32,
        "fo3" | "fnv" => 0.94_f32,
        _ => 1.0_f32,
    })
}

fn set_flags(handle: u64, flags: u32) -> EspResult<()> {
    plugin_runtime::plugin_handle_set_header_field_native(handle, "flags", &json!(flags))
}

/// Creates `<mod_dir>/yaml/` for a new mod. `mod_prefix` becomes the header author.
pub fn new_mod_yaml(
    mod_name: &str,
    mod_dir: &Path,
    game: &str,
    plugin_ext: &str,
    mod_prefix: &str,
) -> EspResult<PathBuf> {
    let master = base_master(game)?;
    if !matches!(plugin_ext, "esl" | "esp" | "esm") {
        return Err(EspError::value(format!("Invalid plugin_ext: '{plugin_ext}' (expected esl/esp/esm)")));
    }
    let yaml_dir = mod_dir.join("yaml");
    if source_vfs::is_dir(&yaml_dir) {
        return Err(EspError::io(format!("{} already exists", yaml_dir.display())));
    }
    let handle = plugin_runtime::plugin_handle_new_native(&format!("{mod_name}.{plugin_ext}"), Some(game))?;
    let _guard = HandleGuard(handle);
    plugin_runtime::plugin_handle_add_master_native(handle, master, Some(0))?;
    match plugin_ext {
        "esl" => set_flags(handle, FLAG_LIGHT)?,
        "esm" => set_flags(handle, FLAG_MASTER)?,
        _ => {}
    }
    if !mod_prefix.is_empty() {
        plugin_runtime::plugin_handle_set_header_field_native(handle, "author", &json!(mod_prefix))?;
    }
    fs::create_dir_all(&yaml_dir)
        .map_err(|err| EspError::io(format!("failed to create '{}': {err}", yaml_dir.display())))?;
    plugin_runtime::export_authoring_dir_from_handle_no_py(handle, &yaml_dir, "yaml")
        .map_err(EspError::runtime)?;
    Ok(yaml_dir)
}

#[derive(Clone, Debug)]
pub struct NewPluginOptions {
    pub extension: String,
    pub masters: Vec<String>,
    pub include_base_master: bool,
    pub set_master: Option<bool>,
    pub set_light: Option<bool>,
    pub set_medium: bool,
    pub set_update: bool,
    pub set_localized: bool,
    pub force: bool,
}

impl NewPluginOptions {
    pub fn new(extension: &str) -> Self {
        Self {
            extension: extension.to_string(),
            masters: Vec::new(),
            include_base_master: true,
            set_master: None,
            set_light: None,
            set_medium: false,
            set_update: false,
            set_localized: false,
            force: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NewPluginSummary {
    pub plugin: String,
    pub game: String,
    pub extension: String,
    pub output: String,
    pub flags: Vec<String>,
    pub flags_hex: String,
    pub masters: Vec<String>,
    pub header_version: f64,
}

fn dedup_masters(masters: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    masters.into_iter().filter(|name| seen.insert(name.to_lowercase())).collect()
}

/// Creates an empty plugin binary at `output` and returns its summary.
pub fn new_plugin_file(output: &Path, game: &str, options: &NewPluginOptions) -> EspResult<NewPluginSummary> {
    let extension = options.extension.as_str();
    if !matches!(extension, "esp" | "esm" | "esl") {
        return Err(EspError::value(format!("Invalid extension: '{extension}' (expected esp/esm/esl)")));
    }
    if source_vfs::exists(&output) && !options.force {
        return Err(EspError::io(format!("{} already exists (pass force=True to overwrite)", output.display())));
    }
    let master = base_master(game)?;
    let mut seeded: Vec<String> = Vec::new();
    if options.include_base_master {
        seeded.push(master.to_string());
    }
    seeded.extend(options.masters.iter().cloned());
    let masters = dedup_masters(seeded);

    let name = file_name(output);
    let handle = plugin_runtime::plugin_handle_new_native(&name, Some(game))?;
    let _guard = HandleGuard(handle);
    for master in &masters {
        plugin_runtime::plugin_handle_add_master_native(handle, master, Some(0))?;
    }
    let mut flags = 0_u32;
    let mut apply = |bit: u32, on: bool| flags = if on { flags | bit } else { flags & !bit };
    match extension {
        "esm" => apply(FLAG_MASTER, true),
        "esl" => apply(FLAG_LIGHT, true),
        _ => {}
    }
    if let Some(on) = options.set_master {
        apply(FLAG_MASTER, on);
    }
    if let Some(on) = options.set_light {
        apply(FLAG_LIGHT, on);
    }
    for (bit, on) in [
        (FLAG_MEDIUM, options.set_medium),
        (FLAG_UPDATE, options.set_update),
        (FLAG_LOCALIZED, options.set_localized),
    ] {
        if on {
            apply(bit, true);
        }
    }
    if flags != 0 {
        set_flags(handle, flags)?;
    }
    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|err| EspError::io(format!("failed to create '{}': {err}", parent.display())))?;
    }
    plugin_runtime::plugin_handle_save_native(handle, &output.to_string_lossy())?;

    Ok(NewPluginSummary {
        plugin: name,
        game: game.to_string(),
        extension: extension.to_string(),
        output: output.to_string_lossy().into_owned(),
        flags: FLAG_LABELS.iter().filter(|(bit, _)| flags & bit != 0).map(|(_, label)| label.to_string()).collect(),
        flags_hex: format!("0x{flags:08X}"),
        masters,
        header_version: default_header_version(game),
    })
}

/// `(errors, checked_count)`; each error is `{"file","line","formkey","reason"}`.
pub fn validate_authoring(yaml_dir: &Path) -> EspResult<(Vec<Value>, usize)> {
    let (rows, checked) = plugin_runtime::validate_authoring_native(&yaml_dir.to_string_lossy())?;
    let errors = rows
        .into_iter()
        .map(|(file, line, formkey, reason)| json!({"file": file, "line": line, "formkey": formkey, "reason": reason}))
        .collect();
    Ok((errors, checked))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_masters_is_case_insensitive_and_ordered() {
        let input = ["A.esm", "b.esp", "a.ESM", "B.esp", "c.esl"].map(String::from).to_vec();
        assert_eq!(dedup_masters(input), ["A.esm", "b.esp", "c.esl"]);
    }
}
