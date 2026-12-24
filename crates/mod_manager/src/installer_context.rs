//! The game, plugin and Data context an installer's conditions are decided from, pinned so a
//! review made against it can be proven stale before anything is installed.

use crate::conflicts::{IndexOptions, build_index};
use crate::encoding;
use crate::error::{Error, Result};
use crate::executables::{file_signature, local_mod_target};
use crate::fomod::Fomod;
use crate::fs::{file_identity, reject_links, relative_path};
use crate::installer_archives;
use crate::installer_versions::{self, Signature};
use crate::keys::transaction_key;
use crate::library_view::LIBRARY_MARKER;
use crate::nexus::game_domain;
use crate::op::Op;
use crate::plugin_inventory::{Scope, inventory};
use crate::plugin_state::{BASE, FO4_PRIMARY, domain_game, lines, snapshot as profile_file};
use crate::profile_state::read_text;
use crate::text::fold;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const PLUGIN_SUFFIXES: [&str; 3] = [".esp", ".esm", ".esl"];

/// What a pinned Data provider looked like: `None` when its folder does not exist.
/// `(device, file index, mtime ns)` of the folder otherwise.
pub type DirectoryStamp = Option<(u64, u64, i64)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Directory {
        /// `game-root`, `game-data`, `runtime-overwrite` or a mod id.
        label: String,
        path: String,
        stamp: DirectoryStamp,
    },
    /// The target's `Fallout4.exe`, pinned to the build its F4SE was prepared for.
    Executable { path: String, signature: Signature },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ccc {
    pub path: String,
    pub present: bool,
    pub stamp: Option<Signature>,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginState {
    pub name: String,
    pub path: String,
    /// `(size, mtime ns)`.
    pub fingerprint: Option<(u64, i64)>,
    /// `Active`, `Inactive`, `Missing` or `Unknown`.
    pub state: String,
    pub forced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    pub library_root: String,
    pub library_id: String,
    pub profile_id: String,
    pub plugin_signature: String,
    pub database_signature: String,
    pub file_signature: String,
    pub file_count: usize,
    pub providers: Vec<Source>,
    pub ccc: Option<Ccc>,
    pub plugins: Vec<PluginState>,
    pub requested: Vec<String>,
    pub archives: installer_archives::Snapshot,
    pub versions: installer_versions::Snapshot,
}

/// Folded dependency path to `Active`/`Inactive`/`Missing`.
pub type States = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Winner {
    pub path: String,
    pub size: u64,
    pub modified: i64,
}

fn digest(value: &Value) -> String {
    encoding::digest(value, true, false)
}

fn unavailable(error: Error, message: &str) -> Error {
    match error {
        Error::Io(_) => Error::invalid(message),
        other => other,
    }
}

/// Library root (folded) and id, after re-reading the ownership marker.
fn identity(scope: &Scope) -> Result<(String, String)> {
    let view = scope.view();
    let root = std::path::absolute(view.root())?;
    let marker = root.join(LIBRARY_MARKER);
    let ownership = (|| -> Result<Value> {
        reject_links(&root)?;
        reject_links(&marker)?;
        encoding::parse_json(&read_text(&marker, 65536)?)
    })()
    .map_err(|error| match error {
        Error::Invalid(_) | Error::Io(_) => Error::invalid(
            "Installer library ownership became unavailable. Prepare the package again.",
        ),
        other => other,
    })?;
    let id = view.library_id();
    if !ownership.is_object() || ownership["format"] != 1 || ownership["id"] != id {
        return Err(Error::invalid(
            "Installer library identity changed. Prepare the package again.",
        ));
    }
    Ok((fold(&root.to_string_lossy()), id.to_owned()))
}

fn directory_identity(path: &Path) -> Result<(u64, u64)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_BACKUP_SEMANTICS: required to open a directory handle.
        options.custom_flags(0x0200_0000);
    }
    file_identity(&options.open(path)?)
}

fn modified_ns(info: &std::fs::Metadata) -> Result<i64> {
    Ok(match info.modified()?.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as i64,
        Err(before) => -(before.duration().as_nanos() as i64),
    })
}

fn database(snapshot: &crate::library::ProfileSnapshot) -> String {
    digest(&json!([snapshot.profile, snapshot.rows, snapshot.configuration]))
}

