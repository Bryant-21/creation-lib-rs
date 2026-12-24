use crate::error::{Error, Result};
use crate::executables::{launch_local_path, local_mod_target};
use crate::fs::{LinkCheck, fingerprint, reject_links};
use crate::keys::transaction_key;
use crate::library::{self, ModRow, Profile, ProfileSnapshot};
use crate::library_runtime::Library;
use crate::library_view::{LibraryView, SaveScope, TargetState};
use crate::op::Op;
use crate::plugin_state::{
    self, Catalog, Metadata, MetadataReader, Plugin, Review, lines, locked_order,
    plugin_name, primary_masters, snapshot,
};
use crate::profile_state::read_text;
use crate::text::fold;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A library as the controller sees it: itself, or through the selected launch target.
pub struct Scope<'a> {
    pub library: &'a Library,
    pub target: Option<TargetState>,
    /// Launch-scoped profile state read in place of the stored one; never written back.
    pub snapshot: Option<ProfileSnapshot>,
}

impl<'a> Scope<'a> {
    pub fn plain(library: &'a Library) -> Self {
        Self {
            library,
            target: None,
            snapshot: None,
        }
    }

    pub fn targeted(library: &'a Library, target: TargetState) -> Self {
        Self {
            library,
            target: Some(target),
            snapshot: None,
        }
    }

    pub fn view(&self) -> LibraryView<'_> {
        LibraryView {
            base: self.library,
            target: self.target.clone(),
            save_scope: SaveScope::Context,
        }
    }

    /// The state root: the target's when targeted, else the library root.
    pub fn root(&self) -> PathBuf {
        self.view().root().to_path_buf()
    }

    pub fn target_id(&self) -> String {
        self.view().target_id().unwrap_or("").to_owned()
    }

    pub fn snapshot(&self, profile: &str, include_signature: bool) -> Result<ProfileSnapshot> {
        if let Some(snapshot) = self.snapshot.as_ref().filter(|s| s.profile.id == profile) {
            return Ok(snapshot.clone());
        }
        let view = self.view();
        self.library.db(|db| {
            if view.target_id().is_none() {
                return db
                    .transaction(|tx| library::profile_snapshot(tx, profile, include_signature));
            }
            let mut parts = view
                .profile_snapshot(db.conn(), profile, include_signature)?
                .into_iter();
            let mut next = || {
                parts
                    .next()
                    .ok_or_else(|| Error::invalid("Invalid profile snapshot."))
            };
            let bad = |e: serde_json::Error| Error::invalid(format!("Invalid library metadata: {e}"));
            let profile: Profile = serde_json::from_value(next()?).map_err(bad)?;
            let rows: Vec<ModRow> = serde_json::from_value(next()?).map_err(bad)?;
            let configuration = next()?;
            let signature = parts.next().and_then(|v| v.as_str().map(str::to_owned));
            Ok(ProfileSnapshot {
                profile,
                rows,
                configuration,
                signature,
            })
        })
    }

    pub fn signature_with(&self, conn: &Connection, profile: &str) -> Result<String> {
        match self.view().target_id() {
            None => library::signature(conn, profile),
            Some(_) => self.view().database_signature(conn, profile),
        }
    }

    pub fn signature(&self, profile: &str) -> Result<String> {
        self.library
            .db(|db| self.signature_with(db.conn(), profile))
    }

    pub fn unmanaged_names(&self, profile: &str) -> Result<Vec<String>> {
        self.library.unmanaged_names(profile)
    }
}

pub fn provider_files(root: &Path, op: &Op) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(root)? {
        op.check()?;
        if paths.len() >= 100_000 {
            return Err(Error::invalid(
                "Plugin provider exceeds its 100,000-entry limit.",
            ));
        }
        paths.push(entry?.path());
    }
    Ok(paths)
}

