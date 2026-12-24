//! Headless agent API (the `modkit manager` group): plain functions over the same controller,
//! runtime and library code the UI uses. Every result is a serde value.

mod ini;
mod install;
mod launch;
mod overrides;
mod render;
mod workflow;

pub use ini::{
    AGENT_DEFAULTS, IniOverride, LaunchSettings, Section, apply_launch_settings, parse_override,
    set_ini_values,
};
pub use install::InstallOptions;
pub use launch::{HelperSpawn, LaunchOptions, detached_spawn, game_pid};
pub use overrides::parse_modlist;
pub use workflow::{ACTIONS, ActionSpec, Step};

use crate::controller::{Controller, JobState, atomically};
use crate::error::{Error, Result};
use crate::fs::{reject_links, relative_path};
use crate::host::HostPaths;
use crate::library::Profile;
use crate::library_runtime::Library;
use crate::library_view::TargetState;
use crate::mo2_inspection::{ImportPreview, qt_string, read_ini};
use crate::native_builder::Builder;
use crate::nexus::{NexusClient, nexus_error};
use crate::nexus_auth::{CredentialStore, Credentials};
use crate::nexus_transport::HttpTransport;
use crate::op::{CancelToken, Checkpoint, NoCheckpoint, NoProgress, Op};
use crate::plugin_inventory::Scope;
use crate::text::fold;
use crate::{archive_index, mo2_migration, nexus_categories, profile_state, save_transfer, saves};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

type Steam = dyn Fn() -> Result<bool> + Send + Sync;
type BuildRunner = dyn Fn(&[String], &Op) -> Result<()> + Send + Sync;
type NexusFactory = dyn Fn(&str) -> Result<NexusClient> + Send + Sync;

pub struct Agent {
    pub host: HostPaths,
    pub credentials: Arc<dyn Credentials + Send + Sync>,
    /// Builds the session client for a key; tests substitute a fake transport.
    pub nexus_factory: Arc<NexusFactory>,
    pub checkpoint: Arc<dyn Checkpoint + Send + Sync>,
    /// Starts the runtime helper; tests never start a process.
    pub helper_spawn: Arc<HelperSpawn>,
    /// `(plugin target, ini target)`; `None` asks Windows for the game's user folders.
    pub user_targets: Option<(PathBuf, PathBuf)>,
    /// `None` asks Windows whether Steam is running.
    pub steam_running: Option<Arc<Steam>>,
    /// `None` uses the host's filespace builder.
    pub builder: Option<Builder>,
    /// `None` runs build tools for real.
    pub build_runner: Option<Arc<BuildRunner>>,
    pub cancel: CancelToken,
}

