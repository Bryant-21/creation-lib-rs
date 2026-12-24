use crate::error::{Error, Result};
use crate::executables::{identity, local_mod_target, resolve};
use crate::fs::{reject_links, relative_path};
use crate::ini::{Ini, IniOptions};
use crate::nexus::nexus_game_domain;
use crate::op::CancelToken;
use crate::profile_state::read_text;
use crate::text::fold;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const METADATA_LIMIT: u64 = 8 * 1024 * 1024;
const REPARSE_POINT: u32 = 0x400;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedMod {
    pub id: String,
    pub name: String,
    pub source: String,
    pub kind: String,
    pub enabled: bool,
    pub group: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub nexus_game: String,
    #[serde(default)]
    pub nexus_mod_id: u64,
    #[serde(default)]
    pub nexus_file_id: u64,
    #[serde(default)]
    pub tags: String,
    #[serde(default)]
    pub categories: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedProfile {
    pub id: String,
    pub name: String,
    pub source: String,
    pub mods: Vec<ImportedMod>,
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedSource {
    pub name: String,
    pub alias: String,
    pub target: String,
    pub source: String,
    pub status: String,
    pub can_use_target: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportPreview {
    pub root: String,
    pub mods_root: String,
    pub profiles_root: String,
    pub game: String,
    pub profiles: Vec<ImportedProfile>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub configuration: Value,
    #[serde(default)]
    pub linked_sources: Vec<LinkedSource>,
    #[serde(default)]
    pub inventory: Vec<ImportedMod>,
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn read(path: &Path) -> Result<String> {
    read_text(path, METADATA_LIMIT)
}

/// Decodes `"…"` quoting, `@ByteArray(…)` and doubled backslashes as MO2 writes them.
pub fn qt_string(raw: &str) -> String {
    let mut raw = raw.trim().trim_matches('"').to_string();
    if raw.starts_with("@ByteArray(") && raw.ends_with(')') {
        let chars: Vec<char> = raw[11..raw.len() - 1].chars().collect();
        let mut decoded = String::new();
        let mut index = 0;
        while index < chars.len() {
            if chars[index] == '\\'
                && chars.get(index + 1) == Some(&'x')
                && chars.get(index + 2).is_some_and(|c| c.is_ascii_hexdigit())
            {
                let mut value = chars[index + 2].to_digit(16).expect("hex digit checked");
                index += 3;
                if chars.get(index).is_some_and(|c| c.is_ascii_hexdigit()) {
                    value = value * 16 + chars[index].to_digit(16).expect("hex digit checked");
                    index += 1;
                }
                decoded.push(char::from_u32(value).expect("two hex digits are a scalar value"));
            } else {
                decoded.push(chars[index]);
                index += 1;
            }
        }
        raw = if decoded.chars().all(|c| c as u32 <= 255) {
            String::from_utf8(decoded.chars().map(|c| c as u8).collect()).unwrap_or(decoded)
        } else {
            decoded
        };
    }
    raw.replace("\\\\", "\\")
}

/// A missing file reads as an empty configuration.
pub fn read_ini(path: &Path) -> Result<Ini> {
    reject_links(path)?;
    if !path.is_file() {
        return Ok(Ini::default());
    }
    Ini::parse(&read(path)?, IniOptions::read_string(false, false))
        .map_err(|error| Error::invalid(format!("Cannot parse MO2 INI {}: {error}", path.display())))
}

pub fn section(config: &Ini, name: &str) -> BTreeMap<String, String> {
    config
        .items(name)
        .map(|items| items.into_iter().collect())
        .unwrap_or_default()
}

/// `(?i)(api[_-]?key|password|access[_-]?token|nxm://)`; Python's ignore-case also equates
/// dotted/dotless I, long S and the Kelvin sign with ASCII letters.
fn credential_bearing(value: &str) -> bool {
    let folded: String = value
        .chars()
        .map(|c| match c {
            '\u{130}' | '\u{131}' => 'i',
            '\u{17f}' => 's',
            '\u{212a}' => 'k',
            c => c.to_lowercase().next().unwrap_or(c),
        })
        .collect();
    let followed = |word: &str, tail: &str| {
        folded.match_indices(word).any(|(index, _)| {
            let rest = &folded[index + word.len()..];
            rest.strip_prefix(['_', '-']).unwrap_or(rest).starts_with(tail)
        })
    };
    folded.contains("password")
        || folded.contains("nxm://")
        || followed("api", "key")
        || followed("access", "token")
}

pub fn configuration(
    config: &Ini,
    root: &Path,
    base: &Path,
    mods: &Path,
    profiles: &Path,
) -> Value {
    let general = section(config, "General");
    let settings = section(config, "Settings");
    let mut paths = json!({"instance":text(root),"base_directory":text(base),"mod_directory":text(mods),"profiles_directory":text(profiles)});
    for key in [
        "download_directory",
        "overwrite_directory",
        "cache_directory",
    ] {
        if let Some(value) = settings.get(key) {
            paths[key] = qt_string(value).replace("%BASE_DIR%", &text(base)).into();
        }
    }
    let mut game = json!({});
    for key in ["gamename", "gamepath", "game_edition", "selected_profile"] {
        if let Some(value) = general.get(key) {
            game[key] = qt_string(value).into();
        }
    }
    let mut preferences = json!({});
    for key in [
        "enable_mods_after_install",
        "skip_file_suffixes",
        "skip_directories",
        "archive_parsing_experimental",
        "force_enable_core_files",
    ] {
        if let Some(value) = settings.get(key) {
            preferences[key] = qt_string(value).into();
        }
    }
    let mut executables = BTreeMap::<u32, Value>::new();
    for (name, raw) in section(config, "customExecutables") {
        let Some((index, key)) = name.split_once(['\\', '/']) else {
            continue;
        };
        if index.is_empty()
            || index.len() > 4
            || index.starts_with('0')
            || !index.bytes().all(|v| v.is_ascii_digit())
            || ![
                "title",
                "binary",
                "arguments",
                "workingdirectory",
                "hide",
                "toolbar",
                "steamappid",
            ]
            .contains(&key)
        {
            continue;
        }
        let mut value = qt_string(&raw);
        if credential_bearing(&value) {
            value = "[credential-bearing command field omitted]".into();
        }
        executables
            .entry(index.parse().expect("digits checked"))
            .or_insert_with(|| json!({}))[key] = value.into();
    }
    json!({"game":game,"paths":paths,"preferences":preferences,"executables":executables.into_values().collect::<Vec<_>>(),"executable_launching":false})
}

/// An existing absolute, link-free folder, resolved.
pub fn ordinary_source(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    reject_links(&path)?;
    if !path.exists() {
        return Err(Error::invalid(format!(
            "Approved source folder is missing: {}",
            path.display()
        )));
    }
    if !path.is_dir() {
        return Err(Error::invalid(format!(
            "Approved source path is not a directory: {}",
            path.display()
        )));
    }
    Ok(resolve(&path)?)
}

#[derive(Clone)]
struct ModMetadata {
    version: String,
    category: String,
    notes: String,
    nexus_game: String,
    nexus_mod_id: u64,
    nexus_file_id: u64,
    tags: String,
    categories: Vec<String>,
}

fn metadata(
    folder: Option<&PathBuf>,
    config: &Ini,
    categories: &BTreeMap<String, String>,
) -> Result<ModMetadata> {
    let general = match folder {
        Some(folder) => section(&read_ini(&folder.join("meta.ini"))?, "General"),
        None => BTreeMap::new(),
    };
    let get = |name: &str| general.get(name).map(String::as_str).unwrap_or_default();
    let identifier = |key: &str| {
        let value = get(key);
        if !value.is_empty()
            && value.len() <= 12
            && !value.starts_with('0')
            && value.bytes().all(|v| v.is_ascii_digit())
        {
            value.parse::<u64>().expect("twelve digits fit u64")
        } else {
            0
        }
    };
    let mut seen = BTreeSet::new();
    let mut values = Vec::new();
    // meta.ini stores the ids quoted (`category="37,"`); ids missing from categories.dat are dropped.
    for raw in qt_string(get("category")).split(',').map(str::trim) {
        let Some(value) = categories.get(raw).map(String::as_str) else {
            continue;
        };
        if seen.insert(value) {
            values.push(value.to_owned());
        }
    }
    if values.len() > 32 || values.iter().any(|v| v.chars().count() > 200) {
        return Err(Error::invalid(
            "Mod metadata exceeds its 32-category assignment limit.",
        ));
    }
    let instance = section(config, "General");
    let game = general
        .get("gamename")
        .or_else(|| instance.get("gamename"))
        .map(String::as_str)
        .unwrap_or_default();
    Ok(ModMetadata {
        version: get("version").into(),
        category: values.first().cloned().unwrap_or_default(),
        notes: get("notes").into(),
        nexus_game: nexus_game_domain(game),
        nexus_mod_id: identifier("modid"),
        nexus_file_id: identifier("fileid"),
        tags: get("tags").into(),
        categories: values,
    })
}

fn imported(
    metadata: ModMetadata,
    id: String,
    name: &str,
    source: String,
    kind: &str,
    enabled: bool,
    group: &str,
) -> ImportedMod {
    ImportedMod {
        id,
        name: name.into(),
        source,
        kind: kind.into(),
        enabled,
        group: group.into(),
        version: metadata.version,
        category: metadata.category,
        notes: metadata.notes,
        nexus_game: metadata.nexus_game,
        nexus_mod_id: metadata.nexus_mod_id,
        nexus_file_id: metadata.nexus_file_id,
        tags: metadata.tags,
        categories: metadata.categories,
    }
}

fn is_link(info: &std::fs::Metadata) -> bool {
    let link = info.file_type().is_symlink();
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        link | (info.file_attributes() & REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    {
        link
    }
}

fn os_message(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.rfind(" (os error") {
        Some(index) => text[..index].to_owned(),
        None => text,
    }
}

fn link_target(folder: &Path) -> std::io::Result<String> {
    let raw = std::fs::read_link(folder)?.to_string_lossy().into_owned();
    let raw = if let Some(rest) = raw.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{rest}")
    } else if let Some(rest) = raw.strip_prefix("\\\\?\\").or_else(|| raw.strip_prefix("\\??\\")) {
        rest.to_owned()
    } else {
        raw
    };
    let value = PathBuf::from(raw);
    let value = if value.is_absolute() {
        value
    } else {
        folder.parent().expect("mod folder has a parent").join(value)
    };
    Ok(text(&std::path::absolute(value)?))
}

fn linked(folder: &Path, mappings: &BTreeMap<String, String>) -> Result<LinkedSource> {
    let mut target = String::new();
    let mut available = false;
    let mut status = "Cannot read link target".to_string();
    let result = (|| -> Result<()> {
        target = link_target(folder)?;
        if target.starts_with("\\\\") || !local_mod_target(Path::new(&target))? {
            status = "Network target requires an explicit source mapping".into();
            return Ok(());
        }
        match ordinary_source(Path::new(&target)) {
            Ok(_) => {
                available = true;
                status = "Source approval required".into();
            }
            Err(Error::Invalid(message)) => {
                status = if message.starts_with("Approved source folder is missing:") {
                    "Missing target".into()
                } else {
                    message
                };
            }
            Err(other) => return Err(other),
        }
        Ok(())
    })();
    match result {
        Ok(()) => {}
        Err(Error::Io(error)) => {
            status = format!("Cannot read link target: {}", os_message(&error));
        }
        Err(other) => return Err(other),
    }
    let alias = text(&std::path::absolute(folder)?);
    let source = match mappings.get(&fold(&alias)).filter(|v| !v.is_empty()) {
        Some(mapped) => text(&ordinary_source(Path::new(mapped))?),
        None => String::new(),
    };
    if !source.is_empty() {
        status = "Approved read-only source mapping".into();
    }
    Ok(LinkedSource {
        name: name(folder),
        alias,
        target,
        source,
        status,
        can_use_target: available,
    })
}

fn file_count(folder: &Path) -> usize {
    let (mut count, mut pending) = (0, vec![folder.to_path_buf()]);
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(entry.path()),
                Ok(kind) if kind.is_file() => count += 1,
                _ => {}
            }
        }
    }
    count
}

fn setting(raw: &str, base: &Path, root: &Path) -> Result<PathBuf> {
    let mut raw = qt_string(raw).replace('\\', "/");
    let replacement = text(base).replace('\\', "/");
    let mut cursor = 0;
    while let Some(offset) = raw[cursor..].to_ascii_lowercase().find("%base_dir%") {
        let index = cursor + offset;
        raw.replace_range(index..index + 10, &replacement);
        cursor = index + replacement.len();
    }
    if raw.contains('%') || raw.starts_with('@') {
        return Err(Error::invalid(format!("Unresolved MO2 path setting: {raw}")));
    }
    let path = PathBuf::from(raw);
    let path = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    reject_links(&path)?;
    Ok(resolve(&path)?)
}

fn same_folder(a: &str, b: &Path) -> bool {
    let trim = |v: &str| fold(v.replace('\\', "/").trim_end_matches('/'));
    trim(a) == trim(&text(b))
}

/// The folder holding ModOrganizer.ini and categories.dat for an instance whose base folder
/// (mods, profiles, overwrite) is `root`. MO2 keeps both in `<appdata>/<instance name>` when the
/// base directory is relocated.
pub fn config_folder(root: &Path, appdata: &Path) -> Result<PathBuf> {
    if root.join("ModOrganizer.ini").is_file() {
        return Ok(root.to_owned());
    }
    let mut matches = Vec::new();
    if appdata.is_dir() {
        for entry in std::fs::read_dir(appdata)? {
            let folder = entry?.path();
            let ini = folder.join("ModOrganizer.ini");
            if !ini.is_file() {
                continue;
            }
            let config = read_ini(&ini)?;
            let base = qt_string(&config.get("Settings", "base_directory").unwrap_or_default());
            if !base.is_empty() && same_folder(&base, root) {
                matches.push(folder);
            }
        }
    }
    matches.sort_by_key(|v| fold(&name(v)));
    if matches.len() > 1 {
        let own = fold(&name(root));
        if let Some(found) = matches.iter().find(|v| fold(&name(v)) == own) {
            return Ok(found.clone());
        }
    }
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(Error::invalid(format!(
            "No ModOrganizer.ini in {} and no MO2 instance under {} uses it as its base directory. Choose ModOrganizer.ini or the instance folder.",
            root.display(),
            appdata.display()
        ))),
        _ => Err(Error::invalid(format!(
            "{} is the base directory of several MO2 instances ({}). Choose the ModOrganizer.ini of the one to import.",
            root.display(),
            matches.iter().map(|v| name(v)).collect::<Vec<_>>().join(", ")
        ))),
    }
}