fn directory(label: &str, path: &Path) -> Result<Source> {
    let path = std::path::absolute(path)?;
    reject_links(&path)?;
    let folded = fold(&path.to_string_lossy());
    let info = match std::fs::metadata(&path) {
        Ok(info) => info,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Source::Directory {
                label: label.into(),
                path: folded,
                stamp: None,
            });
        }
        Err(error) => return Err(error.into()),
    };
    if !info.is_dir() {
        return Err(Error::invalid(
            "An installer Data provider is no longer an ordinary directory.",
        ));
    }
    let (device, index) = directory_identity(&path)?;
    Ok(Source::Directory {
        label: label.into(),
        path: folded,
        stamp: Some((device, index, modified_ns(&info)?)),
    })
}

fn present(source: &Source) -> bool {
    matches!(source, Source::Directory { stamp: Some(_), .. })
}

/// Pins every folder the winners are drawn from, and says whether the game's Data exists.
fn providers(
    scope: &Scope,
    profile: &str,
    rows: &[crate::library::ModRow],
    config: &Value,
    op: &Op,
) -> Result<(Vec<Source>, bool)> {
    let mut result = Vec::new();
    let raw = config["game"]["gamepath"].as_str().unwrap_or("");
    let mut available = false;
    if !raw.is_empty() {
        op.check()?;
        let game = PathBuf::from(raw);
        if !game.is_absolute() || !local_mod_target(&game)? {
            return Err(Error::invalid(
                "Installer game context requires an absolute ordinary local directory.",
            ));
        }
        result.push(directory("game-root", &game)?);
        if scope.view().target_id().is_some() {
            let executable = game.join("Fallout4.exe");
            reject_links(&executable)?;
            let actual = file_signature(&executable)?;
            if json!([actual.0, actual.1, actual.2, actual.3])
                != config["target"]["f4se"]["game_signature"]
            {
                return Err(Error::invalid(
                    "Target game build changed; review the FO4 folder before preparing its installer context.",
                ));
            }
            result.push(Source::Executable {
                path: fold(&executable.to_string_lossy()),
                signature: actual,
            });
        }
        let data = directory("game-data", &game.join("Data"))?;
        available = present(&data);
        result.push(data);
    }
    for row in rows {
        op.check()?;
        if row.enabled && row.kind != "separator" {
            if row.source.is_empty() {
                return Err(Error::invalid(
                    "Resolve unavailable enabled mod sources before preparing the installer.",
                ));
            }
            let path = PathBuf::from(&row.source);
            if !path.is_absolute() || !local_mod_target(&path)? {
                return Err(Error::invalid(
                    "Installer mod sources require absolute ordinary local directories.",
                ));
            }
            let state = directory(&row.id, &path)?;
            if !present(&state) {
                return Err(Error::invalid(
                    "Resolve unavailable enabled mod sources before preparing the installer.",
                ));
            }
            result.push(state);
        }
    }
    let overwrite = scope
        .view()
        .root()
        .join("runtime")
        .join("profiles")
        .join(transaction_key(profile)?)
        .join("overwrite");
    op.check()?;
    result.push(directory("runtime-overwrite", &overwrite)?);
    Ok((result, available))
}

fn ccc(config: &Value, game: &str, op: &Op) -> Result<Option<Ccc>> {
    let root = config["game"]["gamepath"].as_str().unwrap_or("");
    if game != "fo4" || root.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(root).join("Fallout4.ccc");
    reject_links(&path)?;
    op.check()?;
    let folded = fold(&path.to_string_lossy());
    let before = match std::fs::metadata(&path) {
        Ok(_) => file_signature(&path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(Ccc {
                path: folded,
                present: false,
                stamp: None,
                content: String::new(),
            }));
        }
        Err(error) => return Err(error.into()),
    };
    if !path.is_file() {
        return Err(Error::invalid(
            "Creation Club plugin context must be an ordinary file.",
        ));
    }
    let content = read_text(&path, 1024 * 1024)?;
    op.check()?;
    reject_links(&path)?;
    if before != file_signature(&path)? {
        return Err(Error::invalid(
            "Creation Club context changed during installer preparation.",
        ));
    }
    Ok(Some(Ccc {
        path: folded,
        present: true,
        stamp: Some(before),
        content,
    }))
}