/// With a launch target on another install: the instance game's root and its Data plugins' sizes.
fn instance_data_plugins(
    scope: &Scope,
    profile: &str,
    target_root: &str,
    op: &Op,
) -> Result<Option<(String, BTreeMap<String, u64>)>> {
    if scope.target.is_none() || target_root.is_empty() {
        return Ok(None);
    }
    let config = Scope::plain(scope.library).snapshot(profile, false)?.configuration;
    let instance_root = config["game"]["gamepath"].as_str().unwrap_or("");
    if instance_root.is_empty() || fold(instance_root.trim_end_matches(['\\', '/'])) == fold(target_root.trim_end_matches(['\\', '/'])) {
        return Ok(None);
    }
    let data = launch_local_path(instance_root, "Plugin game directory", true)?.join("Data");
    reject_links(&data)?;
    if !data.is_dir() {
        return Ok(None);
    }
    let mut sizes = BTreeMap::new();
    for path in provider_files(&data, op)? {
        let name = fold(&path.file_name().unwrap_or_default().to_string_lossy());
        if [".esp", ".esm", ".esl"].iter().any(|s| name.ends_with(s)) && path.is_file() {
            sizes.insert(name, stamp(&path)?.0);
        }
    }
    Ok(Some((instance_root.to_owned(), sizes)))
}

fn stamp(path: &Path) -> Result<(u64, i64)> {
    let print = fingerprint(path)?;
    Ok((print.size, print.mtime_ns as i64))
}

