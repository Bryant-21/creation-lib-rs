use crate::{
    FileFormat, Reader as _, fo4,
    incremental::{DirectPackStats, io_at},
    pack::{self, PackEntrySpec},
    tes4,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

type PackResult<T> = Result<T, String>;

const ARCHIVE_HEADER_OVERHEAD: u64 = 4096;
const ENTRY_OVERHEAD: u64 = 512;
const COMPRESSIBLE_BA2_ESTIMATE_NUMERATOR: u64 = 2;
const COMPRESSIBLE_BA2_ESTIMATE_DENOMINATOR: u64 = 3;
const MAX_ARCHIVE_PACK_CONCURRENCY: usize = 2;
const MAX_TEXTURE_ARCHIVE_CONCURRENCY: usize = 2;
const MAX_TEXTURE_WORKERS_PER_ARCHIVE: usize = 16;
#[cfg(not(test))]
const ARCHIVE_PACK_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(test)]
const ARCHIVE_PACK_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(25);
const MAIN_FAMILY_ORDER: [ArchiveFamily; 10] = [
    ArchiveFamily::Lod,
    ArchiveFamily::Terrain,
    ArchiveFamily::Meshes,
    ArchiveFamily::Sounds,
    ArchiveFamily::Animations,
    ArchiveFamily::Scripts,
    ArchiveFamily::Strings,
    ArchiveFamily::Materials,
    ArchiveFamily::Interface,
    ArchiveFamily::Main,
];
pub const GENERATED_LABEL_BASES: &[&str] = &[
    "Main",
    "Textures",
    "LODTextures",
    "TerrainTextures",
    "MeshesExtra",
    "Misc",
    "LOD",
    "Terrain",
    "Meshes",
    "Sounds",
    "Animations",
    "Scripts",
    "Strings",
    "Materials",
    "Interface",
];

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ArchiveFamily {
    Lod,
    Terrain,
    Meshes,
    Sounds,
    Animations,
    Scripts,
    Strings,
    Materials,
    Interface,
    Main,
    Textures,
}

#[derive(Clone, Debug)]
struct ArchiveEntry {
    relative_path: String,
    source_path: PathBuf,
    size: u64,
    family: ArchiveFamily,
}

#[derive(Clone, Debug)]
struct PlannedArchive {
    label: String,
    family: String,
    output_name: String,
    entries: Vec<ArchiveEntry>,
    texture_archive: bool,
}

#[derive(Clone, Debug)]
pub struct PackArchivePlan {
    pub output_path: PathBuf,
    pub output_name: String,
    pub archive_type: String,
    pub entries: Vec<PackEntrySpec>,
    pub input_bytes: u64,
    pub texture_archive: bool,
    pub compress: bool,
    /// Entry order to keep (JSON array of archive paths), e.g. the previous archive's.
    pub manifest_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct ArchiveSummary {
    pub platform: String,
    pub name: String,
    pub file_count: usize,
    pub bytes: u64,
    pub elapsed_secs: f64,
    pub direct_pack_stats: Option<DirectPackStats>,
}

#[derive(Clone, Debug)]
pub struct PackProgress {
    pub phase: &'static str,
    pub platform: String,
    pub message: String,
    pub completed: usize,
    pub total: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ArchiveWorkerAllocation {
    archive_concurrency: usize,
    workers_per_archive: usize,
    extra_worker_archives: usize,
}

struct ActiveArchiveProgress {
    plan_index: usize,
    output_path: PathBuf,
    started_at: Instant,
    sampled_at: Instant,
    output_bytes: u64,
    previous_output_bytes: Option<u64>,
}

trait ScheduledArchivePlan {
    fn output_name(&self) -> &str;
    fn file_count(&self) -> usize;
    fn input_bytes(&self) -> u64;
    fn texture_archive(&self) -> bool;
}

#[cfg(test)]
impl ScheduledArchivePlan for PlannedArchive {
    fn output_name(&self) -> &str {
        &self.output_name
    }

    fn file_count(&self) -> usize {
        self.entries.len()
    }

    fn input_bytes(&self) -> u64 {
        self.entries.iter().map(|entry| entry.size).sum()
    }

    fn texture_archive(&self) -> bool {
        self.texture_archive
    }
}

impl ScheduledArchivePlan for PackArchivePlan {
    fn output_name(&self) -> &str {
        &self.output_name
    }

    fn file_count(&self) -> usize {
        self.entries.len()
    }

    fn input_bytes(&self) -> u64 {
        self.input_bytes
    }

