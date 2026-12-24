//! One mod's FO4 materials, textures and meshes to BGSM v22+, shipped the way the mod ships: loose outputs stay loose and
//! archived ones go back into BA2s. With the mod folder as the output the mod itself is updated (its BA2s repacked);
//! otherwise everything lands in the output folder (`<mod>/upgraded` by default).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use bsarchive_native::archive_api::{ArchiveInfo, archive_info, extract_archive_impl, list_archive_files, pack_archive_impl};
use bsarchive_native::pack::archive_type_default_level;
use serde::Serialize;

use crate::execute::{self, RunResult};
use crate::options::UpgradeOptions;
use crate::plan::Summary;

pub const UPGRADED_DIR: &str = "upgraded";
const PLUGIN_SUFFIXES: [&str; 3] = ["esm", "esp", "esl"];
const DEFAULT_ARCHIVE_VERSION: u32 = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Placed {
    pub loose: usize,
    pub archives: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModUpgradeReport {
    pub summary: Summary,
    pub result: RunResult,
    /// `None` when the run was cancelled before anything was placed.
    pub placed: Option<Placed>,
    pub output_root: PathBuf,
}

#[derive(Clone)]
struct Format {
    name: String,
    version: u32,
}

impl From<ArchiveInfo> for Format {
    fn from(info: ArchiveInfo) -> Self {
        Self { name: info.format.to_string(), version: info.version }
    }
}

pub fn default_workers() -> usize {
    (std::thread::available_parallelism().map_or(4, usize::from) / 2).clamp(1, 8)
}

/// `mod_dir` itself as `output_root` updates the mod in place; the game's Data is the read-only base.
/// `progress` returns false to cancel.
pub fn upgrade_mod(
    mod_dir: &Path,
    game_data_dir: &Path,
    output_root: &Path,
    workers: Option<usize>,
    progress: &mut dyn FnMut(usize, usize, &str) -> bool,
) -> Result<ModUpgradeReport, String> {
    if !source_vfs::is_dir(&mod_dir) {
        return Err(format!("mod folder not found: {}", mod_dir.display()));
    }
    if !source_vfs::is_dir(&game_data_dir) {
        return Err(format!("game Data folder not found: {}", game_data_dir.display()));
    }
    let output_root = output_root.to_path_buf();
    let staging = tempfile::Builder::new().prefix(".texture_upgrade_").tempdir_in(mod_dir).map_err(|e| e.to_string())?;
    let opts = UpgradeOptions {
        sources: vec![mod_dir.to_path_buf()],
        base_sources: vec![game_data_dir.to_path_buf()],
        output: staging.path().to_path_buf(),
        include_nifs: true,
        workers: workers.unwrap_or_else(default_workers),
        ..UpgradeOptions::default()
    };
    let (plan, sources) = crate::plan_upgrade(&opts)?;
    let result = execute::execute(&plan, &opts, &sources, progress);
    let summary = plan.summary();
    if result.cancelled {
        return Ok(ModUpgradeReport { summary, result, placed: None, output_root });
    }
    let written: Vec<String> = result.written.iter().filter(|key| source_vfs::is_file(&staging.path().join(key))).cloned().collect();
    let placed = place_outputs(staging.path(), &written, mod_dir, &output_root)?;
    Ok(ModUpgradeReport { summary, result, placed: Some(placed), output_root })
}

/// Loose when the mod has no BA2s or ships that file loose (loose overrides archives);
/// otherwise into the archive already holding it, else the mod's GNRL/DX10 archive.
pub fn place_outputs(staging: &Path, keys: &[String], mod_dir: &Path, output_root: &Path) -> Result<Placed, String> {
    let archives = sorted_entries(mod_dir, |ext| ext == "ba2")?;
    let mut members: HashMap<&PathBuf, Vec<String>> = HashMap::new();
    let mut formats: HashMap<PathBuf, Format> = HashMap::new();
    for path in &archives {
        let names = list_archive_files(path).map_err(|e| format!("{}: {e}", path.display()))?;
        members.insert(path, names.iter().map(|n| n.replace('\\', "/").to_lowercase()).collect());
        formats.insert(path.clone(), archive_info(path).map_err(|e| format!("{}: {e}", path.display()))?.into());
    }

    let mut loose: Vec<&String> = Vec::new();
    let mut into: Vec<(PathBuf, Vec<&String>)> = Vec::new();
    for key in keys {
        if archives.is_empty() || source_vfs::is_file(&mod_dir.join(key)) {
            loose.push(key);
            continue;
        }
        let owner = match archives.iter().find(|p| members[p].contains(key)) {
            Some(owner) => owner.clone(),
            None => archive_for(key, &archives, &mut formats, mod_dir)?,
        };
        match into.iter_mut().find(|(path, _)| *path == owner) {
            Some((_, group)) => group.push(key),
            None => into.push((owner, vec![key])),
        }
    }

    for key in &loose {
        let target = output_root.join(key);
        create_parent(&target)?;
        source_vfs::copy(staging.join(key), &target).map_err(|e| format!("{}: {e}", target.display()))?;
    }
    let mut repacked = Vec::new();
    for (archive, archive_keys) in &into {
        let name = archive.file_name().expect("archive file name");
        repack(archive, archive_keys, staging, &output_root.join(name), formats.get(archive), mod_dir)?;
        repacked.push(name.to_string_lossy().into_owned());
    }
    repacked.sort();
    Ok(Placed { loose: loose.len(), archives: repacked })
}

fn sorted_entries(dir: &Path, wanted_extension: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if source_vfs::is_file(&path) && wanted_extension(&extension) {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

fn archive_for(key: &str, archives: &[PathBuf], formats: &mut HashMap<PathBuf, Format>, mod_dir: &Path) -> Result<PathBuf, String> {
    let textures = key.starts_with("textures/");
    let want = if textures { "fo4_dx10" } else { "fo4_gnrl" };
    if let Some(existing) = archives.iter().find(|p| formats[*p].name == want) {
        return Ok(existing.clone());
    }
    let plugin = sorted_entries(mod_dir, |ext| PLUGIN_SUFFIXES.contains(&ext))?
        .first()
        .and_then(|p| p.file_stem())
        .map_or_else(|| mod_dir.file_name().unwrap_or_default().to_string_lossy().into_owned(), |s| s.to_string_lossy().into_owned());
    let path = mod_dir.join(format!("{plugin} - {}.ba2", if textures { "Textures" } else { "Main" }));
    let version = archives.first().map_or(DEFAULT_ARCHIVE_VERSION, |p| formats[p].version);
    formats.insert(path.clone(), Format { name: want.to_string(), version });
    Ok(path)
}

fn repack(archive: &Path, keys: &[&String], staging: &Path, target: &Path, format: Option<&Format>, mod_dir: &Path) -> Result<(), String> {
    let textures = format.is_some_and(|f| f.name == "fo4_dx10");
    let og = format.is_some_and(|f| f.version == 1);
    let archive_type = format!("{}{}", if og { "fo4og" } else { "fo4" }, if textures { "dds" } else { "" });
    let work = tempfile::Builder::new().prefix(".texture_upgrade_ba2_").tempdir_in(mod_dir).map_err(|e| e.to_string())?;
    if source_vfs::is_file(&archive) {
        extract_archive_impl(archive, work.path(), default_workers(), None)?;
    }
    for key in keys {
        let destination = work.path().join(key);
        create_parent(&destination)?;
        source_vfs::copy(staging.join(key), &destination).map_err(|e| format!("{}: {e}", destination.display()))?;
    }
    create_parent(target)?;
    let packed = mod_dir.join(format!(".texture_upgrade_{}.ba2", std::process::id()));
    pack_archive_impl(work.path(), &packed, &archive_type, true, archive_type_default_level(&archive_type), false, None, None, vec![], vec![])?;
    std::fs::rename(&packed, target).map_err(|e| format!("{}: {e}", target.display()))
}

fn create_parent(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path.parent().expect("path has a parent")).map_err(|e| e.to_string())
}