pub fn inventory(scope: &Scope, profile: &str, op: &Op) -> Result<Catalog> {
    let data = scope.snapshot(profile, true)?;
    let files = data.profile.files;
    let config = data.configuration;
    let initial = data.signature.unwrap_or_default();
    let game = plugin_state::profile_game(&files).ok_or_else(|| {
        Error::invalid("This profile needs a supported game identity before plugin management.")
    })?;
    let mut sources = Vec::<(PathBuf, String, String)>::new();
    let game_root = config["game"]["gamepath"].as_str().unwrap_or("");
    if !game_root.is_empty() {
        let root = launch_local_path(game_root, "Plugin game directory", true)?;
        sources.push((root.join("Data"), "Game Data".into(), "".into()));
    }
    for row in &data.rows {
        op.check()?;
        if row.enabled && row.kind != "separator" && !row.source.is_empty() {
            let root = PathBuf::from(&row.source);
            if !root.is_absolute() || !local_mod_target(&root)? {
                return Err(Error::invalid(
                    "Plugin provider must use an absolute path on a local drive.",
                ));
            }
            reject_links(&root)?;
            sources.push((root, row.name.clone(), row.id.clone()));
        }
    }
    if sources.len() > 100_000 {
        return Err(Error::invalid(
            "Plugin inventory exceeds its 100,000-provider limit.",
        ));
    }
    let overwrite = scope
        .root()
        .join("runtime")
        .join("profiles")
        .join(transaction_key(profile)?)
        .join("overwrite");
    reject_links(&overwrite)?;
    if overwrite.is_dir() {
        sources.push((overwrite, "Runtime overwrite".into(), "".into()));
    }
    let mut found = BTreeMap::<String, Plugin>::new();
    let mut ghosts = BTreeMap::new();
    let mut issues = Vec::new();
    for (index, (root, provider, mod_id)) in sources.iter().enumerate() {
        op.check()?;
        reject_links(root)?;
        if !root.is_dir() {
            issues.push(format!("Plugin provider unavailable: {provider}"));
            continue;
        }
        let mut seen = BTreeSet::new();
        for path in provider_files(root, op)? {
            op.check()?;
            let physical = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let lower = fold(&physical);
            let ghosted = [".esp.ghost", ".esm.ghost", ".esl.ghost"]
                .iter()
                .any(|s| lower.ends_with(s));
            if !ghosted && ![".esp", ".esm", ".esl"].iter().any(|s| lower.ends_with(s)) {
                continue;
            }
            reject_links(&path)?;
            if !path.is_file() {
                continue;
            }
            let name = plugin_name(if ghosted {
                &physical[..physical.len() - 6]
            } else {
                &physical
            })?;
            if !seen.insert(lower) {
                return Err(Error::invalid(format!(
                    "Ambiguous case-insensitive plugin names in {provider}: {name}"
                )));
            }
            let entry = Plugin {
                name: name.clone(),
                path: path.to_string_lossy().into_owned(),
                provider: provider.clone(),
                mod_id: mod_id.clone(),
                library_priority: index as i64,
                fingerprint: Some(stamp(&path)?),
                ghosted,
                ..Plugin::default()
            };
            if ghosted {
                ghosts.insert(fold(&name), entry);
            } else {
                found.insert(fold(&name), entry);
            }
            if found.len() > 10_000 {
                return Err(Error::invalid(
                    "Plugin inventory exceeds its 10,000-name limit.",
                ));
            }
        }
        op.report(
            Some((index + 1) as f64 / sources.len().max(1) as f64),
            &format!("Plugins: {provider}"),
        );
    }
    for (key, entry) in ghosts {
        found.entry(key).or_insert(entry);
    }
    if found.len() > 10_000 {
        return Err(Error::invalid(
            "Plugin inventory exceeds its 10,000-name limit.",
        ));
    }
    let states = lines(
        &snapshot(&files, "plugins.txt"),
        !["fo3", "fnv", "skyrim"].contains(&game),
    )?;
    let mut ordered = lines(&snapshot(&files, "loadorder.txt"), false)?
        .into_iter()
        .map(|v| v.0)
        .collect::<Vec<_>>();
    let custom_order = !ordered.is_empty();
    let mut library_plugins = found.values().collect::<Vec<_>>();
    library_plugins.sort_by_key(|v| (v.library_priority, fold(&v.name)));
    let mut active = states
        .iter()
        .filter(|v| v.1)
        .map(|v| fold(&v.0))
        .collect::<BTreeSet<_>>();
    let mut seen = ordered.iter().map(|v| fold(v)).collect::<BTreeSet<_>>();
    for name in library_plugins
        .iter()
        .map(|v| v.name.clone())
        .chain(states.iter().map(|v| v.0.clone()))
    {
        if seen.insert(fold(&name)) {
            ordered.push(name);
        }
    }
    let mut primary = primary_masters(game)
        .iter()
        .filter(|v| found.contains_key(&fold(v)))
        .map(|v| v.to_string())
        .collect::<Vec<_>>();
    let ccc = match game {
        "fo4" => "Fallout4.ccc",
        // shortcut: My Games\Starfield\Starfield.ccc overrides this one in game; read it once a profile needs it.
        "starfield" => "Starfield.ccc",
        _ => "",
    };
    if !ccc.is_empty() && !game_root.is_empty() {
        let ccc = PathBuf::from(game_root).join(ccc);
        reject_links(&ccc)?;
        if ccc.is_file() {
            let content = read_text(&ccc, 1024 * 1024)?;
            for (name, _) in lines(&content, false)? {
                if !found.contains_key(&fold(&name)) {
                    issues.push(format!("Creation Club entry is unavailable: {name}"));
                } else if !primary.iter().any(|v| fold(v) == fold(&name)) {
                    primary.push(name);
                }
            }
        }
    }
    let forced = primary.iter().map(|v| fold(v)).collect::<BTreeSet<_>>();
    primary.extend(ordered.into_iter().filter(|v| !forced.contains(&fold(v))));
    ordered = primary;
    active.extend(forced.clone());
    let instance_data = instance_data_plugins(scope, profile, game_root, op)?;
    let mut plugins = Vec::new();
    for (priority, name) in ordered.iter().enumerate() {
        let key = fold(name);
        let mut entry = found.get(&key).cloned().unwrap_or_else(|| Plugin {
            name: name.clone(),
            provider: "Missing".into(),
            ..Plugin::default()
        });
        if let Some((instance_root, sizes)) = &instance_data
            && let Some(size) = sizes.get(&key)
        {
            entry.install_note = match (entry.provider.as_str(), entry.fingerprint) {
                ("Missing", _) => format!(
                    "Only in {instance_root}\\Data. The selected launch install ({game_root}) does not have it, so the game will not load it."
                ),
                ("Game Data", Some((own, _))) if own != *size => format!(
                    "Differs from the copy in {instance_root}\\Data ({size} vs {own} bytes). The selected launch install's copy loads."
                ),
                _ => String::new(),
            };
        }
        if entry.ghosted && active.contains(&key) {
            issues.push(format!("Ghosted plugin is marked active in local metadata: {name}. Deactivate it before review."));
        }
        entry.enabled = active.contains(&key);
        entry.priority = priority as i64;
        entry.forced = forced.contains(&key);
        plugins.push(entry);
    }
    if initial != scope.signature(profile)? {
        return Err(Error::invalid(
            "Local profile changed during plugin inventory; refresh it.",
        ));
    }
    let locks = locked_order(&snapshot(&files, "lockedorder.txt"))?
        .into_iter()
        .filter(|v| !forced.contains(&fold(&v.0)))
        .collect::<Vec<_>>();
    Ok(Catalog {
        profile_id: profile.into(),
        signature: initial,
        game: game.into(),
        plugins,
        issues,
        locked: locks,
        custom_order,
    })
}

