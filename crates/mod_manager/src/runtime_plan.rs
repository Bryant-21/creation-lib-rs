//! Reviews a profile for a modded x64 Fallout 4 launch: resolves the file winners, snapshots the
//! profile's plugin/INI files, validates the F4SE route and records the fingerprints the
//! helper re-checks before it starts anything.

use crate::error::{Error, Result};
use crate::executables::{
    Executable, LaunchPlan, binary_game, definition, file_signature, launch_local_path,
    local_mod_target, require_x64_tool, resolve,
};
use crate::f4se_root_setup::LOCK;
use crate::f4se_setup;
use crate::fs::{FileTree, LinkCheck, in_parallel, reject_links, relative_path, windows_arguments};
use crate::native_builder::{Builder, CommandRunner, run_command};
use crate::op::Op;
use crate::package::validate_destinations;
use crate::pe_metadata::pe_machine;
use crate::plugin_inventory::{Scope, validate_runtime};
use crate::plugin_state::{plugin_name, profile_game};
use crate::profile_state::{isolate_documents as saved_isolation, local_settings, read_text, runtime_ini};
use crate::runtime::{
    MappedFile, PROJECT_RUNTIME, RuntimePlan, Signature, captured_signature,
    profile_signature, user_targets, validate_f4se_configuration,
};
use crate::text::fold;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const MAPPING_LIMIT: usize = 250_000;
const PLUGIN_LIMIT: usize = 512;
const COMMAND_LIMIT: usize = 32760;

#[derive(Default)]
pub struct PrepareOptions<'a> {
    /// `(plugin target, ini target)`; `None` asks Windows for the game's user folders.
    pub user_targets: Option<(PathBuf, PathBuf)>,
    /// `None` uses the profile's saved choice.
    pub isolate_documents: Option<bool>,
    pub builder: Option<&'a Builder>,
    /// Runs build tools for `builder`; `None` runs them for real.
    pub build_runner: Option<CommandRunner<'a>>,
    /// Report incompatible F4SE plugins as warnings instead of refusing the launch.
    pub lenient_plugins: bool,
}

/// An insertion-ordered map: a later file replaces an earlier one in place.
#[derive(Default)]
struct Ordered {
    items: Vec<(String, MappedFile)>,
    index: BTreeMap<String, usize>,
}