fn global_appdata() -> Result<PathBuf> {
    Ok(PathBuf::from(crate::runtime_windows::runtime_known_folder(
        "F1B32785-6FBA-4FCF-9D55-7B8E7F157091",
    )?)
    .join("ModOrganizer"))
}

/// `mappings` are approved `alias folder -> source folder` pairs for linked mod folders.
pub fn inspect(
    path: &Path,
    cancel: &CancelToken,
    mappings: &BTreeMap<String, String>,
) -> Result<ImportPreview> {
    inspect_with(path, cancel, mappings, &global_appdata)
}

/// `appdata` supplies the global MO2 instance folder, read only when the chosen folder has no INI.
pub fn inspect_with(
    path: &Path,
    cancel: &CancelToken,
    mappings: &BTreeMap<String, String>,
    appdata: &dyn Fn() -> Result<PathBuf>,
) -> Result<ImportPreview> {
    let chosen = std::path::absolute(path)?;
    reject_links(&chosen)?;
    if !chosen.exists() {
        return Err(Error::invalid(format!(
            "MO2 instance or profile path does not exist: {}",
            chosen.display()
        )));
    }
    let single = chosen.is_dir() && chosen.join("modlist.txt").is_file();
    let root = if single {
        let parent = chosen.parent().unwrap_or(&chosen);
        parent.parent().unwrap_or(parent).to_owned()
    } else if chosen.is_file() {
        chosen.parent().expect("a file has a parent").to_owned()
    } else {
        chosen.clone()
    };
    let file_chosen = chosen.is_file() && !single;
    let config_dir = if file_chosen {
        root.clone()
    } else if root.join("ModOrganizer.ini").is_file() {
        root.clone()
    } else {
        config_folder(&root, &appdata()?)?
    };
    let ini_path = if file_chosen {
        chosen.clone()
    } else {
        config_dir.join("ModOrganizer.ini")
    };
    let config = read_ini(&ini_path)?;
    let settings = section(&config, "Settings");
    let get = |key: &str, fallback: &str| {
        settings
            .get(key)
            .cloned()
            .unwrap_or_else(|| fallback.into())
    };
    let base = setting(&get("base_directory", &text(&root)), &root, &root)?;
    let mods_root = setting(&get("mod_directory", "%BASE_DIR%/mods"), &base, &root)?;
    let profiles_root = setting(&get("profiles_directory", "%BASE_DIR%/profiles"), &base, &root)?;
    if mods_root.exists() && !mods_root.is_dir() {
        return Err(Error::invalid(format!(
            "MO2 mods path is not a directory: {}",
            mods_root.display()
        )));
    }
    if !single && !profiles_root.is_dir() {
        return Err(Error::invalid(format!(
            "MO2 profiles directory is missing: {}",
            profiles_root.display()
        )));
    }
    let mut categories = BTreeMap::new();
    let category_file = config_dir.join("categories.dat");
    reject_links(&category_file)?;
    if category_file.is_file() {
        for line in read(&category_file)?.lines() {
            let parts: Vec<_> = line.split('|').collect();
            if parts.len() >= 2 {
                categories.insert(parts[0].to_owned(), parts[1].to_owned());
            }
        }
    }
    let mut warnings = Vec::new();
    if !mods_root.is_dir() {
        warnings.push(format!("MO2 mods directory is missing: {}. Profiles can be imported as metadata; enabled missing content blocks staging.",mods_root.display()));
    }
    let mut approved = BTreeMap::new();
    for (alias, target) in mappings {
        approved.insert(fold(&text(&std::path::absolute(alias)?)), target.clone());
    }
    let mut folders = BTreeMap::<String, PathBuf>::new();
    let mut unsupported = BTreeSet::new();
    let mut links = Vec::new();
    if mods_root.is_dir() {
        for entry in std::fs::read_dir(&mods_root)? {
            cancel.check()?;
            let folder = entry?.path();
            let actual = name(&folder);
            let key = fold(&actual);
            if is_link(&std::fs::symlink_metadata(&folder)?) {
                let link = linked(&folder, &approved)?;
                if link.source.is_empty() {
                    unsupported.insert(key);
                    warnings.push(format!("Skipped linked or reparse-point mod folder: {actual}. {}; approve a source mapping to make its files available.",link.status));
                } else {
                    folders.insert(key, PathBuf::from(&link.source));
                    warnings.push(format!("Using an explicitly approved read-only source for {actual}: {}. The original link is unchanged.",link.source));
                }
                links.push(link);
                continue;
            }
            match reject_links(&folder) {
                Err(Error::Invalid(_)) => {
                    unsupported.insert(key);
                    warnings.push(format!("Skipped linked or reparse-point mod folder: {actual}. Its content was not read; profile entries are retained as unavailable metadata."));
                    continue;
                }
                other => other?,
            }
            if folder.is_dir() && folders.insert(key, folder).is_some() {
                return Err(Error::invalid(format!(
                    "Ambiguous MO2 mod directory name: {actual}"
                )));
            }
        }
    }
    let mut directories = if single {
        vec![chosen]
    } else {
        std::fs::read_dir(&profiles_root)?
            .map(|v| v.map(|v| v.path()))
            .collect::<std::io::Result<Vec<_>>>()?
    };
    directories.sort_by_key(|v| fold(&name(v)));
    let mut profiles = Vec::new();
    let mut cache = BTreeMap::<String, ModMetadata>::new();
    for directory in directories {
        cancel.check()?;
        let profile_name = name(&directory);
        match reject_links(&directory) {
            Err(Error::Invalid(_)) => {
                warnings.push(format!(
                    "Skipped linked or reparse-point profile folder: {profile_name}."
                ));
                continue;
            }
            other => other?,
        }
        if !directory.is_dir() {
            continue;
        }
        let modlist = directory.join("modlist.txt");
        reject_links(&modlist)?;
        if !modlist.is_file() {
            warnings.push(format!(
                "Skipped profile folder without modlist.txt: {profile_name}."
            ));
            continue;
        }
        let raw = read(&modlist)?;
        let lines: Vec<_> = raw
            .lines()
            .map(str::trim)
            .filter(|v| !v.is_empty() && !v.starts_with('#'))
            .collect();
        // A separator heads the entries listed after it in modlist.txt, as MO2 shows them.
        let mut current = String::new();
        let groups: Vec<String> = lines
            .iter()
            .map(|line| {
                let name = line.strip_prefix(['+', '-']).unwrap_or(line).trim();
                if !line.starts_with('*') && fold(name).ends_with("_separator") {
                    current = name.chars().take(name.chars().count().saturating_sub(10)).collect();
                }
                current.clone()
            })
            .collect();
        let mut mods = Vec::new();
        let mut seen = BTreeSet::new();
        for (line, group) in lines.into_iter().zip(groups).rev() {
            cancel.check()?;
            let first = line.as_bytes()[0];
            let marked = matches!(first, b'+' | b'-' | b'*');
            let marker = if marked { first } else { b'+' };
            let mod_name = if marked { line[1..].trim() } else { line };
            if mod_name.is_empty() {
                warnings.push(format!("{profile_name}: ignored an empty mod name."));
                continue;
            }
            if marker != b'*' {
                relative_path(mod_name, false)?;
                if mod_name.contains(['\\', '/']) {
                    return Err(Error::invalid(format!(
                        "MO2 mod name must be one directory component: {mod_name}"
                    )));
                }
            }
            let key = fold(mod_name);
            if !seen.insert(key.clone()) {
                warnings.push(format!(
                    "{profile_name}: duplicate mod entry {mod_name} ignored."
                ));
                continue;
            }
            let separator = marker != b'*' && key.ends_with("_separator");
            let kind = if separator {
                "separator"
            } else if marker == b'*' {
                "foreign"
            } else {
                "external"
            };
            let folder = if kind == "foreign" {
                None
            } else {
                folders.get(&key)
            };
            let source = if !separator && kind != "foreign" {
                folder.map(|v| text(v)).unwrap_or_default()
            } else {
                String::new()
            };
            if source.is_empty() && kind == "external" {
                let reason = if unsupported.contains(&key) {
                    "unsupported linked mod folder"
                } else {
                    "missing mod folder"
                };
                warnings.push(format!("{profile_name}: {reason} {mod_name}; disable this entry before staging or use an ordinary source folder."));
            }
            if kind == "foreign" {
                warnings.push(format!(
                    "{profile_name}: unmanaged game content {mod_name} is retained as metadata only."
                ));
            }
            if !cache.contains_key(&key) {
                cache.insert(key.clone(), metadata(folder, &config, &categories)?);
            }
            let id = identity(&if kind == "external" {
                format!("{}/{mod_name}", mods_root.display())
            } else {
                format!("{}/{kind}/{mod_name}", root.display())
            });
            mods.push(imported(
                cache[&key].clone(),
                id,
                mod_name,
                source,
                kind,
                marker != b'-' && !separator,
                &group,
            ));
        }
        let mut files = BTreeMap::from([("modlist.txt".to_owned(), raw)]);
        for entry in std::fs::read_dir(&directory)? {
            cancel.check()?;
            let file = entry?.path();
            let actual = name(&file);
            let lower = fold(&actual);
            if [
                "plugins.txt",
                "loadorder.txt",
                "lockedorder.txt",
                "archives.txt",
                "settings.ini",
                "initweaks.ini",
            ]
            .contains(&lower.as_str())
                || file
                    .extension()
                    .is_some_and(|v| fold(&v.to_string_lossy()) == "ini")
            {
                reject_links(&file)?;
                if file.is_file() {
                    files.insert(actual, read(&file)?);
                }
            }
        }
        let source = text(&resolve(&directory)?);
        profiles.push(ImportedProfile {
            id: identity(&source),
            name: profile_name,
            source,
            mods,
            files,
        });
    }
    if profiles.is_empty() {
        return Err(Error::invalid(
            "No MO2 profiles containing modlist.txt were found. Choose the instance INI, instance folder, or profile folder.",
        ));
    }
    let overwrite = setting(&get("overwrite_directory", "%BASE_DIR%/overwrite"), &base, &root)?;
    let overwrite_files = file_count(&overwrite);
    if overwrite_files > 0 {
        warnings.push(format!(
            "MO2 overwrite ({} {}, {}) was not imported; those files won't be in launches. Move anything you need into a mod.",
            crate::status::thousands(overwrite_files),
            if overwrite_files == 1 { "file" } else { "files" },
            overwrite.display()
        ));
    }
    warnings.push("Executables, downloads, saves, game files, and MO2 plugins are not imported. Source mod folders remain read-only references.".into());
    let mut configuration = configuration(&config, &root, &base, &mods_root, &profiles_root);
    let mut inventory = Vec::new();
    for key in folders
        .keys()
        .cloned()
        .chain(unsupported)
        .collect::<BTreeSet<_>>()
    {
        cancel.check()?;
        let folder = folders.get(&key);
        let actual = match links.iter().find(|v| fold(&v.name) == key) {
            Some(link) => link.name.clone(),
            None => folder.map(|v| name(v)).unwrap_or_else(|| key.clone()),
        };
        relative_path(&actual, false)?;
        let separator = key.ends_with("_separator");
        let row_metadata = match cache.get(&key) {
            Some(cached) => cached.clone(),
            None => metadata(folder, &config, &categories)?,
        };
        let id = identity(&if separator {
            format!("{}/separator/{actual}", root.display())
        } else {
            format!("{}/{actual}", mods_root.display())
        });
        let source = if separator {
            String::new()
        } else {
            folder.map(|v| text(v)).unwrap_or_default()
        };
        inventory.push(imported(
            row_metadata,
            id,
            &actual,
            source,
            if separator { "separator" } else { "external" },
            false,
            "",
        ));
    }
    configuration["paths"]["overwrite_directory"] = text(&overwrite).into();
    configuration["paths"]["download_directory"] = text(&setting(
        &get("download_directory", "%BASE_DIR%/downloads"),
        &base,
        &root,
    )?)
    .into();
    let mut sources = json!({});
    for link in &links {
        if !link.source.is_empty() {
            sources[&link.alias] = json!(link.source);
        }
    }
    configuration["source_mappings"] = sources;
    warnings.push("Instance paths and executable definitions are retained for review; imported commands are never launched. Authentication, Qt geometry, MO2 plugins, and VFS settings are omitted.".into());
    Ok(ImportPreview {
        root: text(&resolve(&root)?),
        mods_root: text(&mods_root),
        profiles_root: text(&profiles_root),
        game: qt_string(
            section(&config, "General")
                .get("gamename")
                .map(String::as_str)
                .unwrap_or_default(),
        ),
        profiles,
        warnings,
        configuration,
        linked_sources: links,
        inventory,
    })
}