/// Reads a plugin's TES4 header and masters; only the first record is read, never the body.
pub fn metadata(path: &Path, game: &str, op: &Op) -> Result<Metadata> {
    use std::io::Read;
    op.check()?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let bad = |why: &str| Error::invalid(format!("{name} has no readable TES4 header: {why}"));
    let mut file = std::fs::File::open(path)
        .map_err(|e| Error::invalid(format!("Cannot open {name}: {e}")))?;
    let mut record = [0u8; 24];
    file.read_exact(&mut record).map_err(|_| bad("file is too short"))?;
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    if &record[..4] != b"TES4" {
        return Err(bad("missing TES4 signature"));
    }
    let size = u32_at(&record, 4) as u64;
    if size > 16 * 1024 * 1024 {
        return Err(bad("header record exceeds 16 MiB"));
    }
    let flags = u32_at(&record, 8);
    let mut body = Vec::new();
    file.take(size).read_to_end(&mut body).map_err(|e| bad(&e.to_string()))?;
    if body.len() as u64 != size {
        return Err(bad("header record is truncated"));
    }
    // shortcut: non-UTF-8 bytes decode as Latin-1 (close to cp1252 except 0x80-0x9F).
    let text = |b: &[u8]| {
        let b = b.split(|c| *c == 0).next().unwrap_or_default();
        String::from_utf8(b.to_vec()).unwrap_or_else(|_| b.iter().map(|c| char::from(*c)).collect())
    };
    let (mut version, mut next_object_id) = (Value::Null, String::new());
    let (mut author, mut description, mut masters) = (String::new(), String::new(), Vec::new());
    let (mut at, mut wide) = (0usize, None);
    while at + 6 <= body.len() {
        let kind = &body[at..at + 4];
        let length = wide.take().unwrap_or(u16_at(&body, at + 4) as usize);
        let data = body.get(at + 6..at + 6 + length).ok_or_else(|| bad("subrecord overruns the header"))?;
        match kind {
            b"XXXX" if length == 4 => wide = Some(u32_at(data, 0) as usize),
            b"HEDR" if length >= 12 => {
                version = json!(f32::from_le_bytes(data[..4].try_into().unwrap()) as f64);
                next_object_id = format!("{:06X}", u32_at(data, 8) & 0x00FF_FFFF);
            }
            b"CNAM" => author = text(data),
            b"SNAM" => description = text(data),
            b"MAST" => masters.push(plugin_name(&text(data))?),
            _ => {}
        }
        at += 6 + length;
    }
    // Starfield moved the light flag to 0x100; update (0x200), medium and blueprint are its own.
    let starfield = game == "starfield";
    let header = json!({
        "plugin": name,
        "author": author,
        "description": description,
        "version": version,
        "form_version": u16_at(&record, 20),
        "next_object_id": next_object_id,
        "flags": {
            "esm": flags & 0x1 != 0,
            "esl": flags & if starfield { 0x100 } else { 0x200 } != 0,
            "medium": starfield && flags & 0x400 != 0,
            "update": starfield && flags & 0x200 != 0,
            "blueprint": starfield && flags & 0x800 != 0,
            "localized": flags & 0x80 != 0,
        },
        "masters": masters.len(),
    });
    Ok((header, masters))
}

fn canonical(path: &Path) -> Result<String> {
    Ok(fold(&std::path::absolute(path)?.to_string_lossy()))
}

fn cached_names(data: &Value) -> Option<Vec<String>> {
    // Version 3: Starfield header flags use Starfield's bits.
    if data["version"] != 3 || !data["header"].is_object() {
        return None;
    }
    data["masters"]
        .as_array()?
        .iter()
        .map(|v| plugin_name(v.as_str()?).ok())
        .collect()
}