impl Ordered {
    fn set(&mut self, key: String, value: MappedFile) {
        match self.index.get(&key) {
            Some(&at) => self.items[at].1 = value,
            None => {
                self.index.insert(key.clone(), self.items.len());
                self.items.push((key, value));
            }
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.index.contains_key(key)
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn values(&self) -> impl Iterator<Item = &MappedFile> {
        self.items.iter().map(|(_, value)| value)
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn mapped(name: &str, path: &Path) -> Result<MappedFile> {
    Ok((name.to_owned(), text(path), file_signature(path)?))
}

fn same_place(a: &Path, b: &Path) -> Result<bool> {
    Ok(resolve(a)? == resolve(b)?)
}

fn filtered_plugin_snapshot(
    name: &str,
    content: &str,
    winners: &Ordered,
    skipped: &BTreeMap<String, String>,
    game: &Path,
    overwrite: &Path,
) -> Result<String> {
    let mut filtered = String::new();
    let mut links = LinkCheck::default();
    for line in content.split_inclusive('\n') {
        let entry = line.trim().trim_start_matches('\u{feff}');
        if entry.is_empty() || entry.starts_with('#') {
            filtered.push_str(line);
            continue;
        }
        let entry = if name == "lockedorder.txt" {
            entry.split('|').next().unwrap_or("").trim()
        } else {
            entry.strip_prefix('*').unwrap_or(entry).trim()
        };
        let plugin = plugin_name(entry)?;
        let base = game.join("Data").join(&plugin);
        let owned = overwrite.join(&plugin);
        links.reject(&base)?;
        links.reject(&owned)?;
        if skipped.contains_key(&fold(&plugin)) {
            continue;
        }
        if winners.contains(&fold(&plugin)) || base.is_file() || owned.is_file() {
            filtered.push_str(line);
        }
    }
    Ok(filtered)
}

fn minimal_inis(files: &Value, ini_names: &[String]) -> Result<Vec<String>> {
    let invalid = || Error::invalid("Invalid profile INI baseline metadata.");
    let raw = match files.get("_modbox_minimal_inis") {
        None => "[]",
        Some(value) => value.as_str().ok_or_else(invalid)?,
    };
    let names: Vec<String> = serde_json::from_str(raw).map_err(|_| invalid())?;
    if names.iter().any(|n| !ini_names.contains(n)) {
        return Err(invalid());
    }
    Ok(names)
}

#[cfg(windows)]
fn command_length(argv: &[String]) -> usize {
    crate::read_process::command_line(argv).chars().count()
}

#[cfg(not(windows))]
fn command_length(argv: &[String]) -> usize {
    argv.iter().map(|a| a.chars().count() + 3).sum()
}

fn build_of(value: &Value) -> Vec<u32> {
    value
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|v| v.as_u64())
                .map(|v| v as u32)
                .collect()
        })
        .unwrap_or_default()
}

/// Reviews `profile_id` for launching `executable` with the project filespace.
/// Makes no runtime directories and changes nothing in the library.
pub fn prepare(
    scope: &Scope<'_>,
    profile_id: &str,
    executable: &Executable,
    game_root: &str,
    options: &PrepareOptions<'_>,
    op: &Op,
) -> Result<RuntimePlan> {
    let library = scope.library;
    let isolate_documents = match options.isolate_documents {
        Some(value) => value,
        None => library.db(|db| saved_isolation(db.conn(), profile_id, None))?,
    };
    if !cfg!(all(windows, target_pointer_width = "64")) {
        return Err(Error::invalid(
            "The project filespace adapter requires x64 Windows.",
        ));
    }
    let executable = definition(executable.clone())?;
    let binary = launch_local_path(&executable.binary, "Executable", false)?;
    let binary_name = fold(&binary.file_name().unwrap_or_default().to_string_lossy());
    if profile_id.is_empty() {
        return Err(Error::invalid(
            "Select a local profile before preparing launch.",
        ));
    }
    let snapshot = scope.snapshot(profile_id, false)?;
    let (profile, rows) = (&snapshot.profile, &snapshot.rows);
    let files = &profile.files;
    let launched = binary_game(&binary);
    // A profile without a game identity predates them and is Fallout 4.
    let game_id = match files.get("_modbox_game").and_then(Value::as_str).unwrap_or("") {
        "" => Some("fo4"),
        _ => profile_game(files),
    };
    let game_id = match game_id {
        Some(id @ ("fo4" | "starfield")) if launched.is_none_or(|game| game == id) => id,
        _ => {
            return Err(Error::invalid(
                "The selected profile is for another game; modded launch supports Fallout 4 and Starfield profiles with their own game executables.",
            ));
        }
    };
    let game_info = crate::instances::game(game_id)?;
    // Tools (xEdit, BodySlide, CK, LOOT...) share the game's copy-on-write filespace: writes
    // land in the session overwrite, mod sources stay protected.
    let tool = launched.is_none();
    if tool {
        require_x64_tool(&binary)?;
    } else {
        let steam = if game_id == "starfield" { "1716740" } else { "377160" };
        if !executable.steam_app_id.is_empty() && executable.steam_app_id != steam {
            return Err(Error::invalid(format!(
                "This {} adapter requires Steam application ID {steam}.",
                game_info.name
            )));
        }
        if pe_machine(&binary)? != 0x8664 {
            return Err(Error::invalid(
                "The modded runtime requires an x64 game executable or script-extender loader.",
            ));
        }
    }
    let target_id = scope.target_id();
    let launch_target = if target_id.is_empty() {
        None
    } else {
        library.db(|db| scope.view().target(db.conn()))?
    };
    let staged = launch_target.as_ref().is_some_and(|t| t.managed());
    let game = launch_local_path(
        &if staged || tool {
            game_root.to_owned()
        } else {
            text(binary.parent().unwrap_or(Path::new("")))
        },
        "Fallout 4 game directory",
        true,
    )?;
    let library_root = scope.root();
    reject_links(&game.join(LOCK))?;
    if game.join(LOCK).exists() {
        return Err(Error::invalid(
            "Game-root setup/recovery is unfinished. Review restore before launching any profile.",
        ));
    }
    let mut f4se = Value::Object(Default::default());
    if let Some(target) = launch_target.as_ref().filter(|_| tool) {
        if !same_place(&game, Path::new(&target.game_root))? {
            return Err(Error::invalid("Launch target game folder differs."));
        }
    } else if let Some(mut target) = launch_target.clone() {
        if executable.id != target.executable().id {
            return Err(Error::invalid(
                "Use this target's F4SE launcher, or select Original executables to run an imported definition.",
            ));
        }
        if !same_place(&game, Path::new(&target.game_root))? {
            return Err(Error::invalid("Launch target game folder differs."));
        }
        let managed = target.managed();
        if managed && !same_place(&binary, Path::new(&target.binary))? {
            return Err(Error::invalid(
                "The selected staged executable differs from its explicit target receipt.",
            ));
        }
        if binary_name == "f4se_loader.exe" && !managed {
            target.binary = text(&binary);
        }
        f4se = f4se_setup::validate_launch(&target, op, Some(&library_root))?;
    }
    let managed = f4se["managed"].as_bool().unwrap_or(false);
    let route_is_root = f4se["route"] == "game-root";
    if !tool && !managed && !same_place(binary.parent().unwrap_or(Path::new("")), &game)? {
        return Err(Error::invalid(
            "Executable and selected Fallout 4 game directory differ. Correct the executable or game path before launch.",
        ));
    }
    launch_local_path(&text(&game.join("Data")), "Game Data directory", true)?;
    let runtime_bundle = options
        .builder
        .ok_or_else(|| Error::invalid("The project filespace builder is unavailable."))?
        .ensure(options.build_runner.unwrap_or(&run_command), op)?;
    let working = if executable.working_directory.is_empty() {
        text(binary.parent().unwrap_or(Path::new("")))
    } else {
        executable.working_directory.clone()
    };
    let cwd = launch_local_path(&working, "Working directory", true)?;
    let mut argv = vec![text(&binary)];
    argv.extend(windows_arguments(&executable.arguments)?);
    let game_exe = game.join(&game_info.binary);
    let mut targets: Vec<(String, Signature)> = vec![(text(&game_exe), file_signature(&game_exe)?)];
    if binary_name == "f4se_loader.exe" {
        let overridden = argv.iter().skip(1).any(|s| {
            let folded = fold(s);
            let head = folded.split('=').next().unwrap_or("");
            matches!(
                head.split(':').next().unwrap_or(""),
                "-altexe" | "-altdll" | "-noskiplauncher" | "-launchsteam" | "-editor"
            )
        });
        if overridden {
            return Err(Error::invalid(
                "F4SE runtime/launcher overrides are unsupported by this bounded adapter; remove them before launch.",
            ));
        }
        let target = launch_local_path(&text(&game_exe), "F4SE target executable", false)?;
        if pe_machine(&target)? != 0x8664 {
            return Err(Error::invalid("F4SE's Fallout4.exe target must be x64."));
        }
        targets.push((text(&target), file_signature(&target)?));
        if managed && !route_is_root {
            let name = f4se_setup::runtime_name(&build_of(&f4se["build"]));
            argv.extend([
                "-altexe".to_owned(),
                text(&target),
                "-altdll".into(),
                text(&Path::new(f4se["stage"].as_str().unwrap_or("")).join(name)),
            ]);
        }
    }
    if command_length(&argv) > COMMAND_LIMIT {
        return Err(Error::invalid(
            "The resulting Windows command line exceeds its size limit.",
        ));
    }
    let signature = captured_signature(profile, rows);
    let file_entries: Vec<(String, String)> = files
        .as_object()
        .map(|map| {
            map.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_owned()))
                .collect()
        })
        .unwrap_or_default();
    if !file_entries
        .iter()
        .any(|(name, _)| fold(name) == "plugins.txt")
    {
        return Err(Error::invalid(
            "This profile has no plugin activation snapshot. Initialize its local game instance/profile before modded launch; global plugin settings will not be used silently.",
        ));
    }
    let namespace = if target_id.is_empty() {
        profile_id.to_owned()
    } else {
        library.db(|db| scope.view().save_namespace(db.conn(), profile_id))?
    };
    let save_subpath = format!("__ModBox21Saves_{}", relative_path(&namespace, false)?);
    let game_resolved = resolve(&game)?;
    let mut winners = Ordered::default();
    let too_many = || Error::invalid("Runtime mapping exceeds the 250,000-file safety limit.");
    for (position, row) in rows.iter().enumerate() {
        op.check()?;
        if !row.enabled || row.kind == "separator" {
            continue;
        }
        let source = launch_local_path(&row.source, &format!("Enabled mod {}", row.name), true)?;
        let source_resolved = resolve(&source)?;
        if source_resolved.starts_with(&game_resolved)
            || game_resolved.starts_with(&source_resolved)
        {
            return Err(Error::invalid(
                "Game-directory content cannot be mapped as a managed mod.",
            ));
        }
        let mut found = Vec::new();
        for item in FileTree::new(&source)?.with_cancel(op.cancel) {
            let (name, path) = item?;
            let folded = fold(&name);
            if matches!(
                folded.as_str(),
                "meta.ini" | "plugins.txt" | "loadorder.txt" | "archives.txt" | "lockedorder.txt"
            ) || folded.starts_with("fomod/")
                || folded.split('/').any(|part| part.ends_with(".mohidden"))
            {
                continue;
            }
            found.push((name, path));
            if found.len() > MAPPING_LIMIT {
                return Err(too_many());
            }
        }
        for entry in in_parallel(&found, |(name, path)| mapped(name, path))? {
            winners.set(fold(&entry.0), entry);
        }
        if winners.len() > MAPPING_LIMIT {
            return Err(too_many());
        }
        op.report(
            Some((position + 1) as f64 / rows.len().max(1) as f64),
            &format!("Preparing mappings: {}", row.name),
        );
    }
    let names: Vec<String> = winners.values().map(|v| v.0.clone()).collect();
    validate_destinations(&names)?;
    let overwrite = library_root
        .join("runtime")
        .join("profiles")
        .join(profile_id)
        .join("overwrite");
    let winner_sources: BTreeMap<String, PathBuf> = winners
        .items
        .iter()
        .map(|(key, value)| (key.clone(), PathBuf::from(&value.1)))
        .collect();
    let skipped = validate_runtime(
        files,
        &winner_sources,
        &game,
        &overwrite,
    )?;
    if binary_name == "f4se_loader.exe" {
        let pairs: Vec<(String, PathBuf)> = winners
            .values()
            .map(|v| (v.0.clone(), PathBuf::from(&v.1)))
            .collect();
        if let Some(configured) =
            validate_f4se_configuration(&game, &library_root, profile_id, &pairs)?
        {
            targets.push((text(&configured), file_signature(&configured)?));
        }
    }
    let mut findings = Vec::new();
    if launch_target.is_some() && !tool {
        let mut effective = Ordered::default();
        for root in [game.join("Data"), overwrite.clone()] {
            let plugins = root.join("F4SE").join("Plugins");
            reject_links(&plugins)?;
            if !plugins.is_dir() {
                continue;
            }
            for item in FileTree::new(&plugins)?.with_cancel(op.cancel) {
                let (name, path) = item?;
                let folded = fold(&name);
                if folded.ends_with(".dll")
                    || (folded.starts_with("version-") && folded.ends_with(".bin"))
                {
                    let name = format!("F4SE/Plugins/{name}");
                    let entry = mapped(&name, &path)?;
                    effective.set(fold(&name), entry);
                    if effective.len() > PLUGIN_LIMIT {
                        return Err(Error::invalid("Native plugin inventory exceeds 512 DLLs."));
                    }
                }
            }
        }
        let owned = |entry: &MappedFile| Path::new(&entry.1).starts_with(&library_root);
        let mut base = Ordered::default();
        for (key, entry) in &effective.items {
            if !owned(entry) {
                base.set(key.clone(), entry.clone());
            }
        }
        for (key, entry) in &winners.items {
            if key.starts_with("f4se/plugins/") {
                base.set(key.clone(), entry.clone());
            }
        }
        for (key, entry) in &effective.items {
            if owned(entry) {
                base.set(key.clone(), entry.clone());
            }
        }
        let pairs: Vec<(String, PathBuf)> = base
            .values()
            .map(|v| (v.0.clone(), PathBuf::from(&v.1)))
            .collect();
        let check = if options.lenient_plugins { f4se_setup::plugin_warnings } else { f4se_setup::plugin_findings };
        findings = check(
            &pairs,
            &build_of(&f4se["build"]),
            f4se["version"].as_str().unwrap_or(""),
            op,
        )?;
        for entry in base.values() {
            targets.push((entry.1.clone(), entry.2));
        }
    }
    findings.extend(skipped.values().map(|warning| format!("Warning: {warning}")));
    let replaced = crate::overwrite::replaced(&overwrite, rows)?;
    if !replaced.is_empty() {
        let list: Vec<String> = replaced.iter().map(|(file, name)| format!("{file} (instead of {name}'s)")).collect();
        findings.push(format!("Warning: these load from Overwrite: {}. Open Overwrite at the end of the mod list to remove them.", list.join(", ")));
    }
    let (plugin_target, ini_target) = match &options.user_targets {
        Some(pair) => pair.clone(),
        None => user_targets(game_id)?,
    };
    for target in [&plugin_target, &ini_target] {
        if !target.is_absolute() || !local_mod_target(target)? {
            return Err(Error::invalid(
                "Game user paths must be absolute local directories.",
            ));
        }
        reject_links(target)?;
        let resolved = resolve(target)?;
        if resolved.starts_with(resolve(&game)?) || resolved.starts_with(resolve(&library_root)?) {
            return Err(Error::invalid(
                "Runtime user targets must be outside the game and manager library.",
            ));
        }
    }
    // Like MO2 with LocalSettings off, the game uses the Documents INIs unless the profile opts out.
    let main_inis = !isolate_documents && !local_settings(files)?;
    let ini_names = &game_info.ini_names;
    let mut minimal = minimal_inis(files, ini_names)?;
    let mut snapshot_files = file_entries;
    if main_inis {
        for name in ini_names {
            let physical = ini_target.join(name);
            reject_links(&physical)?;
            if physical.is_file() {
                let text = read_text(&physical, 2 * 1024 * 1024)?;
                snapshot_files.retain(|(key, _)| fold(key) != fold(name));
                snapshot_files.push((name.to_owned(), text));
            }
        }
    }
    for name in ini_names {
        if !snapshot_files
            .iter()
            .any(|(key, _)| fold(key) == fold(name))
        {
            snapshot_files.push((name.to_owned(), "[General]\n".to_owned()));
            minimal.push(name.to_owned());
        }
    }
    let mut snapshots = Vec::new();
    for (name, content) in &snapshot_files {
        let folded = fold(name);
        if matches!(
            folded.as_str(),
            "plugins.txt" | "loadorder.txt" | "lockedorder.txt"
        ) {
            let filtered = filtered_plugin_snapshot(&folded, content, &winners, &skipped, &game, &overwrite)?;
            snapshots.push((name.clone(), filtered, "plugins".to_owned()));
        } else if ini_names.iter().any(|ini| fold(ini) == folded) {
            let rendered = runtime_ini(
                name,
                content,
                if isolate_documents { &namespace } else { "" },
            )?;
            snapshots.push((name.clone(), rendered, "ini".to_owned()));
        }
    }
    op.check()?;
    if profile_signature(scope, profile_id)? != signature {
        return Err(Error::invalid(
            "Profile changed while preparing runtime mappings; review it again.",
        ));
    }
    let launch = LaunchPlan {
        signature: file_signature(&binary)?,
        executable,
        argv,
        cwd: text(&cwd),
        profile_id: profile.id.clone(),
        profile_name: profile.name.clone(),
        runtime: PROJECT_RUNTIME.to_owned(),
    };
    let save_target = ini_target.join(&save_subpath);
    reject_links(&save_target)?;
    if isolate_documents && save_target.exists() {
        return Err(Error::invalid(
            "The reserved virtual save directory already exists physically. Choose a clean user-directory configuration before launching.",
        ));
    }
    let external = managed && !route_is_root;
    let root_files: Vec<MappedFile> = if external {
        f4se["root_files"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| serde_json::from_value(item.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut protected = BTreeSet::from([text(&game), text(&plugin_target)]);
    if isolate_documents {
        protected.insert(text(&ini_target));
    }
    for row in rows {
        if !row.source.is_empty() && !matches!(row.kind.as_str(), "separator" | "foreign") {
            protected.insert(row.source.clone());
        }
    }
    let save_root = if launch_target.is_some() {
        text(&library.db(|db| scope.view().owned_save_root(db.conn(), profile_id))?)
    } else {
        text(
            &library_root
                .join("runtime")
                .join("profiles")
                .join(profile_id)
                .join("saves"),
        )
    };
    Ok(RuntimePlan {
        launch,
        library_root: text(&library_root),
        profile_signature: signature,
        game_root: text(&game),
        bundle_root: text(&runtime_bundle),
        files: winners.values().cloned().collect(),
        snapshots,
        plugin_target: text(&plugin_target),
        ini_target: text(&ini_target),
        save_subpath,
        // Tools still see the profile INIs, but the game's minimal-INI acknowledgement is skipped.
        minimal_ini: if tool || main_inis { Vec::new() } else { minimal },
        target_signatures: targets,
        runtime: PROJECT_RUNTIME.to_owned(),
        metadata_root: if launch_target.is_some() {
            text(library.root())
        } else {
            String::new()
        },
        target_id: if launch_target.is_some() {
            target_id
        } else {
            String::new()
        },
        root_files,
        compatibility: findings,
        experimental: external,
        save_root,
        protected_roots: protected.into_iter().collect(),
        session_id: uuid::Uuid::new_v4().simple().to_string(),
        mcp_port: None,
        disable_mcp: false,
        isolate_documents,
        main_inis,
        hidden: Vec::new(),
    })
}