/// Quotes text the way Python's `repr(str)` does, which agent messages embed.
pub(crate) fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::from(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// A path the way `pathlib` prints it on Windows (separators normalised).
pub(crate) fn display(path: &Path) -> String {
    path.components().collect::<PathBuf>().to_string_lossy().into_owned()
}

/// The profile whose id or (case-folded) name is `wanted`; ids win over names.
pub fn profile(library: &Library, wanted: &str) -> Result<Profile> {
    let folded = fold(wanted);
    let (mut exact, mut named, mut choices) = (Vec::new(), Vec::new(), Vec::new());
    for profile in library.profiles()? {
        choices.push(format!("{} ({})", profile.name, profile.id));
        if profile.id == wanted {
            exact.push(profile.clone());
        }
        if fold(&profile.name) == folded {
            named.push(profile);
        }
    }
    let mut matches = if exact.is_empty() { named } else { exact };
    if matches.len() != 1 {
        return Err(Error::invalid(format!(
            "No profile uniquely matches {}. Choose one of: {}",
            py_repr(wanted),
            choices.join(", ")
        )));
    }
    Ok(matches.remove(0))
}

/// Runs the started job to its end; a failed job's error becomes the result.
pub(crate) fn finish(controller: &mut Controller) -> Result<()> {
    while controller.busy() {
        controller.poll()?;
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    controller.poll()?;
    if !controller.state.error.is_empty() {
        return Err(Error::invalid(controller.state.error.clone()));
    }
    if controller.state.job_state == JobState::Cancelled {
        return Err(Error::Cancelled(controller.state.status.clone()));
    }
    Ok(())
}

impl Agent {
    pub fn new(host: HostPaths) -> Self {
        Self {
            host,
            credentials: Arc::new(CredentialStore::default()),
            nexus_factory: Arc::new(|key| NexusClient::new(key, Arc::new(HttpTransport::new()?))),
            checkpoint: Arc::new(NoCheckpoint),
            helper_spawn: Arc::new(detached_spawn),
            user_targets: None,
            steam_running: None,
            builder: None,
            build_runner: None,
            cancel: CancelToken::new(),
        }
    }

    pub(crate) fn op(&self) -> Op<'_> {
        Op {
            cancel: &self.cancel,
            progress: &NoProgress,
            checkpoint: &*self.checkpoint,
        }
    }

    pub fn library(&self, root: &Path) -> Result<Library> {
        Ok(Library::open(std::path::absolute(root)?, false)?.0)
    }

    /// A controller over `root` with the profile named `wanted` (if any) selected; the body runs
    /// and everything in flight is cancelled afterwards.
    pub(crate) fn with_manager<T>(
        &self,
        root: &Path,
        wanted: &str,
        body: impl FnOnce(&mut Controller) -> Result<T>,
    ) -> Result<T> {
        let library = self.library(root)?;
        let mut controller = Controller::new(self.host.clone());
        controller.credentials = self.credentials.clone();
        controller.nexus_factory = self.nexus_factory.clone();
        controller.checkpoint = self.checkpoint.clone();
        if !wanted.is_empty() {
            controller.state.profile_id = profile(&library, wanted)?.id;
        }
        controller.library = Some(library);
        let result = controller.refresh().and_then(|()| body(&mut controller));
        controller.cleanup();
        result
    }

    /// `<app data>/mod_manager/agent-library`.
    pub fn default_library(&self) -> PathBuf {
        let library = self.host.default_library();
        library.parent().unwrap_or(&library).join("agent-library")
    }

    /// Lists the MO2 instances under `root` (default: `%LOCALAPPDATA%/ModOrganizer`) read-only.
    pub fn instances(&self, root: Option<&Path>) -> Result<Value> {
        let root = match root {
            Some(root) if !root.as_os_str().is_empty() => root.to_path_buf(),
            _ => PathBuf::from(crate::runtime_windows::runtime_known_folder(
                "F1B32785-6FBA-4FCF-9D55-7B8E7F157091",
            )?)
            .join("ModOrganizer"),
        };
        let mut folders = Vec::new();
        if root.is_dir() {
            for entry in std::fs::read_dir(&root)? {
                folders.push(entry?.path());
            }
        }
        folders.sort_by_key(|p| fold(&p.file_name().unwrap_or_default().to_string_lossy()));
        let mut found = Vec::new();
        for folder in folders {
            let ini = folder.join("ModOrganizer.ini");
            reject_links(&ini)?;
            if !ini.is_file() {
                continue;
            }
            let config = read_ini(&ini)?;
            let qt = |section: &str, key: &str, default: &str| {
                qt_string(&config.get(section, key).unwrap_or_else(|| default.to_owned()))
            };
            let base = PathBuf::from(qt("Settings", "base_directory", &folder.to_string_lossy()));
            let resolve = |key: &str, default: &str| {
                PathBuf::from(
                    qt("Settings", key, default)
                        .replace("%BASE_DIR%", &base.to_string_lossy())
                        .replace('\\', "/"),
                )
            };
            let profiles = resolve("profiles_directory", "%BASE_DIR%/profiles");
            let mut names = Vec::new();
            if profiles.is_dir() {
                for entry in std::fs::read_dir(&profiles)? {
                    let entry = entry?;
                    if entry.path().join("modlist.txt").is_file() {
                        names.push(entry.file_name().to_string_lossy().into_owned());
                    }
                }
            }
            names.sort_by_key(|n| fold(n));
            found.push(json!({
                "name": folder.file_name().unwrap_or_default().to_string_lossy(),
                "ini": ini.to_string_lossy(),
                "game_name": qt("General", "gameName", ""),
                "game_path": qt("General", "gamePath", ""),
                "base_directory": display(&base),
                "mods": display(&resolve("mod_directory", "%BASE_DIR%/mods")),
                "profiles_directory": display(&profiles),
                "selected_profile": qt("General", "selected_profile", ""),
                "profiles": names,
            }));
        }
        Ok(Value::Array(found))
    }

    pub fn create_instance(&self, root: &Path, game: &str, game_root: &Path, name: &str) -> Result<Value> {
        let (library, _) = Library::open(std::path::absolute(root)?, true)?;
        let id = library.db(|db| {
            db.immediate(|tx| {
                let id = crate::instances::create(tx, library.root(), game, game_root, name, &self.op())?;
                library.runtime_write_guard()?;
                Ok(id)
            })
        })?;
        Ok(json!({"profile_id": id, "name": name, "library": library.root().to_string_lossy()}))
    }

    pub fn empty_mod(&self, root: &Path, profile_name: &str, name: &str, after: &str) -> Result<Value> {
        let library = self.library(root)?;
        let profile = profile(&library, profile_name)?;
        let id = library.empty_mod(&profile.id, name, after, &self.op())?;
        let path = library.root().join("mods").join(&id);
        Ok(json!({"mod_id": id, "name": name.trim(), "path": path.to_string_lossy()}))
    }

    /// The archive inventory of a profile, or one archive member's bounded preview.
    pub fn archives(&self, root: &Path, profile_name: &str, archive: &str, member: &str, target: &str) -> Result<Value> {
        let library = self.library(root)?;
        let id = profile(&library, profile_name)?.id;
        let state = if target.is_empty() {
            None
        } else {
            Some(library.db(|db| TargetState::open(db.conn(), &library, target))?)
        };
        let scope = match state {
            Some(state) => Scope::targeted(&library, state),
            None => Scope::plain(&library),
        };
        let index = archive_index::build(&scope, &id, &self.op(), None, None)?;
        if member.is_empty() {
            return render::archive_index(&index);
        }
        let wanted = fold(archive);
        let mut matches = index
            .archives
            .iter()
            .filter(|a| fold(&a.provider.path) == wanted || fold(&a.name) == wanted);
        let (Some(selected), None) = (matches.next(), matches.next()) else {
            return Err(Error::invalid(
                "Select one archive by its exact provider path (names must be unique).",
            ));
        };
        let preview = archive_index::preview(selected, member, &self.op())?;
        let mut result = render::preview(&preview);
        result["provider"] = to_value(&selected.provider)?;
        Ok(result)
    }

    /// The Nexus category catalog of `game`; `refresh` fetches it with `api_key` (or the saved key).
    pub fn categories(&self, root: &Path, game: &str, refresh: bool, merge: bool, api_key: &str) -> Result<Value> {
        let library = self.library(root)?;
        let client = if refresh {
            Some(crate::nexus_auth::authenticate(
                api_key,
                false,
                &*self.credentials,
                &*self.nexus_factory,
                &self.cancel,
            )?)
        } else {
            None
        };
        let result = atomically(&library, |connection| {
            if merge {
                library.runtime_write_guard()?;
            }
            nexus_categories::nexus_catalog(connection, client.as_ref(), game, refresh, merge, &self.op())
        });
        if let Some(mut client) = client {
            client.forget();
        }
        result
    }

    /// `login`, `logout` or `status` of the saved Nexus account.
    pub fn nexus_auth(&self, action: &str, api_key: &str, remember: bool) -> Result<Value> {
        match action {
            "login" => {
                let mut client = crate::nexus_auth::authenticate(
                    api_key,
                    remember,
                    &*self.credentials,
                    &*self.nexus_factory,
                    &self.cancel,
                )?;
                let user = to_value(&client.user);
                client.forget();
                user
            }
            "logout" => {
                self.credentials.delete()?;
                Ok(json!({"saved": false}))
            }
            "status" => Ok(json!({"saved": !self.credentials.read()?.is_empty()})),
            _ => Err(nexus_error("Unknown Nexus authentication action.")),
        }
    }

    pub fn launch_options(&self, root: &Path, profile_name: &str, isolate_documents: Option<bool>) -> Result<Value> {
        let library = self.library(root)?;
        let id = profile(&library, profile_name)?.id;
        if isolate_documents.is_some() {
            library.runtime_write_guard()?;
        }
        let isolated = atomically(&library, |connection| {
            profile_state::isolate_documents(connection, &id, isolate_documents)
        })?;
        Ok(json!({"profile_id": id, "isolate_documents": isolated}))
    }

    /// Mirrors every profile of an MO2 instance into the agent library (by reference, never
    /// writing the instance), then follows MO2's current mod order, activation and groups.
    pub fn sync(&self, instance: &Path, library_root: &Path) -> Result<Value> {
        let destination = std::path::absolute(library_root)?;
        let validate = |destination: &Path, preview: &ImportPreview| {
            Controller::validate_destination(destination, Some(preview)).map_err(|error| match error {
                Error::Invalid(message) if message.starts_with("Choose a destination library") => {
                    Error::invalid(
                        "Choose an agent library outside the MO2 instance, mod/profile folders and game folder. No library files were created.",
                    )
                }
                other => other,
            })
        };
        let prepare = |path: &Path| Ok(Library::open(path, true)?.0);
        let result = mo2_migration::migrate(
            instance,
            &destination,
            &validate,
            &prepare,
            &BTreeMap::new(),
            mo2_migration::DeletedProfiles::Ask,
            &self.op(),
        )?;
        let (Some(library), Some(preview)) = (&result.library, &result.preview) else {
            return Err(Error::invalid("The MO2 migration produced no library."));
        };
        Ok(json!({
            "library": library.root().to_string_lossy(),
            "instance": preview.root,
            "game_root": preview.configuration["game"]["gamepath"].as_str().unwrap_or(""),
            "profiles": mirror(library, preview)?,
            "state": result.state,
            "unavailable": result.unavailable,
            "issues": result.issues,
            "warnings": result.warnings,
            "retired_profiles": result.retired_profiles,
        }))
    }

    /// Copies saves (with their companions) from a folder into the profile's owned saves.
    pub fn import_saves(
        &self,
        root: &Path,
        profile_name: &str,
        names: &[String],
        latest: bool,
        folder: Option<&Path>,
    ) -> Result<Value> {
        let library = self.library(root)?;
        let selected = profile(&library, profile_name)?;
        let id = selected.id.clone();
        let game = saves::game(&selected.files);
        let source = match folder {
            Some(folder) if !folder.as_os_str().is_empty() => saves::external_root(folder)?,
            _ => {
                let documents = crate::runtime_windows::runtime_known_folder(
                    "FDD39AD0-238F-46AF-ADB4-6C85480369C7",
                )?;
                saves::global_folder(&game, Path::new(&documents))?
            }
        };
        let index = saves::inventory(&id, &game, &source, true, &self.op())?;
        let by_name: BTreeMap<String, &saves::Save> =
            index.files.iter().map(|save| (fold(&save.name), save)).collect();
        let mut wanted: Vec<String> = names.to_vec();
        if latest && let Some(newest) = index.files.first() {
            wanted.push(newest.name.clone());
        }
        if wanted.is_empty() {
            return Err(Error::invalid("Choose save names or --latest; no save was copied."));
        }
        let missing: Vec<&str> = wanted
            .iter()
            .filter(|name| !by_name.contains_key(&fold(name)))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(Error::invalid(format!(
                "Not in {}: {}. No save was copied.",
                display(&source),
                missing.join(", ")
            )));
        }
        let destination = save_transfer::root(&library, &id)?;
        let (mut seen, mut copied, mut skipped) = (HashSet::new(), Vec::new(), Vec::new());
        for name in wanted {
            let save = by_name[&fold(&name)];
            if !seen.insert(save.name.clone()) {
                continue;
            }
            if destination.join(&save.name).exists() {
                skipped.push(json!({"save": save.name, "reason": "already in owned saves"}));
                continue;
            }
            let review = save_transfer::review(&library, &index, &save.path, &id, &self.cancel)?;
            save_transfer::apply(&library, &review, &self.op())?;
            copied.push(save.name.clone());
        }
        Ok(json!({
            "source": display(&source),
            "saves": display(&destination),
            "copied": copied,
            "skipped": skipped,
        }))
    }
}

