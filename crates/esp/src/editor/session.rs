//! Multi-plugin editor session (port of `creation_lib/esp/editor/session.py`): a load-order-aware view over
//! `Plugin` handles with cross-plugin FormID resolution.
//!
//! Behaviours kept on purpose: `resolve_form_id` without a source handle matches on the raw form id, so ids
//! collide across plugins; `close_all` leaves the last conflict scan stale; `close` does not renumber
//! `load_order_index`. Python's `logging` records are collected in [`EditorSession::take_log`] as `"LEVEL: message"`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::editor::conflicts_view::{ConflictScan, ConflictScanner};
use crate::editor::hazards::{RuntimeHazardReport, scan_runtime_hazards_handle};
use crate::error::{EspError, EspResult};
use crate::plugin_api::{LoadOptions, Plugin, RecordSummary};
use crate::plugin_runtime as rt;
use crate::schema_meta::get_schema;

const MASTER_FINGERPRINTS: [(&str, &str); 14] = [
    ("fallout4.esm", "fo4"),
    ("dlcrobot.esm", "fo4"),
    ("dlcworkshop01.esm", "fo4"),
    ("dlccoast.esm", "fo4"),
    ("dlcnukaworld.esm", "fo4"),
    ("seventysix.esm", "fo76"),
    ("skyrim.esm", "skyrimse"),
    ("update.esm", "skyrimse"),
    ("dawnguard.esm", "skyrimse"),
    ("starfield.esm", "starfield"),
    ("constellation.esm", "starfield"),
    ("fallout3.esm", "fo3"),
    ("falloutnv.esm", "fnv"),
    ("oblivion.esm", "oblivion"),
];

/// HEDR.version * 100 (rounded) -> candidate games; 1.0 is ambiguous and falls back to the caller's default.
fn header_version_candidates(version_x100: i64) -> &'static [&'static str] {
    match version_x100 {
        94 => &["fo3"],
        134 => &["fnv"],
        170 => &["skyrimse"],
        95 => &["fo4"],
        96 => &["starfield"],
        6800 | 25700 => &["fo76"],
        100 => &["fo4", "starfield", "oblivion"],
        _ => &[],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictStatus {
    OnlyOne,
    Override,
    NoConflict,
    Conflict,
}

impl ConflictStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OnlyOne => "only_one",
            Self::Override => "override",
            Self::NoConflict => "no_conflict",
            Self::Conflict => "conflict",
        }
    }
}

/// Where a game's files live, supplied by the app in place of the Python `toolkit_settings.get_game_paths`.
#[derive(Debug, Clone, Default)]
pub struct GamePaths {
    pub root_dir: Option<PathBuf>,
    pub extracted_dir: Option<PathBuf>,
    pub additional_paths: Vec<PathBuf>,
}

/// `Send + Sync` so a session can be shared with worker threads (the esp_editor app keeps it in an `RwLock`).
pub trait GamePathSource: Send + Sync {
    fn game_paths(&self, game: &str) -> GamePaths;
}

pub struct LoadedPlugin {
    pub handle: u64,
    pub path: PathBuf,
    pub game: String,
    pub is_master: bool,
    pub load_order_index: usize,
    pub plugin_name: String,
    plugin: Plugin,
}

impl LoadedPlugin {
    pub fn plugin(&self) -> &Plugin {
        &self.plugin
    }

    pub fn display_name(&self) -> String {
        if self.plugin_name.is_empty() {
            self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        } else {
            self.plugin_name.clone()
        }
    }
}

pub struct SessionOptions {
    pub default_game: String,
    pub auto_scan_conflicts: bool,
    pub master_search_paths: Vec<PathBuf>,
    pub lazy_masters: bool,
    pub game_paths: Option<Box<dyn GamePathSource>>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            default_game: "fo4".into(),
            auto_scan_conflicts: true,
            master_search_paths: Vec::new(),
            lazy_masters: false,
            game_paths: None,
        }
    }
}