    fn texture_archive(&self) -> bool {
        self.texture_archive
    }
}

/// Case-insensitive path order, then exact; compares lowercased bytes without allocating.
fn archive_path_order(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(b.bytes().map(|byte| byte.to_ascii_lowercase()))
        .then_with(|| a.cmp(b))
}

fn normalize_relative_path(relative_path: &str) -> String {
    relative_path
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_string()
}

fn consume_signed_int(s: &str) -> Option<&str> {
    let body = s.strip_prefix('-').unwrap_or(s);
    let digit_len = body.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 {
        return None;
    }
    Some(&body[digit_len..])
}

fn consume_signed_int_then_dot(s: &str) -> Option<&str> {
    consume_signed_int(s)?.strip_prefix('.')
}

// Matches lodgen's terrain-LOD tile naming: `<world>.<level>.<x>.<y>` (signed ints), then anything (an "_msn" suffix, a ".season"
// segment), then ".dds". Cannot collide with convert_terrain output, whose names go through safe_name and lose "." and "-".
fn is_lodgen_quad_tile(basename: &str) -> bool {
    let lower = basename.to_ascii_lowercase();
    if !lower.ends_with(".dds") {
        return false;
    }
    let Some(dot) = lower.find('.').filter(|&idx| idx > 0) else {
        return false;
    };
    let rest = &lower[dot + 1..];
    let Some(rest) = consume_signed_int_then_dot(rest) else {
        return false;
    };
    let Some(rest) = consume_signed_int_then_dot(rest) else {
        return false;
    };
    consume_signed_int(rest).is_some()
}

fn classify_archive_family(relative_path: &str) -> ArchiveFamily {
    let path = normalize_relative_path(relative_path);
    let lower = path.to_ascii_lowercase();
    let lower = if let Some(rest) = lower.strip_prefix("data/") {
        rest.to_string()
    } else if lower == "data" {
        String::new()
    } else {
        lower
    };
    let parts: Vec<&str> = lower.split('/').filter(|part| !part.is_empty()).collect();
    let suffix = Path::new(&lower)
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();

    // LOD shares Textures/Terrain with full-resolution land textures; only lodgen products stay in the LOD family.
    if parts.first() == Some(&"textures") && parts.get(1) == Some(&"terrain") {
        let basename = parts.last().copied().unwrap_or("");
        if parts.contains(&"objects") {
            return ArchiveFamily::Lod;
        }
        if parts.contains(&"lodgen") {
            return ArchiveFamily::Lod;
        }
        if is_lodgen_quad_tile(basename) {
            return ArchiveFamily::Lod;
        }
        return ArchiveFamily::Textures;
    }
    if parts.first() == Some(&"materials") && parts.get(1) == Some(&"terrain") {
        return ArchiveFamily::Materials;
    }

    if parts.first() == Some(&"textures") {
        return ArchiveFamily::Textures;
    }
    if parts.first() == Some(&"interface") {
        return ArchiveFamily::Interface;
    }
    if parts.first() == Some(&"materials") || matches!(suffix.as_str(), ".bgsm" | ".bgem") {
        return ArchiveFamily::Materials;
    }
    if parts.first() == Some(&"strings")
        || matches!(suffix.as_str(), ".strings" | ".dlstrings" | ".ilstrings")
    {
        return ArchiveFamily::Strings;
    }
    if matches!(parts.first(), Some(&"sound" | &"music"))
        || matches!(suffix.as_str(), ".xwm" | ".wav")
    {
        return ArchiveFamily::Sounds;
    }
    if suffix == ".hkx" || parts.contains(&"animations") {
        return ArchiveFamily::Animations;
    }
    if parts.first() == Some(&"scripts") || matches!(suffix.as_str(), ".pex" | ".psc") {
        return ArchiveFamily::Scripts;
    }
    if matches!(suffix.as_str(), ".bto" | ".btr") {
        return ArchiveFamily::Lod;
    }
    if parts.first() == Some(&"meshes") || suffix == ".nif" {
        return ArchiveFamily::Meshes;
    }
    ArchiveFamily::Main
}

fn estimate_with_ratio(size: u64, numerator: u64, denominator: u64) -> u64 {
    let estimated = ((size as u128) * (numerator as u128)).div_ceil(denominator as u128);
    estimated.min(u64::MAX as u128) as u64
}

fn uses_ba2_planning_estimates(archive_ext: &str) -> bool {
    archive_ext
        .trim_start_matches('.')
        .eq_ignore_ascii_case("ba2")
}

fn estimated_planned_data_size(entry: &ArchiveEntry, archive_ext: &str) -> u64 {
    if !uses_ba2_planning_estimates(archive_ext) {
        return entry.size;
    }
    match entry.family {
        ArchiveFamily::Lod
        | ArchiveFamily::Terrain
        | ArchiveFamily::Meshes
        | ArchiveFamily::Animations
        | ArchiveFamily::Scripts
        | ArchiveFamily::Strings
        | ArchiveFamily::Materials
        | ArchiveFamily::Interface
        | ArchiveFamily::Textures => estimate_with_ratio(
            entry.size,
            COMPRESSIBLE_BA2_ESTIMATE_NUMERATOR,
            COMPRESSIBLE_BA2_ESTIMATE_DENOMINATOR,
        ),
        ArchiveFamily::Sounds | ArchiveFamily::Main => entry.size,
    }
}

fn estimated_planned_entry_size(entry: &ArchiveEntry, archive_ext: &str) -> u64 {
    estimated_planned_data_size(entry, archive_ext)
        + ENTRY_OVERHEAD
        + entry.relative_path.as_bytes().len() as u64
}

fn estimate_planned_archive_size(entries: &[ArchiveEntry], archive_ext: &str) -> u64 {
    if entries.is_empty() {
        return 0;
    }
    ARCHIVE_HEADER_OVERHEAD
        + entries
            .iter()
            .map(|entry| estimated_planned_entry_size(entry, archive_ext))
            .sum::<u64>()
}

fn output_name(mod_name: &str, label: &str, archive_ext: &str, platform_suffix: &str) -> String {
    let ext = archive_ext.trim_start_matches('.');
    format!("{mod_name} - {label}{platform_suffix}.{ext}")
}

fn make_archive(
    mod_name: &str,
    family: ArchiveFamily,
    label: &str,
    entries: Vec<ArchiveEntry>,
    archive_ext: &str,
    platform_suffix: &str,
    texture_archive: bool,
) -> PlannedArchive {
    PlannedArchive {
        label: label.to_string(),
        family: family_label(family).to_string(),
        output_name: output_name(mod_name, label, archive_ext, platform_suffix),
        entries,
        texture_archive,
    }
}

fn is_dds_entry(entry: &ArchiveEntry) -> bool {
    Path::new(&entry.relative_path)
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("dds"))
}

// A DX10 BA2 record has no array size, so a LOD texture array only survives in a general archive.
fn is_dx10_texture_entry(entry: &ArchiveEntry) -> bool {
    is_dds_entry(entry)
        && !Path::new(&entry.relative_path)
            .file_name()
            .and_then(|value| value.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().contains(".instancearray"))
}

fn plan_texture_archives(
    mod_name: &str,
    family: ArchiveFamily,
    label: &str,
    entries: Vec<ArchiveEntry>,
    archive_ext: &str,
    platform_suffix: &str,
    cap: u64,
) -> PackResult<Vec<PlannedArchive>> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    if estimate_planned_archive_size(&entries, archive_ext) <= cap {
        return Ok(vec![make_archive(
            mod_name,
            family,
            label,
            entries,
            archive_ext,
            platform_suffix,
            true,
        )]);
    }
    shard_entries(
        mod_name,
        family,
        label,
        &entries,
        archive_ext,
        platform_suffix,
        cap,
        true,
        None,
    )
}

pub struct PlannedArchiveOut {
    pub family: String,
    pub label: String,
    pub output_name: String,
    pub texture_archive: bool,
    pub entries: Vec<(String, String, u64)>,
}

pub fn plan_archives_public(
    mod_name: &str,
    entries: &[(String, String, u64)],
    archive_ext: &str,
    platform_suffix: &str,
    cap: u64,
    game: &str,
    expanded_archives: bool,
) -> PackResult<Vec<PlannedArchiveOut>> {
    let archive_entries: Vec<ArchiveEntry> = entries
        .iter()
        .map(|(rel, src, size)| {
            let relative_path = normalize_relative_path(rel);
            let family = classify_archive_family(&relative_path);
            ArchiveEntry {
                relative_path,
                source_path: PathBuf::from(src),
                size: *size,
                family,
            }
        })
        .collect();
    let plans = plan_archive_outputs(
        mod_name,
        &archive_entries,
        archive_ext,
        platform_suffix,
        cap,
        game,
        expanded_archives,
    )?;
    Ok(plans
        .into_iter()
        .map(|plan| PlannedArchiveOut {
            family: plan.family,
            label: plan.label,
            output_name: plan.output_name,
            texture_archive: plan.texture_archive,
            entries: plan
                .entries
                .into_iter()
                .map(|entry| {
                    (
                        entry.relative_path,
                        entry.source_path.to_string_lossy().into_owned(),
                        entry.size,
                    )
                })
                .collect(),
        })
        .collect())
}