#[allow(clippy::too_many_arguments)]
fn plugin_context(
    scope: &Scope,
    profile: &crate::library::Profile,
    config: &Value,
    winners: &BTreeMap<String, Winner>,
    game: &str,
    available: bool,
    ccc: &Option<Ccc>,
    op: &Op,
) -> Result<Vec<PluginState>> {
    let root = config["game"]["gamepath"].as_str().unwrap_or("");
    let mut result = Vec::new();
    if !game.is_empty() && (root.is_empty() || Path::new(root).is_dir()) {
        let catalog = inventory(scope, &profile.id, op)?;
        for plugin in catalog.plugins {
            op.check()?;
            let name = fold(&plugin.name);
            let state = if plugin.ghosted {
                "Missing"
            } else if !plugin.path.is_empty() {
                let stale = || {
                    Error::invalid(
                        "Plugin providers changed during installer preparation. Prepare again.",
                    )
                };
                let winner = winners.get(&name).ok_or_else(stale)?;
                if fold(&winner.path) != fold(&plugin.path)
                    || plugin.fingerprint != Some((winner.size, winner.modified))
                {
                    return Err(stale());
                }
                if plugin.enabled || plugin.forced {
                    "Active"
                } else {
                    "Inactive"
                }
            } else if available {
                "Missing"
            } else {
                "Unknown"
            };
            result.push(PluginState {
                name,
                path: fold(&plugin.path),
                fingerprint: plugin.fingerprint,
                state: state.into(),
                forced: plugin.forced,
            });
        }
        return Ok(result);
    }
    let states = lines(&profile_file(&profile.files, "plugins.txt"), true)?;
    let classic = ["fo3", "fnv", "skyrim"].contains(&game);
    let active = states
        .iter()
        .filter(|v| classic || v.1)
        .map(|v| fold(&v.0))
        .collect::<BTreeSet<_>>();
    let primary: Vec<&str> = if game == "fo4" {
        FO4_PRIMARY.to_vec()
    } else {
        vec![
            BASE.iter()
                .find(|(g, _)| *g == game)
                .map_or("", |(_, base)| *base),
        ]
    };
    let mut forced = primary
        .iter()
        .map(|v| fold(v))
        .filter(|v| winners.contains_key(v))
        .collect::<BTreeSet<_>>();
    if let Some(ccc) = ccc.as_ref().filter(|c| c.present) {
        for (name, _) in lines(&ccc.content, false)? {
            if winners.contains_key(&fold(&name)) {
                forced.insert(fold(&name));
            }
        }
    }
    for (name, record) in winners {
        if name.contains('/') || !PLUGIN_SUFFIXES.iter().any(|s| name.ends_with(s)) {
            continue;
        }
        let state = if active.contains(name) || forced.contains(name) {
            "Active"
        } else if !game.is_empty() {
            "Inactive"
        } else {
            "Unknown"
        };
        result.push(PluginState {
            name: name.clone(),
            path: fold(&record.path),
            fingerprint: Some((record.size, record.modified)),
            state: state.into(),
            forced: forced.contains(name),
        });
    }
    Ok(result)
}

