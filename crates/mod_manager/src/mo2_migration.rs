//! Persistent MO2 metadata import; source payloads remain in their original folders.

use crate::error::{Error, Result};
use crate::executables::{local_mod_target, resolve};
use crate::fs::reject_links;
use crate::library_runtime::Library;
use crate::mo2_inspection::{ImportPreview, ImportedMod, inspect, read_ini};
use crate::op::{CancelToken, Op};
use crate::text::fold;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const EXCLUSIONS: [&str; 4] = [
    "Unmanaged game-directory content",
    "Download archives, caches, credentials and MO2 plugins",
    "MO2 overwrite output (create a named source mod if needed)",
    "Profile saves, active INI/plugin configuration, VFS and game launch",
];

const DOWNLOAD_INVENTORY_LIMIT: usize = 50_000;
const DOWNLOAD_FIELDS: [&str; 8] = [
    "gamename",
    "modid",
    "fileid",
    "name",
    "version",
    "filetime",
    "installed",
    "removed",
];

/// What an import does with MO2 profiles the user already deleted from the destination library.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DeletedProfiles {
    /// Stop before importing and report them, so the user decides.
    #[default]
    Ask,
    /// Discard their restore snapshots and import them fresh from MO2.
    Replace,
    /// Leave them deleted and import the rest.
    Keep,
}

/// Migration state when `DeletedProfiles::Ask` found deleted profiles; nothing was imported.
pub const NEEDS_CONFIRMATION: &str = "needs_confirmation";

/// A linked mod folder whose ordinary local target was approved automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoLink {
    pub name: String,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct MigrationResult {
    pub library: Option<Library>,
    pub preview: Option<ImportPreview>,
    pub state: String,
    pub new_profiles: usize,
    pub original_profiles: usize,
    pub referenced: Vec<String>,
    pub unavailable: Vec<String>,
    pub game_content: Vec<String>,
    pub retired_profiles: Vec<String>,
    pub issues: Vec<String>,
    /// Notices that don't make the import partial (e.g. excluded MO2 overwrite content).
    pub warnings: Vec<String>,
    pub auto_links: Vec<AutoLink>,
    pub downloads: usize,
}

impl Default for MigrationResult {
    fn default() -> Self {
        Self {
            library: None,
            preview: None,
            state: "discovering".into(),
            new_profiles: 0,
            original_profiles: 0,
            referenced: Vec::new(),
            unavailable: Vec::new(),
            game_content: Vec::new(),
            retired_profiles: Vec::new(),
            issues: Vec::new(),
            warnings: Vec::new(),
            auto_links: Vec::new(),
            downloads: 0,
        }
    }
}

impl MigrationResult {
    pub fn report(&self) -> Value {
        json!({
            "state": self.state,
            "new_profiles": self.new_profiles,
            "original_profiles": self.original_profiles,
            "referenced": self.referenced,
            "unavailable": self.unavailable,
            "game_content": self.game_content,
            "retired_profiles": self.retired_profiles,
            "issues": self.issues,
            "warnings": self.warnings,
            "auto_links": self.auto_links.iter()
                .map(|v| json!({"name": v.name, "source": v.source}))
                .collect::<Vec<_>>(),
            "downloads": self.downloads,
            "exclusions": EXCLUSIONS,
            "payload_mode": "in-place references; no copying or hashing",
        })
    }
}

fn components(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| fold(&c.as_os_str().to_string_lossy()))
        .collect()
}

/// Component-wise, case-insensitive `is_relative_to`.
fn within(a: &Path, b: &Path) -> bool {
    components(a).starts_with(&components(b))
}