fn uses_fo4_expanded_label_aliases(game: &str, archive_ext: &str) -> bool {
    let ext = archive_ext.trim_start_matches('.');
    game.eq_ignore_ascii_case("fo4") && ext.eq_ignore_ascii_case("ba2")
}

fn family_label_aliases(
    family: ArchiveFamily,
    game: &str,
    archive_ext: &str,
) -> Option<&'static [&'static str]> {
    if !uses_fo4_expanded_label_aliases(game, archive_ext) {
        return None;
    }
    match family {
        ArchiveFamily::Meshes => Some(&["Meshes", "MeshesExtra"]),
        ArchiveFamily::Scripts => Some(&["Misc"]),
        _ => None,
    }
}

fn shard_label(
    _family: ArchiveFamily,
    label_prefix: &str,
    shard_index: usize,
    label_names: Option<&'static [&'static str]>,
) -> PackResult<String> {
    let Some(label_names) = label_names else {
        return Ok(format!("{}{}", label_prefix, shard_index + 1));
    };
    let Some(label) = label_names.get(shard_index) else {
        if let Some(base_label) = label_names.last() {
            let overflow_index = shard_index - label_names.len() + 1;
            return Ok(format!("{base_label}{overflow_index}"));
        }
        return Ok(format!("{}{}", label_prefix, shard_index + 1));
    };
    Ok((*label).to_string())
}

fn shard_entries(
    mod_name: &str,
    family: ArchiveFamily,
    label_prefix: &str,
    entries: &[ArchiveEntry],
    archive_ext: &str,
    platform_suffix: &str,
    cap: u64,
    texture_archive: bool,
    label_names: Option<&'static [&'static str]>,
) -> PackResult<Vec<PlannedArchive>> {
    let mut shards = Vec::new();
    let mut current = Vec::new();
    let mut current_estimated_size = 0u64;
    for entry in entries {
        let entry_estimated_size = estimated_planned_entry_size(entry, archive_ext);
        let single_size = ARCHIVE_HEADER_OVERHEAD + entry_estimated_size;
        if single_size > cap {
            return Err(format!(
                "{} ({} bytes source, {} bytes estimated packed) exceeds archive cap, exceeding archive max size {} bytes",
                entry.relative_path, entry.size, single_size, cap
            ));
        }
        let candidate_size = if current.is_empty() {
            single_size
        } else {
            current_estimated_size + entry_estimated_size
        };
        if !current.is_empty() && candidate_size > cap {
            let label = shard_label(family, label_prefix, shards.len(), label_names)?;
            shards.push(make_archive(
                mod_name,
                family,
                &label,
                current,
                archive_ext,
                platform_suffix,
                texture_archive,
            ));
            current = vec![entry.clone()];
            current_estimated_size = single_size;
        } else {
            current.push(entry.clone());
            current_estimated_size = candidate_size;
        }
    }
    if !current.is_empty() {
        let label = shard_label(family, label_prefix, shards.len(), label_names)?;
        shards.push(make_archive(
            mod_name,
            family,
            &label,
            current,
            archive_ext,
            platform_suffix,
            texture_archive,
        ));
    }
    Ok(shards)
}

fn plan_archive_outputs(
    mod_name: &str,
    entries: &[ArchiveEntry],
    archive_ext: &str,
    platform_suffix: &str,
    cap: u64,
    game: &str,
    expanded_archives: bool,
) -> PackResult<Vec<PlannedArchive>> {
    let mut by_family: HashMap<ArchiveFamily, Vec<ArchiveEntry>> = HashMap::new();
    let mut normalized = entries.to_vec();
    normalized.sort_by(|a, b| archive_path_order(&a.relative_path, &b.relative_path));
    for entry in normalized {
        if expanded_archives {
            let estimated_size =
                estimate_planned_archive_size(std::slice::from_ref(&entry), archive_ext);
            if estimated_size > cap {
                return Err(format!(
                    "{} ({} bytes source, {} bytes estimated packed) exceeds archive cap, exceeding archive max size {} bytes",
                    entry.relative_path, entry.size, estimated_size, cap
                ));
            }
        }
        by_family.entry(entry.family).or_default().push(entry);
    }

    let mut planned = Vec::new();
    if expanded_archives {
        for (family, texture_label) in [
            (ArchiveFamily::Textures, "Textures"),
            (ArchiveFamily::Lod, "LODTextures"),
            (ArchiveFamily::Terrain, "TerrainTextures"),
        ] {
            let family_entries = by_family.remove(&family).unwrap_or_default();
            let (texture_entries, general_entries) = if family == ArchiveFamily::Textures {
                (family_entries, Vec::new())
            } else {
                family_entries.into_iter().partition(is_dx10_texture_entry)
            };
            if !general_entries.is_empty() {
                by_family.insert(family, general_entries);
            }
            planned.extend(plan_texture_archives(
                mod_name,
                family,
                texture_label,
                texture_entries,
                archive_ext,
                platform_suffix,
                cap,
            )?);
        }
    } else {
        let mut texture_entries = by_family
            .remove(&ArchiveFamily::Textures)
            .unwrap_or_default();
        for family in [ArchiveFamily::Lod, ArchiveFamily::Terrain] {
            let family_entries = by_family.remove(&family).unwrap_or_default();
            let (family_textures, general_entries): (Vec<_>, Vec<_>) =
                family_entries.into_iter().partition(is_dx10_texture_entry);
            texture_entries.extend(family_textures);
            if !general_entries.is_empty() {
                by_family.insert(family, general_entries);
            }
        }
        texture_entries.sort_by(|a, b| archive_path_order(&a.relative_path, &b.relative_path));
        if !texture_entries.is_empty() {
            planned.push(make_archive(
                mod_name,
                ArchiveFamily::Textures,
                "Textures",
                texture_entries,
                archive_ext,
                platform_suffix,
                true,
            ));
        }
    }

    if expanded_archives {
        let strings_entries = by_family
            .remove(&ArchiveFamily::Strings)
            .unwrap_or_default();
        if !strings_entries.is_empty() {
            let main = by_family.entry(ArchiveFamily::Main).or_default();
            let old_main = std::mem::take(main);
            *main = strings_entries.into_iter().chain(old_main).collect();
        }
        if uses_fo4_expanded_label_aliases(game, archive_ext)
            && by_family.contains_key(&ArchiveFamily::Scripts)
            && by_family.contains_key(&ArchiveFamily::Main)
        {
            let main_entries = by_family.remove(&ArchiveFamily::Main).unwrap_or_default();
            by_family
                .entry(ArchiveFamily::Scripts)
                .or_default()
                .extend(main_entries);
        }
        let mut main_archives = Vec::new();
        for family in MAIN_FAMILY_ORDER {
            let family_entries = by_family.get(&family).cloned().unwrap_or_default();
            if family_entries.is_empty() {
                continue;
            }
            let label = family_label(family);
            let label_names = family_label_aliases(family, game, archive_ext);
            if estimate_planned_archive_size(&family_entries, archive_ext) <= cap {
                let label = label_names
                    .and_then(|names| names.first().copied())
                    .unwrap_or(label);
                main_archives.push(make_archive(
                    mod_name,
                    family,
                    label,
                    family_entries,
                    archive_ext,
                    platform_suffix,
                    false,
                ));
            } else {
                main_archives.extend(shard_entries(
                    mod_name,
                    family,
                    label,
                    &family_entries,
                    archive_ext,
                    platform_suffix,
                    cap,
                    false,
                    label_names,
                )?);
            }
        }
        main_archives.extend(planned);
        return Ok(main_archives);
    }

    let main_entries: Vec<ArchiveEntry> = MAIN_FAMILY_ORDER
        .iter()
        .flat_map(|family| by_family.get(family).cloned().unwrap_or_default())
        .collect();
    if !main_entries.is_empty() {
        planned.insert(
            0,
            make_archive(
                mod_name,
                ArchiveFamily::Main,
                "Main",
                main_entries,
                archive_ext,
                platform_suffix,
                false,
            ),
        );
    }
    Ok(planned)
}