pub struct EditorSession {
    plugins: Vec<LoadedPlugin>,
    game_paths: Option<Box<dyn GamePathSource>>,
    master_search_paths: Vec<PathBuf>,
    lazy_masters: bool,
    default_game: String,
    active_handle: Option<u64>,
    resolve_cache: HashMap<u32, Option<(u64, RecordSummary)>>,
    conflict_cache: HashMap<u32, ConflictStatus>,
    /// Handle of the patch-target plugin; the plugin itself lives in `plugins` so cross-plugin resolution sees it.
    pub patch: Option<u64>,
    pub last_conflict_scan: Option<ConflictScan>,
    pub auto_scan_conflicts: bool,
    auto_scan_suppress_depth: u32,
    log: Vec<String>,
}

pub(crate) fn exc_name(err: &EspError) -> &'static str {
    match err {
        EspError::Value(_) => "ValueError",
        EspError::Io(_) => "OSError",
        EspError::Key(_) => "KeyError",
        EspError::Runtime(_) => "RuntimeError",
    }
}

/// Absolute, symlink-resolved when the path exists (Python `Path.resolve()`), without the Windows `\\?\` prefix.
fn resolve(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => resolved,
    }
}

fn lower_path(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn read_head(path: &Path, limit: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    source_vfs::open(path).ok()?.take(limit).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Float at HEDR+6, found by scanning the first 64 bytes (a loose reader).
fn read_hedr_version(path: &Path) -> Option<f32> {
    let head = read_head(path, 64)?;
    let idx = head.windows(4).position(|w| w == b"HEDR")?;
    if idx + 8 >= head.len() {
        return None;
    }
    let payload = idx + 6;
    let bytes: [u8; 4] = head.get(payload..payload + 4)?.try_into().ok()?;
    Some(f32::from_le_bytes(bytes))
}

/// MAST names found in the first 64 KiB.
fn read_hedr_masters(path: &Path) -> Vec<String> {
    let Some(head) = read_head(path, 64 * 1024) else {
        return Vec::new();
    };
    let mut masters = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = head[cursor..].windows(4).position(|w| w == b"MAST") {
        let idx = cursor + offset;
        if idx + 6 >= head.len() {
            break;
        }
        let size = usize::from(u16::from_le_bytes([head[idx + 4], head[idx + 5]]));
        let (start, end) = (idx + 6, idx + 6 + size);
        if end > head.len() {
            break;
        }
        let raw = &head[start..end];
        let trimmed = &raw[..raw.iter().rposition(|b| *b != 0).map_or(0, |p| p + 1)];
        let (name, _, _) = encoding_rs::WINDOWS_1252.decode(trimmed);
        if !name.is_empty() {
            masters.push(name.into_owned());
        }
        cursor = end;
    }
    masters
}

fn is_under(path: &Path, root: &Path) -> bool {
    path.starts_with(resolve(root))
}

/// Best-effort game detection without loading the plugin: sidecar `.game`, configured game paths, MAST names,
/// HEDR.version, then `fallback`.
pub fn detect_game(plugin_path: &Path, game_paths: Option<&dyn GamePathSource>, fallback: &str) -> String {
    let mut file_sidecar = plugin_path.as_os_str().to_owned();
    file_sidecar.push(".game");
    let dir_sidecar = plugin_path.parent().map(|dir| dir.join(".game"));
    for sidecar in std::iter::once(PathBuf::from(file_sidecar)).chain(dir_sidecar) {
        let Ok(bytes) = source_vfs::read(&sidecar) else { continue };
        let content = String::from_utf8_lossy(&bytes).trim().to_lowercase();
        if !content.is_empty() {
            return content;
        }
    }

    if let Some(source) = game_paths {
        let normalized = resolve(plugin_path);
        for game in ["fo4", "fo76", "skyrimse", "starfield", "fo3", "fnv"] {
            let paths = source.game_paths(game);
            let roots = [&paths.root_dir, &paths.extracted_dir]
                .into_iter()
                .flatten()
                .filter(|root| !root.as_os_str().is_empty());
            if roots.chain(&paths.additional_paths).any(|root| is_under(&normalized, root)) {
                return game.to_owned();
            }
        }
    }

    for master in read_hedr_masters(plugin_path) {
        let lower = master.to_lowercase();
        if let Some((_, game)) = MASTER_FINGERPRINTS.iter().find(|(name, _)| *name == lower) {
            return (*game).to_owned();
        }
    }

    if let Some(version) = read_hedr_version(plugin_path).filter(|v| v.is_finite()) {
        let candidates = header_version_candidates((f64::from(version) * 100.0).round() as i64);
        if let [only] = candidates {
            return (*only).to_owned();
        }
        if candidates.contains(&fallback) {
            return fallback.to_owned();
        }
    }
    fallback.to_owned()
}

impl EditorSession {
    pub fn new(options: SessionOptions) -> Self {
        Self {
            plugins: Vec::new(),
            game_paths: options.game_paths,
            master_search_paths: options.master_search_paths,
            lazy_masters: options.lazy_masters,
            default_game: options.default_game,
            active_handle: None,
            resolve_cache: HashMap::new(),
            conflict_cache: HashMap::new(),
            patch: None,
            last_conflict_scan: None,
            auto_scan_conflicts: options.auto_scan_conflicts,
            auto_scan_suppress_depth: 0,
            log: Vec::new(),
        }
    }

    pub(crate) fn push_log(&mut self, line: String) {
        self.log.push(line);
    }

    /// Registers an in-memory plugin (no file) after the loaded ones, as the patch ops need.
    pub(crate) fn push_virtual_plugin(&mut self, plugin: Plugin, game: String, plugin_name: String) -> u64 {
        let handle = plugin.handle();
        self.plugins.push(LoadedPlugin {
            handle,
            path: PathBuf::new(),
            game,
            is_master: false,
            load_order_index: self.plugins.len(),
            plugin_name,
            plugin,
        });
        self.invalidate_cache();
        handle
    }

    /// Drains the collected `"LEVEL: message"` log lines.
    pub fn take_log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.log)
    }

    /// Loads a plugin and, recursively, the masters it names. `game` defaults to [`detect_game`]; `as_master`
    /// defaults to the TES4 master flag.
    pub fn load(&mut self, plugin_path: &Path, game: Option<&str>, as_master: Option<bool>) -> EspResult<&LoadedPlugin> {
        self.auto_scan_suppress_depth += 1;
        let result = self.load_inner(plugin_path, game, as_master, &mut HashSet::new());
        self.auto_scan_suppress_depth -= 1;
        self.maybe_run_auto_scan();
        result.map(|index| &self.plugins[index])
    }

    fn load_inner(
        &mut self,
        plugin_path: &Path,
        game: Option<&str>,
        as_master: Option<bool>,
        seen: &mut HashSet<String>,
    ) -> EspResult<usize> {
        let path = resolve(plugin_path);
        if !seen.insert(lower_path(&path)) {
            return Err(EspError::runtime(format!(
                "Cyclic master reference: {}",
                path.file_name().unwrap_or_default().to_string_lossy()
            )));
        }
        if let Some(index) = self.plugins.iter().position(|p| lower_path(&resolve(&p.path)) == lower_path(&path)) {
            return Ok(index);
        }

        let game = match game {
            Some(game) => game.to_owned(),
            None => detect_game(&path, self.game_paths.as_deref(), &self.default_game),
        };
        let options = |lazy_index| LoadOptions { game: Some(game.clone()), lazy_index, ..LoadOptions::default() };
        let lazy = as_master == Some(true) && self.lazy_masters;
        let plugin = match lazy.then(|| Plugin::load(&path, &options(true))).and_then(Result::ok) {
            Some(plugin) => plugin,
            None => Plugin::load(&path, &options(false))?,
        };

        let header = plugin.header()?;
        let plugin_name = match plugin.name() {
            "" => path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            name => name.to_owned(),
        };
        let is_master = as_master.unwrap_or(header.flags & 0x01 != 0);
        let handle = plugin.handle();
        let source_dir = path.parent().map(Path::to_path_buf);
        for master_name in &header.masters {
            self.load_master(master_name, &game, seen, source_dir.as_deref());
        }

        self.plugins.push(LoadedPlugin {
            handle,
            path,
            game,
            is_master,
            load_order_index: self.plugins.len(),
            plugin_name,
            plugin,
        });
        if self.active_handle.is_none() && !is_master {
            self.active_handle = Some(handle);
        }
        self.invalidate_cache();
        Ok(self.plugins.len() - 1)
    }

    /// Loads every plugin directly under `folder`: ESM-first then alphabetical, or in `load_order_file` order
    /// (names not listed follow alphabetically). Plugins that fail to load are logged and skipped.
    pub fn load_folder(
        &mut self,
        folder: &Path,
        load_order_file: Option<&Path>,
        game: Option<&str>,
        extensions: &[&str],
    ) -> EspResult<Vec<u64>> {
        if !source_vfs::is_dir(&folder) {
            return Err(EspError::io(format!("Not a directory: {}", folder.display())));
        }
        let candidates: Vec<PathBuf> = std::fs::read_dir(folder)
            .map_err(|err| EspError::io(err.to_string()))?
            .flatten()
            .map(|entry| entry.path())
            .filter(|p| {
                let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase()));
                source_vfs::is_file(&p) && ext.is_some_and(|ext| extensions.contains(&ext.as_str()))
            })
            .collect();
        let ordering = load_order_file.map(|file| self.parse_load_order_file(file));
        let ordered = order_plugins(candidates, ordering.as_deref().filter(|o| !o.is_empty()));

        self.auto_scan_suppress_depth += 1;
        let mut loaded = Vec::new();
        for path in ordered {
            match self.load(&path, game, None) {
                Ok(plugin) => loaded.push(plugin.handle),
                Err(err) => self.log.push(format!(
                    "ERROR: load_folder: failed to load {} [exc {}]",
                    path.display(),
                    exc_name(&err)
                )),
            }
        }
        self.auto_scan_suppress_depth -= 1;
        self.maybe_run_auto_scan();
        Ok(loaded)
    }

    /// Re-orders the loaded plugins by a `loadorder.txt`; unlisted plugins keep their relative order at the end.
    pub fn import_load_order(&mut self, load_order_file: &Path) {
        let ordering = self.parse_load_order_file(load_order_file);
        if ordering.is_empty() {
            return;
        }
        let index: HashMap<String, usize> =
            ordering.iter().enumerate().map(|(i, name)| (name.to_lowercase(), i)).collect();
        self.plugins.sort_by_key(|p| index.get(&p.plugin_name.to_lowercase()).copied().unwrap_or(ordering.len()));
        for (i, plugin) in self.plugins.iter_mut().enumerate() {
            plugin.load_order_index = i;
        }
        self.invalidate_cache();
        self.maybe_run_auto_scan();
    }

    fn parse_load_order_file(&mut self, path: &Path) -> Vec<String> {
        let Ok(bytes) = source_vfs::read(path) else {
            self.log.push(format!("WARNING: load order file not readable: {}", path.display()));
            return Vec::new();
        };
        String::from_utf8_lossy(&bytes)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| line.strip_prefix('*').map_or(line, str::trim).to_owned())
            .filter(|line| !line.is_empty())
            .collect()
    }

    fn load_master(&mut self, master_name: &str, game: &str, seen: &mut HashSet<String>, source_dir: Option<&Path>) {
        let wanted = master_name.to_lowercase();
        if self.plugins.iter().any(|p| p.plugin_name.to_lowercase() == wanted) {
            return;
        }
        let Some(candidate) = self.resolve_master_path(master_name, game, source_dir) else {
            self.log.push(format!("WARNING: Master not found in game data dir: {master_name} (game={game})"));
            return;
        };
        if self.load_inner(&candidate, Some(game), Some(true), seen).is_err() {
            self.log.push(format!("ERROR: Failed to load master {master_name} [exc RuntimeError]"));
        }
    }

    fn resolve_master_path(&self, master_name: &str, game: &str, source_dir: Option<&Path>) -> Option<PathBuf> {
        let mut candidates: Vec<PathBuf> = source_dir.map(|dir| dir.join(master_name)).into_iter().collect();
        for search in &self.master_search_paths {
            candidates.push(search.join(master_name));
            candidates.push(search.join("Data").join(master_name));
        }
        if let Some(source) = &self.game_paths {
            let paths = source.game_paths(game);
            if let Some(root) = paths.root_dir.filter(|r| !r.as_os_str().is_empty()) {
                candidates.push(root.join("Data").join(master_name));
                candidates.push(root.join(master_name));
            }
            if let Some(extracted) = paths.extracted_dir.filter(|r| !r.as_os_str().is_empty()) {
                candidates.push(extracted.join(master_name));
            }
            candidates.extend(paths.additional_paths.iter().map(|extra| extra.join(master_name)));
        }
        candidates.into_iter().find(|c| source_vfs::is_file(&c))
    }

    /// Closes `handle`; plugins that list it as a master block the close unless `with_dependents`.
    pub fn close(&mut self, handle: u64, with_dependents: bool) -> EspResult<()> {
        let Some(target) = self.get_by_handle(handle) else {
            return Ok(());
        };
        let target_name = target.plugin_name.clone();
        let dependents: Vec<(u64, String)> = self
            .plugins
            .iter()
            .filter(|p| masters_of(p).contains(&target_name))
            .map(|p| (p.handle, p.plugin_name.clone()))
            .collect();
        if !dependents.is_empty() && !with_dependents {
            let names: Vec<&str> = dependents.iter().map(|(_, name)| name.as_str()).collect();
            return Err(EspError::runtime(format!(
                "Cannot close {target_name}: still required by {}",
                names.join(", ")
            )));
        }
        for (dependent, _) in dependents {
            self.close(dependent, true)?;
        }
        self.plugins.retain(|p| p.handle != handle);
        if self.active_handle == Some(handle) {
            self.active_handle = self.plugins.iter().find(|p| !p.is_master).map(|p| p.handle);
        }
        self.invalidate_cache();
        Ok(())
    }

    pub fn close_all(&mut self) {
        self.plugins.clear();
        self.active_handle = None;
        self.invalidate_cache();
    }

    pub fn plugins(&self) -> &[LoadedPlugin] {
        &self.plugins
    }

    pub fn active(&self) -> Option<&LoadedPlugin> {
        self.get_by_handle(self.active_handle?)
    }

    pub fn set_active(&mut self, handle: u64) {
        if self.plugins.iter().any(|p| p.handle == handle) {
            self.active_handle = Some(handle);
        }
    }

    pub fn get_by_handle(&self, handle: u64) -> Option<&LoadedPlugin> {
        self.plugins.iter().find(|p| p.handle == handle)
    }

    /// Follows a Save As: the plugin now lives at `path` under that file name.
    pub fn set_plugin_path(&mut self, handle: u64, path: PathBuf) {
        if let Some(plugin) = self.plugins.iter_mut().find(|p| p.handle == handle) {
            if let Some(name) = path.file_name() {
                plugin.plugin_name = name.to_string_lossy().into_owned();
            }
            plugin.path = path;
        }
        self.invalidate_cache();
    }

    /// Follows a TES4 master-flag edit made through the header (sets `plugin.is_master`).
    pub fn set_is_master(&mut self, handle: u64, is_master: bool) {
        if let Some(plugin) = self.plugins.iter_mut().find(|p| p.handle == handle) {
            plugin.is_master = is_master;
        }
    }

    pub fn get_by_path(&self, path: &Path) -> Option<&LoadedPlugin> {
        let target = lower_path(&resolve(path));
        self.plugins.iter().find(|p| lower_path(&resolve(&p.path)) == target)
    }

    pub fn get_by_name(&self, name: &str) -> Option<&LoadedPlugin> {
        let target = name.to_lowercase();
        self.plugins.iter().find(|p| p.plugin_name.to_lowercase() == target)
    }

    pub fn patch_handle(&self) -> Option<u64> {
        self.patch
    }

    /// File-relative id -> (origin filename casefolded, object id).
    pub fn form_key(&self, handle: u64, form_id: u32) -> Option<(String, u32)> {
        let plugin = self.get_by_handle(handle)?;
        let masters = masters_of(plugin);
        let index = ((form_id >> 24) & 0xFF) as usize;
        let origin = if index == masters.len() || index == 0xFF {
            &plugin.plugin_name
        } else {
            masters.get(index)?
        };
        Some((origin.to_lowercase(), form_id & 0x00FF_FFFF))
    }

    pub fn local_form_id(&self, handle: u64, key: &(String, u32)) -> Option<u32> {
        let plugin = self.get_by_handle(handle)?;
        let mut names = masters_of(plugin);
        names.push(plugin.plugin_name.clone());
        let index = names.iter().position(|name| name.to_lowercase() == key.0)?;
        Some(((index as u32) << 24) | key.1)
    }

    /// Highest-load-order record for `form_id`. With a `source_handle` the id is re-keyed per plugin and partial
    /// forms are skipped; without one it matches the raw id (collisions across plugins are expected).
    pub fn resolve_form_id(&mut self, form_id: u32, source_handle: Option<u64>) -> EspResult<Option<(u64, RecordSummary)>> {
        if let Some(source_handle) = source_handle {
            let key = self.form_key(source_handle, form_id);
            let source_game = self.get_by_handle(source_handle).map(|p| p.game.clone());
            let (Some(key), Some(source_game)) = (key, source_game) else {
                return Ok(None);
            };
            if form_id == 0 {
                return Ok(None);
            }
            let mut by_load_order: Vec<&LoadedPlugin> = self.plugins.iter().collect();
            by_load_order.sort_by_key(|p| std::cmp::Reverse(p.load_order_index));
            for plugin in by_load_order {
                if plugin.game != source_game {
                    continue;
                }
                let Some(local_id) = self.local_form_id(plugin.handle, &key) else {
                    continue;
                };
                let Ok(Some(record)) = plugin.plugin.record_summary(local_id) else {
                    continue;
                };
                if self.form_key(plugin.handle, record.form_id).as_ref() != Some(&key) {
                    continue;
                }
                if partial_form_hit(&plugin.game, plugin.handle, &record.signature, record.form_id)? {
                    continue;
                }
                return Ok(Some((plugin.handle, record)));
            }
            return Ok(None);
        }
        if let Some(cached) = self.resolve_cache.get(&form_id) {
            return Ok(cached.clone());
        }
        let result = self
            .plugins
            .iter()
            .rev()
            .find_map(|p| p.plugin.record_summary(form_id).ok().flatten().map(|record| (p.handle, record)));
        self.resolve_cache.insert(form_id, result.clone());
        Ok(result)
    }

    /// All `(plugin handle, referencing form id)` pairs for `form_id`.
    pub fn referencing(&self, form_id: u32, source_handle: Option<u64>) -> Vec<(u64, u32)> {
        let source = source_handle.and_then(|h| self.get_by_handle(h));
        let key = source_handle.and_then(|h| self.form_key(h, form_id));
        if source_handle.is_some() && (key.is_none() || source.is_none()) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for plugin in &self.plugins {
            if source.is_some_and(|s| s.game != plugin.game) {
                continue;
            }
            let local_id = match &key {
                Some(key) => self.local_form_id(plugin.handle, key),
                None => Some(form_id),
            };
            let Some(local_id) = local_id else { continue };
            let ids = plugin.plugin.referencing_form_ids(local_id).unwrap_or_default();
            out.extend(ids.into_iter().map(|id| (plugin.handle, id)));
        }
        out
    }

    pub fn referenced(&mut self, form_id: u32) -> Vec<u32> {
        let Ok(Some((handle, _))) = self.resolve_form_id(form_id, None) else {
            return Vec::new();
        };
        self.get_by_handle(handle)
            .and_then(|p| p.plugin.referenced_form_ids(form_id).ok())
            .unwrap_or_default()
    }

    fn payload_hashes(&self, form_id: u32) -> Vec<(u64, String)> {
        self.plugins
            .iter()
            .filter_map(|p| {
                let hash = rt::plugin_handle_record_payload_hash_native(p.handle, form_id).ok()??;
                Some((p.handle, hash))
            })
            .collect()
    }

    /// Compares record bytes across the plugins containing `form_id`.
    pub fn conflict_status(&mut self, form_id: u32) -> ConflictStatus {
        if let Some(cached) = self.conflict_cache.get(&form_id) {
            return *cached;
        }
        let chain = self.payload_hashes(form_id);
        let result = match chain.split_first() {
            None | Some((_, [])) => ConflictStatus::OnlyOne,
            Some(((_, first), rest)) if rest.iter().all(|(_, h)| h == first) => ConflictStatus::Override,
            Some(_) => ConflictStatus::Conflict,
        };
        self.conflict_cache.insert(form_id, result);
        result
    }

    /// `only`, `override`, `winner`, `loser` or `missing` for `handle`'s copy of `form_id`.
    pub fn conflict_role(&self, handle: u64, form_id: u32) -> &'static str {
        let chain = self.payload_hashes(form_id);
        if !chain.iter().any(|(h, _)| *h == handle) {
            return "missing";
        }
        if chain.len() <= 1 {
            return "only";
        }
        if chain[1..].iter().all(|(_, hash)| *hash == chain[0].1) {
            return "override";
        }
        if chain.last().is_some_and(|(h, _)| *h == handle) { "winner" } else { "loser" }
    }

    pub fn invalidate_form_id(&mut self, form_id: u32) {
        self.resolve_cache.remove(&form_id);
        self.conflict_cache.remove(&form_id);
    }

    pub fn invalidate_cache(&mut self) {
        self.resolve_cache.clear();
        self.conflict_cache.clear();
    }

    /// Runs the native cross-plugin scan inline and stores it in `last_conflict_scan`.
    pub fn run_conflict_scan(&mut self) -> EspResult<&ConflictScan> {
        let scan = ConflictScanner.scan(self, None, None)?;
        Ok(self.last_conflict_scan.insert(scan))
    }

    fn maybe_run_auto_scan(&mut self) {
        if !self.auto_scan_conflicts || self.auto_scan_suppress_depth > 0 {
            return;
        }
        if self.plugins.is_empty() {
            self.last_conflict_scan = None;
        } else if let Err(err) = self.run_conflict_scan() {
            self.log.push(format!("ERROR: auto-scan: native conflict scan failed [exc {}]", exc_name(&err)));
        }
    }

    /// Runtime-hazard scan of `handle` (default: the active plugin).
    pub fn scan_runtime_hazards(&self, handle: Option<u64>, profile: &str) -> EspResult<RuntimeHazardReport> {
        let target = match handle {
            Some(handle) => self.get_by_handle(handle),
            None => self.active(),
        }
        .ok_or_else(|| {
            EspError::runtime("No active plugin to scan; pass handle=loaded.handle when scanning a master")
        })?;
        scan_runtime_hazards_handle(target.handle, &target.plugin_name, &target.game.to_lowercase(), profile)
    }
}