pub(crate) fn to_value<T: serde::Serialize>(value: &T) -> Result<Value> {
    serde_json::to_value(value).map_err(|e| Error::invalid(format!("Manager response is not serializable: {e}")))
}

/// Writes MO2's current order, activation, groups and unmanaged game content into the library
/// profiles that mirror an MO2 profile; library-only entries are disabled behind them.
fn mirror(library: &Library, preview: &ImportPreview) -> Result<Vec<Value>> {
    library.runtime_write_guard()?;
    library.db(|db| {
        db.immediate(|tx| {
            let mut result = Vec::new();
            for profile in &preview.profiles {
                let rows = crate::db::records(tx, "SELECT files FROM profiles WHERE id=?", [&profile.id])?;
                if profile.source.is_empty() || rows.is_empty() {
                    continue;
                }
                let existing = crate::encoding::parse_json(rows[0]["files"].as_str().unwrap_or("{}"))?;
                let mut files = json!(profile.files);
                for (key, value) in existing
                    .as_object()
                    .ok_or_else(|| Error::invalid("Invalid profile files."))?
                {
                    if key.starts_with("_modbox_") && key != "_modbox_plugin_validation" {
                        files[key] = value.clone();
                    }
                }
                let (mut foreign, mut managed) = (Vec::new(), Vec::new());
                for row in &profile.mods {
                    if row.kind == "foreign" {
                        foreign.push(row.name.clone());
                    } else {
                        managed.push(row);
                    }
                }
                files["_modbox_game_content"] = json!(crate::encoding::encode(&json!(foreign), true, true));
                tx.execute(
                    "UPDATE profiles SET files=? WHERE id=?",
                    rusqlite::params![files.to_string(), profile.id],
                )?;
                let mut present = HashSet::new();
                let mut enabled = 0;
                for (priority, row) in managed.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO entries VALUES (?,?,?,?,?) ON CONFLICT(profile_id, mod_id) DO UPDATE SET priority=excluded.priority, enabled=excluded.enabled, group_name=excluded.group_name",
                        rusqlite::params![profile.id, row.id, priority as i64, row.enabled, row.group],
                    )?;
                    present.insert(row.id.clone());
                    enabled += usize::from(row.enabled);
                }
                let mut priority = managed.len() as i64;
                let leftover = crate::db::records(
                    tx,
                    "SELECT mod_id FROM entries WHERE profile_id=? ORDER BY priority, mod_id",
                    [&profile.id],
                )?;
                for row in leftover {
                    let mod_id = row["mod_id"].as_str().unwrap_or("");
                    if !present.contains(mod_id) {
                        tx.execute(
                            "UPDATE entries SET enabled=0, priority=? WHERE profile_id=? AND mod_id=?",
                            rusqlite::params![priority, profile.id, mod_id],
                        )?;
                        priority += 1;
                    }
                }
                result.push(json!({"id": profile.id, "name": profile.name, "mods": managed.len(), "enabled": enabled}));
            }
            Ok(result)
        })
    })
}

/// The relative `runtime/sessions/<session>` folder name, validated.
pub(crate) fn session_name(session: &str) -> Result<String> {
    relative_path(session, false)
}