fn family_label(family: ArchiveFamily) -> &'static str {
    match family {
        ArchiveFamily::Lod => "LOD",
        ArchiveFamily::Terrain => "Terrain",
        ArchiveFamily::Meshes => "Meshes",
        ArchiveFamily::Sounds => "Sounds",
        ArchiveFamily::Animations => "Animations",
        ArchiveFamily::Scripts => "Scripts",
        ArchiveFamily::Strings => "Strings",
        ArchiveFamily::Materials => "Materials",
        ArchiveFamily::Interface => "Interface",
        ArchiveFamily::Main => "Main",
        ArchiveFamily::Textures => "Textures",
    }
}

#[derive(Clone, Copy, Default)]
pub struct ArchiveTarget<'a> {
    pub game: &'a str,
    pub xbox: bool,
    pub ps: bool,
    pub og: bool,
    pub lz4: bool,
    pub faster_archives: bool,
}

impl ArchiveTarget<'_> {
    pub fn archive_type(&self, texture: bool) -> PackResult<String> {
        let dds = if texture { "dds" } else { "" };
        if (self.lz4 || self.faster_archives) && self.game != "fo4" {
            return Err("LZ4 archives require Fallout 4".to_string());
        }
        Ok(match self.game {
            // FusionFramework reads Starfield v3 headers and raw LZ4 blocks.
            "fo4" if self.lz4 => if texture { "starfielddds" } else { "starfieldlz4" }.to_string(),
            "fo4" if self.faster_archives => {
                format!("{}fasterarchives{dds}", if self.og { "fo4og" } else { "fo4" })
            }
            "fo4" if self.xbox => format!("fo4xbox{dds}"),
            "fo4" if self.ps => format!("fo4ps{dds}"),
            "fo4" if self.og => format!("fo4og{dds}"),
            "fo4" | "fo76" | "starfield" => format!("{}{dds}", self.game),
            "skyrimse" => "sse".to_string(),
            "skyrim" => "tes5".to_string(),
            "oblivion" => "tes4".to_string(),
            "fo3" => "fo3".to_string(),
            "fnv" | "fonv" => "fonv".to_string(),
            game => return Err(format!("native packer does not support game: {game}")),
        })
    }

    /// FO4/FO76/Starfield texture archives must be compressed.
    pub fn compresses(&self, texture: bool, wanted: bool) -> bool {
        wanted || (texture && matches!(self.game, "fo4" | "fo76" | "starfield"))
    }
}

fn default_archive_worker_budget() -> usize {
    1
}

fn allocate_archive_workers(worker_budget: usize, archive_count: usize) -> ArchiveWorkerAllocation {
    if archive_count == 0 {
        return ArchiveWorkerAllocation {
            archive_concurrency: 0,
            workers_per_archive: 0,
            extra_worker_archives: 0,
        };
    }
    let worker_budget = worker_budget.max(1);
    let archive_concurrency = worker_budget
        .min(archive_count)
        .min(MAX_ARCHIVE_PACK_CONCURRENCY);
    ArchiveWorkerAllocation {
        archive_concurrency,
        workers_per_archive: (worker_budget / archive_concurrency).max(1),
        extra_worker_archives: worker_budget % archive_concurrency,
    }
}

fn archive_worker_count(allocation: ArchiveWorkerAllocation, archive_slot: usize) -> usize {
    allocation.workers_per_archive + usize::from(archive_slot < allocation.extra_worker_archives)
}

fn pack_group_policy<T: ScheduledArchivePlan>(
    worker_budget: usize,
    plans: &[T],
    start: usize,
) -> (usize, usize) {
    let texture_archive = plans[start].texture_archive();
    let group_len = plans[start..]
        .iter()
        .take_while(|plan| plan.texture_archive() == texture_archive)
        .count();
    let concurrency_cap = if texture_archive {
        MAX_TEXTURE_ARCHIVE_CONCURRENCY
    } else {
        MAX_ARCHIVE_PACK_CONCURRENCY
    };
    let batch_len = group_len
        .min(concurrency_cap)
        .min(worker_budget.max(1))
        .max(1);
    let active_worker_budget = if texture_archive {
        worker_budget
            .min(batch_len.saturating_mul(MAX_TEXTURE_WORKERS_PER_ARCHIVE))
            .max(1)
    } else {
        worker_budget.max(1)
    };
    (batch_len, active_worker_budget)
}