pub fn cached_metadata(
    library: &Library,
    reader: Option<&MetadataReader<'_>>,
    path: &Path,
    game: &str,
    op: &Op,
) -> Result<Metadata> {
    reject_links(path)?;
    let canonical = canonical(path)?;
    let before = stamp(path)?;
    let cached = library.db(|db| {
        Ok(db
            .conn()
            .query_row(
                "SELECT metadata FROM plugin_metadata WHERE path=? AND game=? AND size=? AND modified=?",
                params![canonical, game, before.0 as i64, before.1],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    })?;
    op.check()?;
    if let Some(data) = cached.and_then(|v| crate::encoding::parse_json(&v).ok())
        && let Some(names) = cached_names(&data)
    {
        op.check()?;
        return Ok((data["header"].clone(), names));
    }
    let result = match reader {
        Some(reader) => reader(path, game, op)?,
        None => metadata(path, game, op)?,
    };
    op.check()?;
    if before != stamp(path)? {
        return Err(Error::invalid(
            "Plugin changed while inspecting metadata; no cache was saved.",
        ));
    }
    let data = json!({"version":3,"header":result.0,"masters":result.1}).to_string();
    if data.len() > 2 * 1024 * 1024 {
        return Err(Error::invalid(
            "Plugin metadata exceeds its 2 MiB cache safety limit.",
        ));
    }
    library.db(|db| {
        db.transaction(|tx| {
            op.check()?;
            tx.execute(
                "INSERT INTO plugin_metadata VALUES (?,?,?,?,?) ON CONFLICT(path,game) DO UPDATE SET size=excluded.size,modified=excluded.modified,metadata=excluded.metadata",
                params![canonical, game, before.0 as i64, before.1, data],
            )?;
            op.check()
        })
    })?;
    Ok(result)
}

/// Adds header and masters to every available plugin; unreadable ones become issues.
pub fn inspect(catalog: &Catalog, reader: Option<&MetadataReader<'_>>, op: &Op) -> Result<Catalog> {
    let total = catalog.plugins.len().max(1);
    let mut plugins = Vec::new();
    let mut issues = catalog.issues.clone();
    for (index, plugin) in catalog.plugins.iter().enumerate() {
        op.check()?;
        if plugin.path.is_empty() {
            plugins.push(plugin.clone());
            continue;
        }
        let path = PathBuf::from(&plugin.path);
        reject_links(&path)?;
        let changed =
            || Error::invalid("Plugin source changed. Refresh inventory before inspection.");
        let expected = plugin.fingerprint.ok_or_else(changed)?;
        if stamp(&path)? != expected {
            return Err(changed());
        }
        let result = match reader {
            Some(reader) => reader(&path, &catalog.game, op),
            None => metadata(&path, &catalog.game, op),
        };
        let (header, masters) = match result {
            Ok(result) => result,
            Err(error) => {
                op.check()?;
                if error.is_cancelled() || !matches!(error, Error::Invalid(_)) {
                    return Err(error);
                }
                issues.push(format!("Cannot read {}: {error}", plugin.name));
                plugins.push(Plugin {
                    header: None,
                    masters: None,
                    ..plugin.clone()
                });
                continue;
            }
        };
        if stamp(&path)? != expected {
            return Err(Error::invalid("Plugin changed during metadata inspection."));
        }
        plugins.push(Plugin {
            header: Some(header),
            masters: Some(masters),
            ..plugin.clone()
        });
        op.report(
            Some((index + 1) as f64 / total as f64),
            &format!("Header: {}", plugin.name),
        );
    }
    op.check()?;
    let mut inspected = Catalog {
        plugins,
        issues,
        ..catalog.clone()
    };
    if !catalog.custom_order && catalog.locked.is_empty() {
        match plugin_state::default_order(&inspected) {
            Ok(order) => {
                let mut by_name = inspected
                    .plugins
                    .iter()
                    .map(|p| (p.name.clone(), p.clone()))
                    .collect::<BTreeMap<_, _>>();
                inspected.plugins = order
                    .iter()
                    .enumerate()
                    .filter_map(|(priority, name)| {
                        by_name.remove(name).map(|p| Plugin {
                            priority: priority as i64,
                            ..p
                        })
                    })
                    .collect();
            }
            Err(error) => inspected.issues.push(error.to_string()),
        }
    }
    Ok(inspected)
}

fn providers(catalog: &Catalog) -> Vec<String> {
    let mut result = catalog
        .plugins
        .iter()
        .map(|p| json!([fold(&p.name), fold(&p.path), p.fingerprint]).to_string())
        .collect::<Vec<_>>();
    result.sort();
    result
}

const FILE_NAMES: [&str; 3] = ["plugins.txt", "loadorder.txt", "lockedorder.txt"];

/// Writes a reviewed order/activation/lock plan into the profile's local state.
pub fn apply(scope: &Scope, plan: &Review, op: &Op) -> Result<Review> {
    let catalog = &plan.catalog;
    let profile = catalog.profile_id.as_str();
    let signature = catalog.signature.as_str();
    if scope.signature(profile)? != signature {
        return Err(Error::invalid(
            "Profile changed after plugin review. Refresh and review again.",
        ));
    }
    let enabled = plan.enabled.iter().cloned().collect::<Vec<_>>();
    let checked = plugin_state::review(
        catalog,
        Some(&plan.order),
        Some(&enabled),
        Some(&plan.locked),
    )?;
    let current = inventory(scope, profile, op)?;
    if providers(&current) != providers(catalog) {
        return Err(Error::invalid(
            "Plugin inventory/provider changed after review. Refresh before saving.",
        ));
    }
    for plugin in &catalog.plugins {
        op.check()?;
        if !plugin.path.is_empty() {
            let path = PathBuf::from(&plugin.path);
            reject_links(&path)?;
            if Some(stamp(&path)?) != plugin.fingerprint {
                return Err(Error::invalid(
                    "Plugin changed after review; no local state was saved.",
                ));
            }
        }
    }
    let view = scope.view();
    scope.library.db(|db| {
        db.immediate(|tx| {
            if scope.signature_with(tx, profile)? != signature {
                return Err(Error::invalid(
                    "Profile changed after plugin review. No local state was saved.",
                ));
            }
            let stored: String = tx
                .query_row("SELECT files FROM profiles WHERE id=?", [profile], |r| {
                    r.get(0)
                })
                .map_err(|_| Error::invalid("Select an existing local profile first."))?;
            let mut files = crate::encoding::parse_json(&stored)?;
            if view.target_id().is_some() {
                files = view.profile_files(tx, profile, &files)?;
            }
            let backup = json!({
                "plugins.txt": snapshot(&files, "plugins.txt"),
                "loadorder.txt": snapshot(&files, "loadorder.txt"),
                "lockedorder.txt": snapshot(&files, "lockedorder.txt"),
            });
            files["_modbox_plugin_backup"] = json!(backup.to_string());
            files
                .as_object_mut()
                .ok_or_else(|| Error::invalid("Invalid profile files"))?
                .retain(|k, _| !FILE_NAMES.contains(&fold(k).as_str()));
            let modern = !["fo3", "fnv", "skyrim"].contains(&catalog.game.as_str());
            let active = &checked.enabled;
            files["plugins.txt"] = json!(
                checked
                    .order
                    .iter()
                    .filter(|name| modern || active.contains(&fold(name)))
                    .map(|name| format!(
                        "{}{name}\n",
                        if active.contains(&fold(name)) { "*" } else { "" }
                    ))
                    .collect::<String>()
            );
            files["loadorder.txt"] = json!(
                checked
                    .order
                    .iter()
                    .map(|name| format!("{name}\n"))
                    .collect::<String>()
            );
            files["lockedorder.txt"] = json!(
                checked
                    .locked
                    .iter()
                    .map(|(name, position)| format!("{name}|{position}\n"))
                    .collect::<String>()
            );
            let records = catalog
                .plugins
                .iter()
                .map(|p| json!({"name":p.name,"path":p.path,"fingerprint":p.fingerprint,"header":p.header,"masters":p.masters,"forced":p.forced}))
                .collect::<Vec<_>>();
            files["_modbox_plugin_validation"] = json!(
                json!({"version":2,"game":catalog.game,"order":checked.order,"locked":checked.locked,"enabled":active,"plugins":records}).to_string()
            );
            op.check()?;
            if view.target_id().is_some() {
                view.write_profile_fields(tx, profile, &files)?;
            } else {
                tx.execute(
                    "UPDATE profiles SET files=? WHERE id=?",
                    params![files.to_string(), profile],
                )?;
            }
            op.check()
        })
    })?;
    Ok(checked)
}

/// Re-checks the reviewed plugin state against the profile files and the files the runtime
/// will actually load. `winners` maps a folded plugin name to the file that wins for it. A file that
/// changed or moved since the review is read again, so a rebuilt mod needs no new review.
/// Returns the active plugins a launch leaves out for a missing master, as [`plugin_state::Review::skipped`].
pub fn validate_runtime(
    files: &Value,
    winners: &BTreeMap<String, PathBuf>,
    game_root: &Path,
    overwrite: &Path,
) -> Result<BTreeMap<String, String>> {
    let Some(encoded) = files.get("_modbox_plugin_validation") else {
        return Ok(BTreeMap::new());
    };
    let result = (|| -> Result<BTreeMap<String, String>> {
        let validated = crate::encoding::parse_json(
            encoded
                .as_str()
                .ok_or_else(|| Error::invalid("Invalid plugin validation format"))?,
        )?;
        if validated["version"] != 1 && validated["version"] != 2 {
            return Err(Error::invalid(
                "Unsupported local plugin validation format.",
            ));
        }
        let records = validated["plugins"]
            .as_array()
            .ok_or_else(|| Error::invalid("Invalid reviewed plugin records"))?;
        let states = lines(&snapshot(files, "plugins.txt"), true)?;
        let names = states
            .iter()
            .filter(|v| v.1)
            .map(|v| fold(&v.0))
            .collect::<BTreeSet<_>>();
        let order = lines(&snapshot(files, "loadorder.txt"), false)?
            .iter()
            .map(|v| fold(&v.0))
            .collect::<Vec<_>>();
        let enabled = validated["enabled"]
            .as_array()
            .ok_or_else(|| Error::invalid("Invalid reviewed activation"))?
            .iter()
            .map(|v| v.as_str().unwrap_or("").to_string())
            .collect::<BTreeSet<_>>();
        let expected = validated["order"]
            .as_array()
            .ok_or_else(|| Error::invalid("Invalid reviewed order"))?
            .iter()
            .map(|v| fold(v.as_str().unwrap_or("")))
            .collect::<Vec<_>>();
        if names != enabled
            || order != expected
            || states.iter().map(|v| fold(&v.0)).collect::<Vec<_>>() != order
        {
            return Err(Error::invalid(
                "Local plugin activation/order changed outside the plugin review workflow.",
            ));
        }
        let locks = locked_order(&snapshot(files, "lockedorder.txt"))?;
        if validated["version"] == 2 && json!(locks) != validated["locked"] {
            return Err(Error::invalid(
                "Local plugin locks changed outside the plugin review workflow.",
            ));
        }
        let mut plugins = Vec::new();
        for record in records {
            let mut record = record.clone();
            let name = fold(record["name"].as_str().unwrap_or(""));
            let position = order
                .iter()
                .position(|v| v == &name)
                .ok_or_else(|| Error::invalid("Reviewed plugin missing from order"))?;
            record["priority"] = json!(position);
            record["enabled"] = json!(names.contains(&name));
            plugins.push(record);
        }
        let mut absent = BTreeSet::new();
        let mut links = LinkCheck::default();
        for (record, plugin) in records.iter().zip(&mut plugins) {
            let name = plugin_name(record["name"].as_str().unwrap_or(""))?;
            if !names.contains(&fold(&name)) {
                continue;
            }
            let owned = overwrite.join(&name);
            links.reject(&owned)?;
            let path = if owned.is_file() {
                owned
            } else if let Some(mapped) = winners.get(&fold(&name)) {
                mapped.clone()
            } else {
                game_root.join("Data").join(&name)
            };
            links.reject(&path)?;
            if !path.is_file() {
                absent.insert(fold(&name));
                continue;
            }
            let current = path.to_string_lossy();
            if fold(&current) != fold(record["path"].as_str().unwrap_or("")) || json!(stamp(&path)?) != record["fingerprint"] {
                let (header, masters) = metadata(&path, validated["game"].as_str().unwrap_or(""), &Op::none())?;
                plugin["path"] = json!(current);
                plugin["header"] = header;
                plugin["masters"] = json!(masters);
            }
        }
        // A file gone since the review (its mod disabled) is unprovided, so its dependents are skipped.
        for plugin in &mut plugins {
            if absent.contains(&fold(plugin["name"].as_str().unwrap_or(""))) {
                plugin["path"] = json!("");
            }
        }
        plugins.sort_by_key(|p| p["priority"].as_u64());
        let catalog: Catalog = serde_json::from_value(
            json!({"game":validated["game"],"plugins":plugins,"locked":locks}),
        )
        .map_err(|e| Error::invalid(format!("Invalid reviewed plugin records: {e}")))?;
        let order_names = states.iter().map(|v| v.0.clone()).collect::<Vec<_>>();
        let active = names.iter().cloned().collect::<Vec<_>>();
        Ok(plugin_state::review(&Arc::new(catalog), Some(&order_names), Some(&active), None)?.skipped)
    })();
    result.map_err(|e| Error::invalid(format!("Cannot validate reviewed local plugin state: {e}")))
}
