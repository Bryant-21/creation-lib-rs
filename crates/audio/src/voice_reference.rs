//! Voice-line reference indexing for Bethesda dialogue archives. The ESP-side SQLite index builder/reader is injected
//! through [`VoiceIndexBackend`] so this crate does not depend on the ESP parser.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use mk_core::game_profiles::get_profile;

const ARCHIVE_EXTS: [&str; 2] = ["ba2", "bsa"];
const CACHE_VERSION: u32 = 2;

const VOICE_LANGUAGE_CODES: [(&str, &str); 10] = [
    ("English", "en"),
    ("German", "de"),
    ("Spanish", "es"),
    ("French", "fr"),
    ("Italian", "it"),
    ("Japanese", "ja"),
    ("Korean", "ko"),
    ("Polish", "pl"),
    ("Russian", "ru"),
    ("Chinese", "zh"),
];

pub type ProgressCallback<'a> = Option<&'a mut dyn FnMut(usize, usize, &str)>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VoiceLine {
    pub game: String,
    pub plugin: String,
    pub info_form_id: String,
    pub response_number: i64,
    pub response_text: String,
    pub response_filename: String,
    pub voice_type: String,
    pub characters: Vec<String>,
    pub archive_path: String,
    pub member_path: String,
    pub topic_form_id: String,
    pub topic_text: String,
}

impl VoiceLine {
    pub fn available(&self) -> bool {
        !self.archive_path.is_empty() && !self.member_path.is_empty()
    }