fn archive_member_list(path: &Path) -> PackResult<Vec<String>> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let mut file = fs::File::open(path).map_err(io_at("open", path))?;
    let Some(format) = crate::guess_format(&mut file) else {
        return Ok(Vec::new());
    };
    match format {
        FileFormat::TES4 => {
            let Ok((archive, _)) = tes4::Archive::read(path) else {
                return Ok(Vec::new());
            };
            Ok(archive
                .iter()
                .flat_map(|(dir_key, directory)| {
                    directory.iter().map(move |(file_key, _)| {
                        format!("{}\\{}", dir_key.name(), file_key.name())
                    })
                })
                .collect())
        }
        FileFormat::FO4 => {
            let Ok((archive, _)) = fo4::Archive::read(path) else {
                return Ok(Vec::new());
            };
            Ok(archive
                .keys()
                .map(|key| key.name().to_string().replace('/', "\\"))
                .collect())
        }
    }
}

/// Writes the member order of an existing archive as a JSON array so a repack keeps it. `None`: no readable archive there.
pub fn write_reference_manifest(archive: &Path, manifest_path: &Path) -> PackResult<Option<PathBuf>> {
    let members = archive_member_list(archive)?;
    if members.is_empty() {
        return Ok(None);
    }
    if let Some(parent) = manifest_path.parent() {
        fs::create_dir_all(parent).map_err(io_at("manifest dir", parent))?;
    }
    let json = Value::Array(members.into_iter().map(Value::String).collect());
    fs::write(manifest_path, json.to_string()).map_err(io_at("manifest write", manifest_path))?;
    Ok(Some(manifest_path.to_path_buf()))
}

pub fn is_generated_archive_name(path: &Path, prefix: &str) -> bool {
    let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    let Some(mut label) = stem.strip_prefix(prefix) else {
        return false;
    };
    for suffix in ["_xbox", "_ps"] {
        if let Some(stripped) = label.strip_suffix(suffix) {
            label = stripped;
            break;
        }
    }
    let label_base = label.trim_end_matches(|ch: char| ch.is_ascii_digit());
    !label_base.is_empty() && GENERATED_LABEL_BASES.contains(&label_base)
}

fn pack_archive_plan(
    plan: &PackArchivePlan,
    workers_for_archive: usize,
) -> PackResult<ArchiveSummary> {
    let started = Instant::now();
    let level = crate::pack::archive_type_default_level(&plan.archive_type);
    let (_, direct_pack_stats) = pack::pack_archive_entries_with_stats(
        &plan.entries,
        &plan.output_path,
        &plan.archive_type,
        plan.compress,
        level,
        false,
        plan.manifest_path.as_deref(),
        Some(workers_for_archive.max(1)),
    )?;
    Ok(ArchiveSummary {
        platform: "pc".to_string(),
        name: plan.output_name.clone(),
        file_count: plan.entries.len(),
        bytes: plan.input_bytes,
        elapsed_secs: started.elapsed().as_secs_f64(),
        direct_pack_stats,
    })
}

fn report_archive_pack_start<T, A, P>(
    plan: &T,
    plan_index: usize,
    plan_count: usize,
    workers_for_archive: usize,
    worker_budget: usize,
    archive_concurrency: usize,
    completed: usize,
    archive_type_for: &A,
    progress: &mut P,
) -> PackResult<()>
where
    T: ScheduledArchivePlan,
    A: Fn(&T) -> PackResult<String>,
    P: FnMut(PackProgress) -> PackResult<()>,
{
    let archive_type = archive_type_for(plan)?;
    let level = crate::pack::archive_type_default_level(&archive_type);
    let codec = crate::pack::archive_type_compression_codec(&archive_type);
    progress(PackProgress {
        phase: "pack",
        platform: "pc".to_string(),
        message: format!(
            "Packing archive {} ({}/{}) files={} bytes={:.1} MB workers={}/{} archive_concurrency={} compression={codec}:{level}",
            plan.output_name(),
            plan_index + 1,
            plan_count,
            plan.file_count(),
            plan.input_bytes() as f64 / (1024.0 * 1024.0),
            workers_for_archive,
            worker_budget,
            archive_concurrency
        ),
        completed,
        total: plan_count,
    })
}

fn archive_pack_completion_message(summary: &ArchiveSummary) -> String {
    let mut message = format!(
        "Archive packed native: name={} files={} bytes={:.1} MB elapsed={:.3}s",
        summary.name,
        summary.file_count,
        summary.bytes as f64 / (1024.0 * 1024.0),
        summary.elapsed_secs
    );
    if let Some(stats) = summary.direct_pack_stats {
        let writer_io_secs = stats.writer_write_secs + stats.writer_flush_secs;
        let writer_rate = if writer_io_secs > 0.0 {
            stats.payload_bytes as f64 / (1024.0 * 1024.0) / writer_io_secs
        } else {
            0.0
        };
        write!(
            message,
            " payloads={} payload_bytes={:.1} MB writer_io={writer_io_secs:.3}s writer_rate={writer_rate:.1} MB/s writer_idle={:.3}s prepare_worker={:.3}s source_open_worker={:.3}s source_metadata_worker={:.3}s source_close_worker={:.3}s source_read_worker={:.3}s compression_worker={:.3}s fallback_worker={:.3}s chunks={} fallbacks={} memory_budget={:.1} MB peak_in_flight={:.1} MB throttle_wait={:.3}s throttle_events={}",
            stats.payload_write_calls,
            stats.payload_bytes as f64 / (1024.0 * 1024.0),
            stats.writer_idle_secs,
            stats.prepare_worker_secs,
            stats.source_open_worker_secs,
            stats.source_metadata_worker_secs,
            stats.source_close_worker_secs,
            stats.source_read_worker_secs,
            stats.compression_worker_secs,
            stats.fallback_worker_secs,
            stats.prepared_chunk_count,
            stats.fallback_file_count,
            stats.memory_budget_bytes as f64 / (1024.0 * 1024.0),
            stats.peak_in_flight_bytes as f64 / (1024.0 * 1024.0),
            stats.throttle_wait_secs,
            stats.throttle_wait_count,
        )
        .expect("writing to String cannot fail");
    }
    message
}

fn archive_pack_progress_message(
    name: &str,
    elapsed: Duration,
    output_bytes: Option<u64>,
    interval_bytes: u64,
    interval: Duration,
    previous_output_bytes: Option<u64>,
) -> String {
    let Some(output_bytes) = output_bytes else {
        return format!(
            "Archive packing progress: name={name} elapsed={:.1}s output=pending",
            elapsed.as_secs_f64()
        );
    };
    let interval_rate = if interval.is_zero() {
        0.0
    } else {
        interval_bytes as f64 / (1024.0 * 1024.0) / interval.as_secs_f64()
    };
    let output_mb = output_bytes as f64 / (1024.0 * 1024.0);
    match previous_output_bytes.filter(|bytes| *bytes != 0) {
        Some(previous_output_bytes) => format!(
            "Archive packing progress: name={name} elapsed={:.1}s output={output_mb:.1}/{:.1} MB approx={:.1}% interval_rate={interval_rate:.1} MB/s",
            elapsed.as_secs_f64(),
            previous_output_bytes as f64 / (1024.0 * 1024.0),
            output_bytes as f64 * 100.0 / previous_output_bytes as f64,
        ),
        None => format!(
            "Archive packing progress: name={name} elapsed={:.1}s output={output_mb:.1} MB interval_rate={interval_rate:.1} MB/s",
            elapsed.as_secs_f64(),
        ),
    }
}