fn grouped(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn changed_directory() -> Error {
    Error::invalid("Installer provider directory changed during dependency preparation. Prepare again.")
}

/// Re-reads every winning file and its folder: still an ordinary file of the recorded size and
/// time, still in the same folder. Folders are checked again at the end, so a swap while the
/// files were being read is caught.
pub fn verify_winners(winners: &BTreeMap<String, Winner>, op: &Op) -> Result<()> {
    let mut directories: BTreeMap<PathBuf, (u64, u64)> = BTreeMap::new();
    for (count, record) in winners.values().enumerate() {
        op.check()?;
        let path = PathBuf::from(&record.path);
        let parent = path
            .parent()
            .ok_or_else(|| Error::invalid("Invalid installer provider"))?
            .to_path_buf();
        if !directories.contains_key(&parent) {
            reject_links(&parent)?;
            if !std::fs::symlink_metadata(&parent)?.is_dir() {
                return Err(Error::invalid(
                    "Installer provider directory became unavailable. Prepare again.",
                ));
            }
            directories.insert(parent.clone(), directory_identity(&parent)?);
        }
        let info = std::fs::symlink_metadata(&path)?;
        #[cfg(windows)]
        let reparse = {
            use std::os::windows::fs::MetadataExt;
            info.file_attributes() & 0x400 != 0
        };
        #[cfg(not(windows))]
        let reparse = false;
        if !info.file_type().is_file()
            || reparse
            || info.len() != record.size
            || modified_ns(&info)? != record.modified
        {
            return Err(Error::invalid(
                "Installer files changed during dependency preparation. Prepare again.",
            ));
        }
        if count % 1024 == 0 {
            op.report(
                None,
                &format!(
                    "Checking {} installer dependency file fingerprints",
                    grouped(winners.len())
                ),
            );
        }
    }
    for (parent, expected) in directories {
        op.check()?;
        reject_links(&parent)?;
        if !std::fs::symlink_metadata(&parent)
            .map(|info| info.is_dir())
            .unwrap_or(false)
            || directory_identity(&parent)? != expected
        {
            return Err(changed_directory());
        }
    }
    Ok(())
}

fn scan(
    scope: &Scope,
    profile_id: &str,
    requested: &[String],
    version_requests: &[String],
    op: &Op,
) -> Result<(Context, States)> {
    op.check()?;
    let initial_identity = identity(scope)?;
    let snapshot = scope.snapshot(profile_id, false)?;
    let config = &snapshot.configuration;
    let database = database(&snapshot);
    let signature = scope.signature(profile_id)?;
    let (providers, available) = providers(scope, profile_id, &snapshot.rows, config, op)?;
    let domain = game_domain(snapshot.profile.files["_modbox_game"].as_str().unwrap_or(""));
    let game = domain_game(&domain).unwrap_or("");
    let ccc = ccc(config, game, op)?;
    let index = build_index(
        scope,
        profile_id,
        op,
        IndexOptions {
            include_disabled: false,
            build_tree: false,
            ..IndexOptions::default()
        },
    )?;
    if !index.unavailable_mod_ids.is_empty() {
        return Err(Error::invalid(
            "Resolve unavailable enabled Data providers before preparing the installer.",
        ));
    }
    let mut hash = Sha256::new();
    let mut winners = BTreeMap::new();
    let mut states = States::new();
    let mut count = 0;
    for entry in &index.files {
        op.check()?;
        let Some(winner) = entry.winner() else {
            continue;
        };
        if entry.path.split('/').any(|p| {
            let p = fold(p);
            p.ends_with(".ghost") || p.ends_with(".mohidden")
        }) {
            continue;
        }
        let name = fold(&entry.path);
        hash.update(
            encoding::encode(
                &json!([name, fold(&winner.path), winner.size, winner.modified]),
                true,
                false,
            )
            .as_bytes(),
        );
        hash.update(b"\n");
        winners.insert(
            name.clone(),
            Winner {
                path: winner.path.clone(),
                size: winner.size,
                modified: winner.modified,
            },
        );
        states.insert(name, "Active".into());
        count += 1;
    }
    let plugins = plugin_context(
        scope,
        &snapshot.profile,
        config,
        &winners,
        game,
        available,
        &ccc,
        op,
    )?;
    verify_winners(&winners, op)?;
    for plugin in &plugins {
        if plugin.state == "Unknown" {
            states.remove(&plugin.name);
        } else {
            states.insert(plugin.name.clone(), plugin.state.clone());
        }
    }
    for name in requested {
        if !states.contains_key(name)
            && available
            && PLUGIN_SUFFIXES.iter().any(|s| name.ends_with(s))
        {
            states.insert(name.clone(), "Missing".into());
        }
    }
    let archives =
        installer_archives::capture(scope, profile_id, requested, &index, game, available, op)?;
    for (name, state) in &archives.states {
        states.insert(name.clone(), (*state).into());
    }
    let versions = installer_versions::capture(scope, config, game, version_requests, op)?;
    op.check()?;
    let current = scope.snapshot(profile_id, false)?;
    if database != self::database(&current)
        || signature != scope.signature(profile_id)?
        || initial_identity != identity(scope)?
        || providers != self::providers(scope, profile_id, &current.rows, &current.configuration, op)?.0
        || ccc != self::ccc(&current.configuration, game, op)?
    {
        return Err(Error::invalid(
            "Installer profile or provider context changed during preparation. Prepare again.",
        ));
    }
    Ok((
        Context {
            library_root: initial_identity.0,
            library_id: initial_identity.1,
            profile_id: profile_id.to_owned(),
            plugin_signature: signature,
            database_signature: database,
            file_signature: format!("{:x}", hash.finalize()),
            file_count: count,
            providers,
            ccc,
            plugins,
            requested: requested.to_vec(),
            archives,
            versions,
        },
        states,
    ))
}

/// Pins the context a script's conditions are decided from and returns the states it decided.
/// Scanned twice: anything that moved between the scans fails.
pub fn capture(
    scope: &Scope,
    profile: &str,
    fomod: &Fomod,
    op: &Op,
) -> Result<(Context, States)> {
    op.check()?;
    let mut requested = BTreeSet::new();
    for file in fomod.file_dependencies() {
        requested.insert(fold(&relative_path(file, false)?));
    }
    let mut versions = fomod.version_dependencies();
    if scope.view().target_id().is_some() {
        versions.extend(["gameDependency".to_owned(), "f4seDependency".to_owned()]);
    }
    let requested = requested.into_iter().collect::<Vec<_>>();
    let versions = versions.into_iter().collect::<Vec<_>>();
    (|| {
        let first = scan(scope, profile, &requested, &versions, op)?;
        let second = scan(scope, profile, &requested, &versions, op)?;
        if first != second {
            return Err(Error::invalid(
                "Installer Data changed during preparation. Prepare the package again.",
            ));
        }
        Ok(first)
    })()
    .map_err(|error| {
        unavailable(
            error,
            "Installer dependency context became unavailable. Prepare the package again.",
        )
    })
}

/// Fails unless `context` still describes the library, profile and provider state exactly.
pub fn validate(scope: &Scope, context: &Context, op: &Op) -> Result<()> {
    op.check()?;
    (|| {
        if identity(scope)? != (context.library_root.clone(), context.library_id.clone()) {
            return Err(Error::invalid(
                "Installer context belongs to a different library. Prepare the package again.",
            ));
        }
        let (current, _) = scan(
            scope,
            &context.profile_id,
            &context.requested,
            &context.versions.requested,
            op,
        )?;
        if current != *context {
            return Err(Error::invalid(
                "Installer dependency context changed. Prepare and review the package again.",
            ));
        }
        Ok(())
    })()
    .map_err(|error| {
        unavailable(
            error,
            "Installer dependency context became unavailable. Prepare and review again.",
        )
    })
}

/// File states a script's `fileDependency` conditions can be given without scanning the whole
/// profile: installed plugins and ordinary files under the game's Data. Read-only. A file that
/// is not a plugin and is not found stays out: an archive may supply it.
pub fn known_game_files(
    scope: &Scope,
    profile_id: &str,
    fomod: &Fomod,
    op: &Op,
) -> Result<BTreeMap<String, String>> {
    op.check()?;
    let mut result = BTreeMap::new();
    for plugin in inventory(scope, profile_id, op)?.plugins {
        if !plugin.path.is_empty() {
            result.insert(
                plugin.name,
                if plugin.enabled { "Active" } else { "Inactive" }.into(),
            );
        }
    }
    let snapshot = scope.snapshot(profile_id, false)?;
    let root = snapshot.configuration["game"]["gamepath"]
        .as_str()
        .unwrap_or("");
    if root.is_empty() {
        return Ok(result);
    }
    let data = PathBuf::from(root).join("Data");
    reject_links(&data)?;
    if !data.is_dir() {
        return Ok(result);
    }
    let known: BTreeSet<_> = result.keys().map(|name| fold(name)).collect();
    for dependency in fomod.file_dependencies() {
        op.check()?;
        let name = relative_path(dependency, false)?;
        if known.contains(&fold(&name)) {
            continue;
        }
        let target = data.join(&name);
        reject_links(&target)?;
        if target.is_file() {
            result.insert(name, "Active".into());
        } else if target
            .extension()
            .map(|v| format!(".{}", fold(&v.to_string_lossy())))
            .is_some_and(|suffix| PLUGIN_SUFFIXES.contains(&suffix.as_str()))
        {
            result.insert(name, "Missing".into());
        }
    }
    Ok(result)
}