    pub fn group_label(&self) -> String {
        if !self.characters.is_empty() {
            self.characters.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
        } else if !self.voice_type.is_empty() {
            self.voice_type.clone()
        } else {
            "Unknown Voice".to_string()
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "game": self.game, "plugin": self.plugin, "info_form_id": self.info_form_id,
            "response_number": self.response_number, "response_text": self.response_text,
            "response_filename": self.response_filename, "voice_type": self.voice_type,
            "characters": self.characters, "archive_path": self.archive_path,
            "member_path": self.member_path, "topic_form_id": self.topic_form_id,
            "topic_text": self.topic_text, "available": self.available(),
            "group_label": self.group_label(),
        })
    }

    pub fn from_json(data: &Value) -> Self {
        let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let characters = data
            .get("characters")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>())
            .unwrap_or_default();
        Self {
            game: text("game"),
            plugin: text("plugin"),
            info_form_id: text("info_form_id"),
            response_number: data.get("response_number").and_then(Value::as_i64).unwrap_or(0),
            response_text: text("response_text"),
            response_filename: text("response_filename"),
            voice_type: text("voice_type"),
            characters: clean_character_names(characters),
            archive_path: text("archive_path"),
            member_path: text("member_path"),
            topic_form_id: text("topic_form_id"),
            topic_text: text("topic_text"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VoiceReferenceIndex {
    pub game: String,
    pub language: String,
    pub data_dir: String,
    pub strings_dir: String,
    pub plugin_paths: Vec<String>,
    pub archive_paths: Vec<String>,
    pub lines: Vec<VoiceLine>,
    pub cache_key: String,
}

impl VoiceReferenceIndex {
    pub fn to_json(&self) -> Value {
        json!({
            "game": self.game, "language": self.language, "data_dir": self.data_dir,
            "strings_dir": self.strings_dir, "plugin_paths": self.plugin_paths,
            "archive_paths": self.archive_paths, "cache_key": self.cache_key,
            "lines": self.lines.iter().map(VoiceLine::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(data: &Value) -> Self {
        let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let strings = |key: &str| {
            data.get(key)
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default()
        };
        Self {
            game: text("game"),
            language: text("language"),
            data_dir: text("data_dir"),
            strings_dir: text("strings_dir"),
            plugin_paths: strings("plugin_paths"),
            archive_paths: strings("archive_paths"),
            cache_key: text("cache_key"),
            lines: data
                .get("lines")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(VoiceLine::from_json).collect())
                .unwrap_or_default(),
        }
    }
}

pub trait VoiceIndexBackend {
    /// Build (or reuse) the index at `db_path`; true if an existing index was reused.
    #[allow(clippy::too_many_arguments)]
    fn build_index(
        &self,
        db_path: &Path,
        game: &str,
        data_dir: &Path,
        strings_dir: &Path,
        language: &str,
        cache_key: &str,
        plugin_paths: &[String],
        archive_paths: &[String],
        force: bool,
    ) -> Result<bool, String>;

    fn read_index(&self, db_path: &Path) -> Result<Vec<VoiceLine>, String>;
}

fn read_lines(backend: &dyn VoiceIndexBackend, db_path: &Path) -> Result<Vec<VoiceLine>, String> {
    let mut lines = backend.read_index(db_path)?;
    for line in &mut lines {
        line.characters = clean_character_names(std::mem::take(&mut line.characters));
    }
    Ok(lines)
}

fn has_ext(path: &Path, exts: &[&str]) -> bool {
    path.extension().is_some_and(|e| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn lower_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().to_lowercase()
}

/// Official master plugins (ESMs) in a Data directory, the game's primary master first.
pub fn discover_official_plugins(data_dir: &Path, game: &str) -> Result<Vec<PathBuf>, String> {
    let Ok(read) = fs::read_dir(data_dir) else { return Ok(Vec::new()) };
    let profile = get_profile(game).ok_or_else(|| format!("Unknown game: {game}"))?;
    let mut plugins: Vec<PathBuf> = read
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| source_vfs::is_file(&p) && has_ext(p, &["esm"]))
        .collect();
    let master = profile.master_esm.map(str::to_lowercase);
    plugins.sort_by_key(|p| (master.as_deref() != Some(lower_name(p).as_str()), lower_name(p)));
    Ok(plugins)
}

/// `voices_<xx>` / `voice_<xx>` plus optional digits at the end of a stem; None if untagged.
fn voice_language_tag(stem: &str) -> Option<String> {
    let lower = stem.to_lowercase();
    let digits_trimmed = lower.trim_end_matches(|c: char| c.is_ascii_digit());
    let code = digits_trimmed.get(digits_trimmed.len().checked_sub(2)?..)?;
    let before = &digits_trimmed[..digits_trimmed.len() - 2];
    let underscore = before.strip_suffix('_')?;
    (underscore.ends_with("voices") || underscore.ends_with("voice"))
        .then(|| code.to_string())
        .filter(|c| c.chars().all(|ch| ch.is_ascii_lowercase()))
}

pub fn discover_archives(data_dir: &Path, language: &str) -> Vec<PathBuf> {
    let Ok(read) = fs::read_dir(data_dir) else { return Vec::new() };
    let wanted = VOICE_LANGUAGE_CODES.iter().find(|(l, _)| *l == language).map_or("en", |(_, c)| *c);
    let mut archives: Vec<PathBuf> = read
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| source_vfs::is_file(&p) && has_ext(p, &ARCHIVE_EXTS))
        .filter(|p| {
            let stem = p.file_stem().unwrap_or_default().to_string_lossy();
            voice_language_tag(&stem).is_none_or(|code| code == wanted)
        })
        .collect();
    archives.sort_by_key(|p| lower_name(p));
    archives
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

struct ResolvedInputs {
    root: PathBuf,
    strings_dir: PathBuf,
    plugins: Vec<PathBuf>,
    archives: Vec<PathBuf>,
}

pub struct VoiceReferenceRequest<'a> {
    pub game: &'a str,
    pub data_dir: &'a Path,
    pub strings_dir: Option<&'a Path>,
    pub db_dir: Option<&'a Path>,
    pub language: &'a str,
    pub plugin_paths: Option<&'a [PathBuf]>,
    pub archive_paths: Option<&'a [PathBuf]>,
}

impl<'a> VoiceReferenceRequest<'a> {
    pub fn new(game: &'a str, data_dir: &'a Path) -> Self {
        Self { game, data_dir, strings_dir: None, db_dir: None, language: "English", plugin_paths: None, archive_paths: None }
    }

    fn resolve(&self) -> Result<ResolvedInputs, String> {
        if get_profile(self.game).is_none() {
            return Err(format!("Unsupported game: {}", self.game));
        }
        let root = absolute(self.data_dir);
        let strings_dir = self.strings_dir.map_or_else(|| root.join("Strings"), absolute);
        let existing = |paths: Vec<PathBuf>| paths.into_iter().map(|p| absolute(&p)).filter(|p| source_vfs::is_file(&p)).collect();
        let plugins = match self.plugin_paths {
            Some(p) if !p.is_empty() => existing(p.to_vec()),
            _ => existing(if source_vfs::is_dir(&root) { discover_official_plugins(&root, self.game)? } else { Vec::new() }),
        };
        let archives = match self.archive_paths {
            Some(a) if !a.is_empty() => existing(a.to_vec()),
            _ => existing(discover_archives(&root, self.language)),
        };
        Ok(ResolvedInputs { root, strings_dir, plugins, archives })
    }
}

fn index_of(request: &VoiceReferenceRequest, inputs: &ResolvedInputs, lines: Vec<VoiceLine>, cache_key: String) -> VoiceReferenceIndex {
    let strings = |paths: &[PathBuf]| paths.iter().map(|p| p.display().to_string()).collect();
    VoiceReferenceIndex {
        game: request.game.to_string(),
        language: request.language.to_string(),
        data_dir: inputs.root.display().to_string(),
        strings_dir: inputs.strings_dir.display().to_string(),
        plugin_paths: strings(&inputs.plugins),
        archive_paths: strings(&inputs.archives),
        lines,
        cache_key,
    }
}

/// Build or load a voice reference index for one game. The SQLite path needs `db_dir`; the JSON
/// cache is only read as a fallback when the native build fails.
pub fn build_voice_reference(
    request: &VoiceReferenceRequest,
    backend: &dyn VoiceIndexBackend,
    force: bool,
    mut progress: ProgressCallback,
) -> Result<VoiceReferenceIndex, String> {
    let inputs = request.resolve()?;
    if !source_vfs::is_dir(&inputs.root) {
        return Err(format!("Data directory not found: {}", inputs.root.display()));
    }
    let cache_key = build_cache_key(request.game, &inputs, request.language)?;
    let cache_path = json_fallback_path(request.db_dir, request.game, &cache_key);
    let native_error = match sqlite_db_path(request.db_dir, request.game) {
        Some(sqlite) => {
            if let Some(cb) = progress.as_mut() {
                cb(0, 1, "Building native SQLite voice reference");
            }
            let to_strings = |paths: &[PathBuf]| paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>();
            let built = backend
                .build_index(
                    &sqlite,
                    request.game,
                    &inputs.root,
                    &inputs.strings_dir,
                    request.language,
                    &cache_key,
                    &to_strings(&inputs.plugins),
                    &to_strings(&inputs.archives),
                    force,
                )
                .and_then(|_| read_lines(backend, &sqlite));
            match built {
                Ok(lines) => {
                    if let Some(cb) = progress.as_mut() {
                        cb(1, 1, &format!("Indexed {} voice lines", lines.len()));
                    }
                    return Ok(index_of(request, &inputs, lines, cache_key));
                }
                Err(e) => {
                    log::warn!("Native SQLite voice reference build failed: {e}");
                    e
                }
            }
        }
        None => "native voice reference build requires db_dir for the SQLite cache".to_string(),
    };

    if let Some(path) = cache_path.filter(|p| !force && source_vfs::is_file(&p)) {
        match read_json_cache(&path) {
            Some(cached) if cached.cache_key == cache_key => {
                if let Some(cb) = progress.as_mut() {
                    cb(1, 1, "Loaded cached voice reference");
                }
                return Ok(cached);
            }
            _ => log::warn!("Ignoring stale voice reference cache: {}", path.display()),
        }
    }
    Err(native_error)
}

fn read_json_cache(path: &Path) -> Option<VoiceReferenceIndex> {
    let value: Value = serde_json::from_str(&source_vfs::read_to_string(path).ok()?).ok()?;
    Some(VoiceReferenceIndex::from_json(&value))
}

pub fn voice_reference_sqlite_cache_path(request: &VoiceReferenceRequest) -> Result<Option<PathBuf>, String> {
    let inputs = request.resolve()?;
    Ok(if source_vfs::is_dir(&inputs.root) { sqlite_db_path(request.db_dir, request.game) } else { None })
}

pub fn load_cached_voice_reference(
    request: &VoiceReferenceRequest,
    backend: &dyn VoiceIndexBackend,
) -> Result<Option<VoiceReferenceIndex>, String> {
    let inputs = request.resolve()?;
    if !source_vfs::is_dir(&inputs.root) {
        return Ok(None);
    }
    let cache_key = build_cache_key(request.game, &inputs, request.language)?;
    let sqlite = sqlite_db_path(request.db_dir, request.game).filter(|p| source_vfs::is_file(&p));
    let sqlite = sqlite.or_else(|| legacy_sqlite_fallback_path(request.db_dir, request.game));
    if let Some(path) = sqlite {
        let mut lines = read_lines(backend, &path)?;
        rebase_archive_paths(&mut lines, &inputs.root, &inputs.archives);
        return Ok(Some(index_of(request, &inputs, lines, cache_key)));
    }
    if let Some(path) = json_fallback_path(request.db_dir, request.game, &cache_key).filter(|p| source_vfs::is_file(&p)) {
        let text = source_vfs::read_to_string(&path).map_err(|e| e.to_string())?;
        let value: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let mut cached = VoiceReferenceIndex::from_json(&value);
        if cached.cache_key == cache_key {
            rebase_archive_paths(&mut cached.lines, &inputs.root, &inputs.archives);
            return Ok(Some(cached));
        }
    }
    Ok(None)
}

pub fn read_voice_lines(db_path: &Path, backend: &dyn VoiceIndexBackend) -> Result<Vec<VoiceLine>, String> {
    if !source_vfs::is_file(&db_path) {
        return Err(format!("Voice reference database not found: {}", db_path.display()));
    }
    read_lines(backend, db_path)
}

fn line_search_text(line: &VoiceLine) -> String {
    let mut parts = vec![
        &line.plugin, &line.info_form_id, &line.response_filename, &line.response_text,
        &line.voice_type, &line.topic_form_id, &line.topic_text,
    ];
    parts.extend(&line.characters);
    parts.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ").to_lowercase()
}

pub fn search_voice_lines<'a>(
    index: &'a VoiceReferenceIndex,
    query: &str,
    group: &str,
    available_only: bool,
) -> Vec<&'a VoiceLine> {
    let needle = query.trim().to_lowercase();
    let group_key = group.trim().to_lowercase();
    index
        .lines
        .iter()
        .filter(|l| !available_only || l.available())
        .filter(|l| group_key.is_empty() || l.group_label().to_lowercase() == group_key)
        .filter(|l| needle.is_empty() || line_search_text(l).contains(&needle))
        .collect()
}

pub fn extract_voice_line(line: &VoiceLine, output_dir: &Path, preserve_tree: bool) -> Result<PathBuf, String> {
    if !line.available() {
        return Err("Voice line has no matching archive member".into());
    }
    let out_dir = absolute(output_dir);
    fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let target = if preserve_tree {
        line.member_path.split('/').fold(out_dir, |dir, part| dir.join(part))
    } else {
        out_dir.join(line.member_path.rsplit(['/', '\\']).next().unwrap_or(&line.member_path))
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if !source_vfs::is_file(&Path::new(&line.archive_path)) {
        return Err(format!("Archive not found: {}", line.archive_path));
    }
    let data = bsarchive_native::archive_api::extract_one_impl(Path::new(&line.archive_path), &line.member_path)
        .map_err(|e| format!("Archive member not found: {} ({e})", line.member_path))?;
    fs::write(&target, data).map_err(|e| e.to_string())?;
    Ok(target)
}

/// Re-point stored archive paths at this machine's archives (matched by file name); a name the
/// caller does not have is reported under the local data directory.
pub fn rebase_archive_paths(lines: &mut [VoiceLine], data_dir: &Path, archives: &[PathBuf]) {
    let by_name: BTreeMap<String, String> =
        archives.iter().map(|p| (lower_name(p), p.display().to_string())).collect();
    let mut resolved: BTreeMap<String, String> = BTreeMap::new();
    for line in lines {
        if line.archive_path.is_empty() {
            continue;
        }
        let replacement = resolved.entry(line.archive_path.clone()).or_insert_with(|| {
            let name = line.archive_path.replace('\\', "/");
            let name = name.rsplit('/').next().unwrap_or_default();
            by_name
                .get(&name.to_lowercase())
                .cloned()
                .unwrap_or_else(|| data_dir.join(name).display().to_string())
        });
        line.archive_path = replacement.clone();
    }
}

/// ASCII-only JSON: non-ASCII becomes \uXXXX (surrogate pairs above the BMP).
fn escape_non_ascii(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

fn file_fingerprint(path: &Path) -> Result<Value, String> {
    let meta = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Ok(json!({ "path": path.display().to_string(), "size": meta.len(), "mtime_ns": mtime_ns as u64 }))
}

fn build_cache_key(game: &str, inputs: &ResolvedInputs, language: &str) -> Result<String, String> {
    let fingerprints = |paths: &[PathBuf]| paths.iter().map(|p| file_fingerprint(p)).collect::<Result<Vec<_>, _>>();
    let payload: BTreeMap<&str, Value> = BTreeMap::from([
        ("version", json!(CACHE_VERSION)),
        ("game", json!(game)),
        ("data_dir", json!(inputs.root.display().to_string())),
        ("strings_dir", json!(inputs.strings_dir.display().to_string())),
        ("language", json!(language)),
        ("plugins", Value::Array(fingerprints(&inputs.plugins)?)),
        ("archives", Value::Array(fingerprints(&inputs.archives)?)),
    ]);
    let body = compact_sorted_json(&Value::Object(payload.into_iter().map(|(k, v)| (k.to_string(), v)).collect()));
    Ok(hex(&Sha1::digest(escape_non_ascii(&body).as_bytes())))
}

fn compact_sorted_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let items: Vec<String> = sorted
                .into_iter()
                .map(|(k, v)| format!("{}:{}", Value::String(k.clone()), compact_sorted_json(v)))
                .collect();
            format!("{{{}}}", items.join(","))
        }
        Value::Array(items) => format!("[{}]", items.iter().map(compact_sorted_json).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn safe_game(game: &str) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for ch in game.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-') {
            out.push(ch);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    out
}

fn json_fallback_path(db_dir: Option<&Path>, game: &str, cache_key: &str) -> Option<PathBuf> {
    db_dir.map(|d| d.join("voice_reference").join(format!("{}_{cache_key}.json", safe_game(game))))
}

fn sqlite_db_path(db_dir: Option<&Path>, game: &str) -> Option<PathBuf> {
    db_dir.map(|d| d.join(format!("{}_voice_reference.db", safe_game(game))))
}

fn legacy_sqlite_fallback_path(db_dir: Option<&Path>, game: &str) -> Option<PathBuf> {
    let dir = db_dir?.join("voice_reference");
    let prefix = format!("{}_", safe_game(game));
    fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with(&prefix) && name.ends_with(".sqlite") && source_vfs::is_file(&e.path())
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

/// Drops names that are garbled (replacement chars, control chars, mostly `?`) or symbol-only stubs.
pub fn clean_character_names(names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        .filter_map(|raw| {
            let name = raw.trim().to_string();
            if name.is_empty() || name.contains('\u{fffd}') || name.chars().any(is_control_category) {
                return None;
            }
            let questions = name.matches('?').count();
            let length = name.chars().count();
            if questions >= 3 || (questions > 0 && questions as f64 / length.max(1) as f64 > 0.25) {
                return None;
            }
            if length <= 6 && !name.chars().any(char::is_alphabetic) {
                return None;
            }
            Some(name)
        })
        .collect()
}

fn is_control_category(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}' | '\u{e000}'..='\u{f8ff}')
}