impl ActiveArchiveProgress {
    fn new(plan_index: usize, output_path: PathBuf) -> Self {
        let previous_output_bytes = fs::metadata(&output_path)
            .ok()
            .map(|metadata| metadata.len())
            .filter(|bytes| *bytes != 0);
        let now = Instant::now();
        Self {
            plan_index,
            output_path,
            started_at: now,
            sampled_at: now,
            output_bytes: previous_output_bytes.unwrap_or(0),
            previous_output_bytes,
        }
    }

    fn sample(&mut self, name: &str, now: Instant) -> String {
        let output_bytes = fs::metadata(&self.output_path)
            .ok()
            .map(|metadata| metadata.len());
        let interval_bytes = output_bytes
            .unwrap_or(self.output_bytes)
            .saturating_sub(self.output_bytes);
        let message = archive_pack_progress_message(
            name,
            now.duration_since(self.started_at),
            output_bytes,
            interval_bytes,
            now.duration_since(self.sampled_at),
            self.previous_output_bytes,
        );
        if let Some(output_bytes) = output_bytes {
            self.output_bytes = output_bytes;
        }
        self.sampled_at = now;
        message
    }
}

fn pack_scheduled_archives<T: ScheduledArchivePlan + Sync>(
    plans: &[T],
    worker_budget: usize,
    archive_type_for: &(impl Fn(&T) -> PackResult<String> + Sync),
    output_path_for: &(impl Fn(&T) -> PathBuf + Sync),
    pack_one: &(impl Fn(&T, usize) -> PackResult<ArchiveSummary> + Sync),
    progress: &mut impl FnMut(PackProgress) -> PackResult<()>,
) -> PackResult<Vec<ArchiveSummary>> {
    let worker_budget = worker_budget.max(1);
    if plans.len() > 1 {
        progress(PackProgress {
            phase: "pack",
            platform: "pc".to_string(),
            message: format!(
                "Packing archives with total_workers={worker_budget} general_concurrency={} texture_concurrency={}",
                MAX_ARCHIVE_PACK_CONCURRENCY.min(worker_budget),
                MAX_TEXTURE_ARCHIVE_CONCURRENCY.min(worker_budget),
            ),
            completed: 0,
            total: plans.len(),
        })?;
    }

    let mut summaries = vec![None; plans.len()];
    let mut completed = 0usize;
    let mut group_start = 0usize;
    while group_start < plans.len() {
        let texture_archive = plans[group_start].texture_archive();
        let group_len = plans[group_start..]
            .iter()
            .take_while(|plan| plan.texture_archive() == texture_archive)
            .count();
        let group_end = group_start + group_len;
        let (archive_concurrency, active_worker_budget) =
            pack_group_policy(worker_budget, plans, group_start);
        let allocation = allocate_archive_workers(active_worker_budget, archive_concurrency);

        std::thread::scope(|scope| -> PackResult<()> {
            let (sender, receiver) =
                std::sync::mpsc::channel::<(usize, usize, PackResult<ArchiveSummary>)>();
            let mut free_slots: Vec<_> = (0..archive_concurrency).rev().collect();
            let mut active_progress: Vec<Option<ActiveArchiveProgress>> =
                std::iter::repeat_with(|| None)
                    .take(archive_concurrency)
                    .collect();
            let mut next_plan_index = group_start;
            let mut active = 0usize;
            let mut first_error = None;

            while active < archive_concurrency && next_plan_index < group_end {
                let slot = free_slots.pop().expect("archive slot should be available");
                let workers_for_archive = archive_worker_count(allocation, slot);
                report_archive_pack_start(
                    &plans[next_plan_index],
                    next_plan_index,
                    plans.len(),
                    workers_for_archive,
                    active_worker_budget,
                    archive_concurrency,
                    completed,
                    archive_type_for,
                    progress,
                )?;
                let plan_index = next_plan_index;
                let plan = &plans[plan_index];
                active_progress[slot] = Some(ActiveArchiveProgress::new(
                    plan_index,
                    output_path_for(plan),
                ));
                let sender = sender.clone();
                scope.spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        pack_one(plan, workers_for_archive)
                    }))
                    .unwrap_or_else(|_| Err("archive pack worker panicked".to_string()));
                    let _ = sender.send((slot, plan_index, result));
                });
                active += 1;
                next_plan_index += 1;
            }

            let mut next_heartbeat = Instant::now() + ARCHIVE_PACK_HEARTBEAT_INTERVAL;
            while active != 0 {
                let wait = next_heartbeat.saturating_duration_since(Instant::now());
                let (slot, plan_index, result) = match receiver.recv_timeout(wait) {
                    Ok(result) => result,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        let now = Instant::now();
                        if first_error.is_none() {
                            for active_archive in active_progress.iter_mut().flatten() {
                                let plan = &plans[active_archive.plan_index];
                                if let Err(err) = progress(PackProgress {
                                    phase: "pack",
                                    platform: "pc".to_string(),
                                    message: active_archive.sample(plan.output_name(), now),
                                    completed,
                                    total: plans.len(),
                                }) {
                                    first_error = Some(err);
                                    break;
                                }
                            }
                        }
                        next_heartbeat = now + ARCHIVE_PACK_HEARTBEAT_INTERVAL;
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("archive pack worker stopped without a result".to_string());
                    }
                };
                active -= 1;
                free_slots.push(slot);
                active_progress[slot] = None;
                match result {
                    Ok(summary) => {
                        completed += 1;
                        let progress_result = progress(PackProgress {
                            phase: "pack",
                            platform: "pc".to_string(),
                            message: archive_pack_completion_message(&summary),
                            completed,
                            total: plans.len(),
                        });
                        summaries[plan_index] = Some(summary);
                        if let Err(err) = progress_result {
                            first_error.get_or_insert(err);
                        }
                    }
                    Err(err) => {
                        first_error.get_or_insert(err);
                    }
                }

                if first_error.is_none() && next_plan_index < group_end {
                    let slot = free_slots.pop().expect("archive slot should be available");
                    let workers_for_archive = archive_worker_count(allocation, slot);
                    if let Err(err) = report_archive_pack_start(
                        &plans[next_plan_index],
                        next_plan_index,
                        plans.len(),
                        workers_for_archive,
                        active_worker_budget,
                        archive_concurrency,
                        completed,
                        archive_type_for,
                        progress,
                    ) {
                        first_error = Some(err);
                        continue;
                    }
                    let plan_index = next_plan_index;
                    let plan = &plans[plan_index];
                    active_progress[slot] = Some(ActiveArchiveProgress::new(
                        plan_index,
                        output_path_for(plan),
                    ));
                    let sender = sender.clone();
                    scope.spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            pack_one(plan, workers_for_archive)
                        }))
                        .unwrap_or_else(|_| Err("archive pack worker panicked".to_string()));
                        let _ = sender.send((slot, plan_index, result));
                    });
                    active += 1;
                    next_plan_index += 1;
                }
            }

            match first_error {
                Some(err) => Err(err),
                None => Ok(()),
            }
        })?;
        group_start = group_end;
    }

    summaries
        .into_iter()
        .map(|summary| summary.ok_or_else(|| "archive pack result missing".to_string()))
        .collect()
}