/// Inspects the MO2 instance; linked mod folders with an ordinary local target outside the
/// instance, the destination and the game folder are approved automatically.
pub fn discover(
    path: &Path,
    destination: &Path,
    cancel: &CancelToken,
    source_mappings: &BTreeMap<String, String>,
) -> Result<(ImportPreview, Vec<AutoLink>, Vec<String>)> {
    let chosen = std::path::absolute(path)?;
    reject_links(&chosen)?;
    let input = if chosen.is_dir() && chosen.join("modlist.txt").is_file() {
        let instance = chosen
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_default();
        if !instance.join("ModOrganizer.ini").is_file() {
            return Err(Error::invalid(
                "Choose the MO2 instance directory or ModOrganizer.ini to import all profiles. This profile folder cannot identify a redirected instance safely.",
            ));
        }
        instance
    } else {
        path.to_path_buf()
    };
    let mut preview = inspect(&input, cancel, source_mappings)?;
    let mut mappings = source_mappings.clone();
    let mut accepted = Vec::new();
    let mut rejected = Vec::new();
    let game = preview.configuration["game"]["gamepath"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let preview_root = PathBuf::from(&preview.root);
    for link in &preview.linked_sources {
        cancel.check()?;
        if !link.source.is_empty() {
            continue;
        }
        if !link.target.is_empty() && link.can_use_target {
            let target = std::path::absolute(&link.target)?;
            if local_mod_target(&target)? {
                let target = resolve(&target)?;
                let mut forbidden = vec![preview_root.clone(), destination.to_path_buf()];
                if !game.is_empty() {
                    forbidden.push(std::path::absolute(&game)?);
                }
                let allowed = forbidden.iter().all(|root| {
                    !(components(&target) == components(root)
                        || within(root, &target)
                        || (within(&target, root) && components(root) != components(&preview_root)))
                });
                if allowed {
                    let source = target.to_string_lossy().into_owned();
                    mappings.insert(link.alias.clone(), source.clone());
                    accepted.push(AutoLink {
                        name: link.name.clone(),
                        source,
                    });
                    continue;
                }
            }
        }
        rejected.push(format!(
            "{}: linked source requires an explicit ordinary local replacement ({}).",
            link.name, link.status
        ));
    }
    if !accepted.is_empty() {
        preview = inspect(&input, cancel, &mappings)?;
    }
    Ok((preview, accepted, rejected))
}

fn download_item(path: &Path, name: &str) -> Result<Option<Value>> {
    reject_links(path)?;
    if !path.is_file() || fold(name).ends_with(".meta") {
        return Ok(None);
    }
    let metadata = read_ini(&PathBuf::from(format!("{}.meta", path.display())))?;
    let mut fields = Map::new();
    if metadata.has_section("General") {
        for key in DOWNLOAD_FIELDS {
            if let Some(value) = metadata.get("General", key) {
                fields.insert(key.into(), json!(value));
            }
        }
    }
    Ok(Some(json!({
        "name": name,
        "bytes": std::fs::metadata(path)?.len(),
        "metadata": fields,
        "source": path.to_string_lossy(),
    })))
}

/// Adds the unreferenced source mods (disabled) to every profile and the download inventory to
/// the configuration. Returns the inventory and the problems met while reading it.
pub fn augment(
    preview: &mut ImportPreview,
    cancel: &CancelToken,
) -> Result<(Vec<Value>, Vec<String>)> {
    let referenced: HashSet<&str> = preview
        .profiles
        .iter()
        .flat_map(|p| p.mods.iter().map(|m| m.id.as_str()))
        .collect();
    let unassigned: Vec<_> = preview
        .inventory
        .iter()
        .filter(|item| !referenced.contains(item.id.as_str()))
        .cloned()
        .collect();
    preview
        .warnings
        .retain(|s| !s.starts_with("Executables, downloads, saves"));
    // MO2 lists every folder under mods/ in every profile, unchecked when the profile's
    // modlist.txt does not name it; do the same instead of inventing a holding profile.
    for profile in &mut preview.profiles {
        profile.mods.extend(unassigned.iter().cloned().map(|m| ImportedMod { enabled: false, ..m }));
    }
    let downloads = PathBuf::from(
        preview.configuration["paths"]["download_directory"]
            .as_str()
            .unwrap_or(""),
    );
    let mut inventory = Vec::new();
    let mut issues = Vec::new();
    if downloads.is_dir() {
        reject_links(&downloads)?;
        for entry in std::fs::read_dir(&downloads)? {
            cancel.check()?;
            if inventory.len() >= DOWNLOAD_INVENTORY_LIMIT {
                issues.push("Download metadata exceeds the 50,000-item inventory limit.".into());
                break;
            }
            let path = entry?.path();
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            match download_item(&path, &name) {
                Ok(Some(item)) => inventory.push(item),
                Ok(None) => (),
                Err(error @ (Error::Invalid(_) | Error::Io(_))) => {
                    issues.push(format!("Skipped download metadata {name}: {error}"));
                }
                Err(error) => return Err(error),
            }
        }
    }
    preview.configuration["download_inventory"] = json!(inventory);
    Ok((inventory, issues))
}

fn save(result: &MigrationResult) -> Result<()> {
    let (Some(library), Some(preview)) = (&result.library, &result.preview) else {
        return Ok(());
    };
    library.save_migration_run(&preview.root, &result.state, &result.report())
}

fn run(
    path: &Path,
    target: &Path,
    validate: &dyn Fn(&Path, &ImportPreview) -> Result<()>,
    prepare: &dyn Fn(&Path) -> Result<Library>,
    source_mappings: &BTreeMap<String, String>,
    deleted: DeletedProfiles,
    op: &Op,
    result: &mut MigrationResult,
) -> Result<()> {
    op.report(
        None,
        "Discovering MO2 profiles and original mod-folder references",
    );
    let (mut preview, auto_links, issues) = discover(path, target, op.cancel, source_mappings)?;
    result.auto_links = auto_links;
    result.issues = issues;
    result.original_profiles = preview.profiles.len();
    for warning in &preview.warnings {
        if warning.starts_with("Skipped") && warning.contains("profile folder") {
            result.issues.push(warning.clone());
        } else if warning.starts_with("MO2 overwrite (") {
            result.warnings.push(warning.clone());
        }
    }
    let (inventory, problems) = augment(&mut preview, op.cancel)?;
    result.downloads = inventory.len();
    result.issues.extend(problems);
    result.preview = Some(preview.clone());
    validate(target, &preview)?;
    reject_links(target)?;
    if target.exists()
        && (!target.is_dir()
            || (!target.join(Library::MARKER).is_file()
                && std::fs::read_dir(target)?.next().is_some()))
    {
        return Err(Error::invalid(format!(
            "Destination {} contains unexpected files; choose an empty or manager-owned metadata library.",
            target.display()
        )));
    }
    op.check()?;
    let library = prepare(target)?;
    result.library = Some(library.clone());
    result.state = "importing".into();
    save(result)?;
    let mut retired: HashSet<String> = library
        .deleted_profiles()?
        .into_iter()
        .map(|p| p.id)
        .collect();
    let mut replace = Vec::new();
    let matched: Vec<_> = preview.profiles.iter().filter(|p| retired.contains(&p.id)).collect();
    if !matched.is_empty() {
        match deleted {
            DeletedProfiles::Ask => {
                result.retired_profiles = matched.iter().map(|p| p.name.clone()).collect();
                result.state = NEEDS_CONFIRMATION.into();
                save(result)?;
                return Ok(());
            }
            DeletedProfiles::Replace => {
                replace = matched.iter().map(|p| p.id.clone()).collect();
                retired.clear();
            }
            DeletedProfiles::Keep => {}
        }
    }
    let mut game_content = BTreeSet::new();
    let mut order: Vec<&str> = Vec::new();
    let mut mods: HashMap<&str, &crate::mo2_inspection::ImportedMod> = HashMap::new();
    for profile in &preview.profiles {
        let deleted = retired.contains(&profile.id);
        if deleted {
            result.retired_profiles.push(profile.name.clone());
        }
        for item in &profile.mods {
            if item.kind == "foreign" {
                game_content.insert(item.name.clone());
            }
            if !deleted
                && item.kind == "external"
                && mods.insert(item.id.as_str(), item).is_none()
            {
                order.push(item.id.as_str());
            }
        }
    }
    result.game_content = game_content.into_iter().collect();
    for id in order {
        let item = mods[id];
        if item.source.is_empty() {
            result.unavailable.push(item.name.clone());
        } else {
            result.referenced.push(item.name.clone());
        }
    }
    result.new_profiles = library.import_mo2_replacing(&preview, None, true, &replace, op)?.imported;
    op.hit("mo2_migration.profiles-imported")?;
    result.state = if !result.unavailable.is_empty() || !result.issues.is_empty() {
        "partial"
    } else {
        "complete"
    }
    .into();
    save(result)?;
    op.report(
        Some(1.0),
        "Profiles imported; original MO2 mod folders remain in place",
    );
    Ok(())
}

/// Imports every profile of an MO2 instance into a metadata library at `destination`.
///
/// `validate` may reject the destination before anything is written; `prepare` opens (and
/// creates) the library. Failures return the partial result inside the error.
pub fn migrate(
    path: &Path,
    destination: &Path,
    validate: &dyn Fn(&Path, &ImportPreview) -> Result<()>,
    prepare: &dyn Fn(&Path) -> Result<Library>,
    source_mappings: &BTreeMap<String, String>,
    deleted: DeletedProfiles,
    op: &Op,
) -> Result<MigrationResult> {
    let target = std::path::absolute(destination)?;
    let mut result = MigrationResult::default();
    let Err(error) = run(
        path,
        &target,
        validate,
        prepare,
        source_mappings,
        deleted,
        op,
        &mut result,
    ) else {
        return Ok(result);
    };
    let stopped = error.is_cancelled();
    result.state = (if stopped { "cancelled" } else { "failed" }).into();
    result.issues.push(error.to_string());
    if result.library.is_some() && result.preview.is_some() && save(&result).is_err() {
        result
            .issues
            .push("Migration report needs review when the metadata library reopens.".into());
    }
    let result = Box::new(result);
    Err(if stopped {
        Error::Mo2MigrationStopped {
            message: "Metadata migration cancelled. Uncommitted profile changes rolled back; MO2 source folders remain unchanged.".into(),
            result,
        }
    } else {
        Error::Mo2MigrationFailed {
            message: format!(
                "Metadata migration {}: {error}. Retry is safe; MO2 profiles and mod folders remain unchanged.",
                result.state
            ),
            result,
        }
    })
}