fn masters_of(plugin: &LoadedPlugin) -> Vec<String> {
    plugin.plugin.masters().unwrap_or_default()
}

/// True when the schema names a "Partial Form" record flag and the record has it set.
pub(crate) fn partial_form_hit(game: &str, handle: u64, signature: &str, form_id: u32) -> EspResult<bool> {
    let schema = get_schema(game)?;
    let bits: Vec<u32> = schema
        .record(signature)
        .and_then(|spec| spec.record_flags.as_ref())
        .map(|flags| flags.bits.iter().filter(|b| b.name.to_lowercase() == "partial form").map(|b| b.bit).collect())
        .unwrap_or_default();
    if bits.is_empty() {
        return Ok(false);
    }
    let flags = rt::plugin_handle_record_flags_native(handle, form_id)?.unwrap_or(0);
    Ok(bits.iter().any(|bit| flags & (1 << bit) != 0))
}

fn order_plugins(mut candidates: Vec<PathBuf>, ordering: Option<&[String]>) -> Vec<PathBuf> {
    let name = |p: &PathBuf| p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    match ordering {
        Some(ordering) => {
            let index: HashMap<String, usize> =
                ordering.iter().enumerate().map(|(i, n)| (n.to_lowercase(), i)).collect();
            candidates.sort_by_key(|p| (index.get(&name(p)).copied().unwrap_or(ordering.len()), name(p)));
        }
        None => candidates.sort_by_key(|p| {
            let is_esm = p.extension().is_some_and(|e| e.eq_ignore_ascii_case("esm"));
            (u8::from(!is_esm), name(p))
        }),
    }
    candidates
}