pub fn pack_archive_plans(
    plans: &[PackArchivePlan],
    worker_budget: usize,
    mut progress: impl FnMut(PackProgress) -> PackResult<()>,
) -> PackResult<Vec<ArchiveSummary>> {
    let worker_budget = if worker_budget == 0 {
        default_archive_worker_budget()
    } else {
        worker_budget
    };
    pack_scheduled_archives(
        plans,
        worker_budget,
        &|plan| Ok(plan.archive_type.clone()),
        &|plan| plan.output_path.clone(),
        &pack_archive_plan,
        &mut progress,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    };
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let unique = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time went backwards")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "bsarchive-native-mod-pack-{}-{nanos}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("failed to create temp dir");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn planner_names_and_shards_archives() {
        let lod: Vec<_> = (0..12)
            .map(|idx| (format!("Meshes/Terrain/Appalachia/{idx:02}.bto"), 30_000))
            .collect();
        let cases: Vec<(Vec<(String, u64)>, u64, bool, Vec<&str>)> = vec![
            (
                vec![
                    ("Meshes/a.nif".into(), 10),
                    ("Textures/a.dds".into(), 4000),
                    ("Textures/b.dds".into(), 4000),
                ],
                9000,
                true,
                vec![
                    "B21_Test - Meshes.ba2",
                    "B21_Test - Textures1.ba2",
                    "B21_Test - Textures2.ba2",
                ],
            ),
            (
                vec![
                    ("Meshes/a.nif".into(), 10),
                    ("Scripts/a.pex".into(), 10),
                    ("Textures/a.dds".into(), 10),
                ],
                1,
                false,
                vec!["B21_Test - Main.ba2", "B21_Test - Textures.ba2"],
            ),
            (
                lod,
                100_000,
                true,
                vec![
                    "B21_Test - LOD1.ba2",
                    "B21_Test - LOD2.ba2",
                    "B21_Test - LOD3.ba2",
                ],
            ),
            (
                vec![("Textures/a.dds".into(), 5000), ("Textures/b.dds".into(), 5000)],
                14_000,
                true,
                vec!["B21_Test - Textures.ba2"],
            ),
            (
                vec![("Sound/a.fuz".into(), 5000), ("Sound/b.fuz".into(), 5000)],
                14_000,
                true,
                vec!["B21_Test - Sounds1.ba2", "B21_Test - Sounds2.ba2"],
            ),
            (
                vec![
                    ("Meshes/test.nif".into(), 10),
                    ("Scripts/test.pex".into(), 10),
                    ("readme.txt".into(), 10),
                    ("Textures/test.dds".into(), 10),
                ],
                1024 * 1024,
                true,
                vec![
                    "B21_Test - Meshes.ba2",
                    "B21_Test - Misc.ba2",
                    "B21_Test - Textures.ba2",
                ],
            ),
            (
                (0..4)
                    .map(|idx| (format!("Meshes/{idx}.nif"), 4000))
                    .collect(),
                9000,
                true,
                vec![
                    "B21_Test - Meshes.ba2",
                    "B21_Test - MeshesExtra.ba2",
                    "B21_Test - MeshesExtra1.ba2",
                    "B21_Test - MeshesExtra2.ba2",
                ],
            ),
            (
                (0..3)
                    .map(|idx| (format!("Scripts/{idx}.pex"), 4000))
                    .collect(),
                9000,
                true,
                vec![
                    "B21_Test - Misc.ba2",
                    "B21_Test - Misc1.ba2",
                    "B21_Test - Misc2.ba2",
                ],
            ),
        ];
        for (files, cap, expanded, expected) in cases {
            let entries: Vec<_> = files.iter().map(|(rel, size)| entry(rel, *size)).collect();
            let plans = plan_archive_outputs("B21_Test", &entries, "ba2", "", cap, "fo4", expanded)
                .expect("planning should succeed");
            let names: Vec<_> = plans.iter().map(|plan| plan.output_name.as_str()).collect();
            assert_eq!(names, expected);
        }
    }

    fn entry(rel: &str, size: u64) -> ArchiveEntry {
        ArchiveEntry {
            relative_path: rel.to_string(),
            source_path: PathBuf::from(rel),
            size,
            family: classify_archive_family(rel),
        }
    }

    #[test]
    fn scheduler_refills_a_finished_archive_slot_without_waiting_for_its_peer() {
        #[derive(Clone)]
        struct TestPlan {
            index: usize,
            name: String,
        }

        impl ScheduledArchivePlan for TestPlan {
            fn output_name(&self) -> &str {
                &self.name
            }

            fn file_count(&self) -> usize {
                1
            }

            fn input_bytes(&self) -> u64 {
                1
            }

            fn texture_archive(&self) -> bool {
                true
            }
        }

        let plans: Vec<_> = (0..3)
            .map(|index| TestPlan {
                index,
                name: format!("Textures{index}.ba2"),
            })
            .collect();
        let third_started = Arc::new((Mutex::new(false), Condvar::new()));
        let pack_signal = Arc::clone(&third_started);
        let pack_one = move |plan: &TestPlan, _workers| {
            if plan.index == 0 {
                let (started, wake) = &*pack_signal;
                let started = started.lock().expect("third-started mutex poisoned");
                let (started, _) = wake
                    .wait_timeout_while(started, Duration::from_secs(2), |value| !*value)
                    .expect("third-started mutex poisoned");
                if !*started {
                    return Err(
                        "third archive did not start while the first was active".to_string()
                    );
                }
            } else if plan.index == 2 {
                let (started, wake) = &*pack_signal;
                *started.lock().expect("third-started mutex poisoned") = true;
                wake.notify_all();
            }
            Ok(ArchiveSummary {
                platform: "pc".to_string(),
                name: plan.name.clone(),
                file_count: 1,
                bytes: 1,
                elapsed_secs: 0.0,
                direct_pack_stats: None,
            })
        };
        let mut messages = Vec::new();

        let summaries = pack_scheduled_archives(
            &plans,
            4,
            &|_| Ok("fo4dds".to_string()),
            &|plan| PathBuf::from(&plan.name),
            &pack_one,
            &mut |event| {
                messages.push(event.message);
                Ok(())
            },
        )
        .expect("rolling scheduler should refill the free slot");

        assert_eq!(
            summaries
                .iter()
                .map(|summary| summary.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Textures0.ba2", "Textures1.ba2", "Textures2.ba2"]
        );
        let completions: Vec<_> = messages
            .iter()
            .filter(|message| message.starts_with("Archive packed native:"))
            .collect();
        assert!(completions[0].contains("Textures1.ba2"));
    }

    #[test]
    fn unreadable_reference_archive_is_ignored() {
        let dir = TestDir::new();
        let archive_path = dir.path.join("B21_Test - Main.ba2");
        fs::write(&archive_path, b"not a ba2").unwrap();

        let members =
            archive_member_list(&archive_path).expect("corrupt archive should be ignored");

        assert!(members.is_empty());
    }

    #[test]
    fn terrain_paths_route_land_assets_to_generic_families() {
        let f = classify_archive_family;
        assert_eq!(
            f("Textures/Terrain/Appalachia/lswamprocks01_g.dds"),
            ArchiveFamily::Textures
        );
        assert_eq!(
            f("Materials/Terrain/Appalachia/blend.bgsm"),
            ArchiveFamily::Materials
        );
        assert_eq!(f("Terrain/Appalachia.btd4"), ArchiveFamily::Main);
        // lodgen terrain-LOD quad tiles stay LOD, not Terrain.
        assert_eq!(
            f("Textures/Terrain/Appalachia/appalachia.16.-110.-77.dds"),
            ArchiveFamily::Lod
        );
        assert_eq!(
            f("Textures/Terrain/Appalachia/appalachia.16.-110.-77_msn.dds"),
            ArchiveFamily::Lod
        );
        assert_eq!(
            f("Textures/Terrain/Appalachia/Objects/hybrid/lod/x_lod_0_d.dds"),
            ArchiveFamily::Lod
        );
        assert_eq!(
            f("Meshes/Terrain/Appalachia/Objects/App.4.0.0.bto"),
            ArchiveFamily::Lod
        );
        assert_eq!(f("Textures/Weapons/gun_d.dds"), ArchiveFamily::Textures);
        assert_eq!(f("Materials/Weapons/gun.bgsm"), ArchiveFamily::Materials);
        assert_eq!(f("data/Textures/a.dds"), ArchiveFamily::Textures);
        assert_eq!(f("Data/Meshes/a.nif"), ArchiveFamily::Meshes);
        assert_eq!(
            f("Meshes/AnimTextData/AnimationEventInfo/123.txt"),
            ArchiveFamily::Meshes
        );
    }

    #[test]
    fn planner_keeps_lod_texture_arrays_and_their_index_out_of_dx10_archives() {
        let entries = vec![
            entry("Textures/Terrain/W/Objects/W.Objects.dds", 10),
            entry("Textures/Terrain/W/Objects/W.InstanceArray.dds", 10),
            entry("Textures/Terrain/W/Objects/W.InstanceArray_n.dds", 10),
            entry("Textures/Terrain/W/Objects/W.InstanceArray_s.dds", 10),
            entry("Textures/Terrain/W/Objects/W.InstanceArray.txt", 10),
        ];
        for expanded in [true, false] {
            let plans = plan_archive_outputs("B21_Test", &entries, "ba2", "", 1024 * 1024, "fo4", expanded)
                .expect("planning should succeed");
            let paths = |texture_archive: bool| {
                let mut paths: Vec<&str> = plans
                    .iter()
                    .filter(|plan| plan.texture_archive == texture_archive)
                    .flat_map(|plan| plan.entries.iter().map(|entry| entry.relative_path.as_str()))
                    .collect();
                paths.sort_unstable();
                paths
            };
            assert_eq!(paths(true), vec!["Textures/Terrain/W/Objects/W.Objects.dds"], "expanded={expanded}");
            assert_eq!(
                paths(false),
                vec![
                    "Textures/Terrain/W/Objects/W.InstanceArray.dds",
                    "Textures/Terrain/W/Objects/W.InstanceArray.txt",
                    "Textures/Terrain/W/Objects/W.InstanceArray_n.dds",
                    "Textures/Terrain/W/Objects/W.InstanceArray_s.dds",
                ],
                "expanded={expanded}"
            );
        }
    }

    #[test]
    fn planner_compacts_lod_and_terrain_dds_into_textures() {
        let entries = vec![
            entry("Meshes/Terrain/Appalachia/Objects/a.bto", 10),
            entry("Textures/Actors/a.dds", 10),
            entry("Textures/Terrain/Appalachia/Appalachia.4.0.0.dds", 10),
            entry("Materials/Terrain/Appalachia/blend.bgsm", 10),
            entry("Textures/Terrain/Appalachia/lswamprocks01_d.dds", 10),
        ];
        let plans =
            plan_archive_outputs("B21_Test", &entries, "ba2", "", 1024 * 1024, "fo4", false)
                .expect("planning should succeed");
        let by_label: HashMap<_, _> = plans
            .iter()
            .map(|plan| (plan.label.as_str(), plan))
            .collect();

        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].label, "Main");
        assert_eq!(plans[1].label, "Textures");
        assert_eq!(
            by_label["Main"]
                .entries
                .iter()
                .map(|entry| entry.relative_path.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Meshes/Terrain/Appalachia/Objects/a.bto",
                "Materials/Terrain/Appalachia/blend.bgsm",
            ]
        );
        assert_eq!(
            by_label["Textures"]
                .entries
                .iter()
                .map(|entry| entry.relative_path.as_str())
                .collect::<Vec<_>>(),
            vec![
                "Textures/Actors/a.dds",
                "Textures/Terrain/Appalachia/Appalachia.4.0.0.dds",
                "Textures/Terrain/Appalachia/lswamprocks01_d.dds",
            ]
        );
        assert!(by_label["Textures"].texture_archive);
        assert!(!by_label.contains_key("LODTextures"));
        assert!(!by_label.contains_key("TerrainTextures"));
    }
}
