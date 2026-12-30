//! Builds a previsbine repair patch for a load order from a check report.
//!
//! The patch is one full ESP or ESM (never ESL) holding the rebuilt CELLs, with `<Patch> - Main.ba2`
//! (group NIFs and tomes), `<Patch> - Geometry.csg` and `<Patch>.cdx` beside it. Only the output
//! folder is written; install it like any mod, loaded last.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::json;

use crate::asset_index::DataSource;
use crate::detect::{self, Action, CheckReport, CheckRequest};
use crate::error::{PrevisError, Result};
use crate::generation::GenerationSummary;
use crate::patch::{self, IntoPluginRequest, PatchRequest, SeedReport, SeedRequest, SkippedCell};
use crate::precombine_generation::{self, Summary as PrecombineSummary};
use crate::plugin::{HEADER_SIZE, SubrecordIter};
use crate::precombine_stage::PrecombineRequest;
use crate::stage::PlanRequest;

pub const DEFAULT_PATCH_NAME: &str = "ModBox21 Previs Repair.esp";

const LIGHT_FLAG: u32 = 0x200;
const MASTER_FLAGS: u32 = 0x201;

pub struct LoadOrderSpec {
    pub plugins: Vec<PathBuf>,
    /// Lowest priority first.
    pub data_sources: Vec<DataSource>,
    pub base_plugins: Vec<String>,
}

pub struct BuildOptions {
    pub work_dir: PathBuf,
    pub patch_name: String,
    pub into_plugin: Option<PathBuf>,
    pub pack: bool,
    pub required_masters: Vec<String>,
    pub plugin_type: String,
    pub workers: Option<usize>,
    pub small_model_cull: bool,
    pub outdoor_gates: bool,
    pub date: u16,
}

pub struct PatchOutcome {
    pub cells: Vec<String>,
    pub unchanged: Vec<String>,
    pub added_cells: Vec<String>,
    /// The writer's full report (`patch::PatchReport` or `patch::IntoPluginReport`), as `report.json` holds it.
    pub report: serde_json::Value,
}

fn to_value(report: &impl Serialize) -> Result<serde_json::Value> {
    serde_json::to_value(report).map_err(|e| PrevisError::invalid(e.to_string()))
}

pub struct BuildResult {
    pub patch: Option<PathBuf>,
    pub archive: Option<PathBuf>,
    pub seed: SeedReport,
    pub precombines: Option<PrecombineSummary>,
    pub previs: Option<GenerationSummary>,
    pub patch_outcome: Option<PatchOutcome>,
    pub recheck: Option<CheckReport>,
}

impl BuildResult {
    pub fn skipped(&self) -> &[SkippedCell] {
        &self.seed.skipped
    }
}

fn header_flags(path: &Path) -> Result<u32> {
    use std::io::Read;
    let io = |e| PrevisError::io(path.display().to_string(), e);
    let mut header = Vec::with_capacity(12);
    source_vfs::open(path).map_err(io)?.take(12).read_to_end(&mut header).map_err(io)?;
    Ok(if header.len() == 12 { u32::from_le_bytes([header[8], header[9], header[10], header[11]]) } else { 0 })
}

/// The author every patch of this tool names in its header.
fn is_our_patch(path: &Path) -> Result<bool> {
    let data = source_vfs::read(path).map_err(io_error(path))?;
    let size = data.get(4..8).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    let header = data.get(HEADER_SIZE..HEADER_SIZE + size).unwrap_or_default();
    Ok(SubrecordIter::new(header).any(|(signature, value)| &signature == b"CNAM" && value == patch::PATCH_AUTHOR))
}

fn extension_is(path: &Path, extensions: &[&str]) -> bool {
    path.extension().is_some_and(|e| extensions.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

pub fn is_light_plugin(path: &Path) -> Result<bool> {
    Ok(extension_is(path, &["esl"]) || header_flags(path)? & LIGHT_FLAG != 0)
}

/// Whether the game loads the plugin with the masters (.esm/.esl, or the ESM or ESL flag), ahead of every plain ESP.
pub fn loads_as_master(path: &Path) -> Result<bool> {
    Ok(extension_is(path, &["esm", "esl"]) || header_flags(path)? & MASTER_FLAGS != 0)
}

/// Form keys whose precombines are rebuilt, and every CELL the seed needs: those plus each previs
/// target, as its whole exterior cluster.
pub fn select_cells(report: &CheckReport) -> (Vec<String>, Vec<String>) {
    let rebuilds = |action: Option<Action>| matches!(action, Some(Action::RebuildPrevis | Action::RebuildPrecombines));
    let precombine: BTreeSet<String> = report
        .cells
        .iter()
        .filter(|c| c.action == Some(Action::RebuildPrecombines))
        .map(|c| c.form_key.clone())
        .collect();
    let mut seed = precombine.clone();
    for cell in report.cells.iter().filter(|c| rebuilds(c.action)) {
        let cluster = cell.cluster.as_ref().and_then(|key| report.clusters.iter().find(|c| &c.form_key == key));
        match cluster.filter(|c| c.grid.is_some()) {
            Some(cluster) => seed.extend(cluster.members.iter().cloned()),
            None => {
                seed.insert(cell.form_key.clone());
            }
        }
    }
    for cluster in report.clusters.iter().filter(|c| rebuilds(c.action)) {
        seed.extend(cluster.members.iter().cloned());
    }
    (precombine.into_iter().collect(), seed.into_iter().collect())
}

fn stem_lower(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase()
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn io_error(path: &Path) -> impl Fn(std::io::Error) -> PrevisError + '_ {
    move |e| PrevisError::io(path.display().to_string(), e)
}

fn has_dotted_file(dir: &Path) -> Result<bool> {
    for entry in fs::read_dir(dir).map_err(io_error(dir))? {
        let entry = entry.map_err(io_error(dir))?;
        let path = entry.path();
        let found = if source_vfs::is_dir(&path) { has_dotted_file(&path)? } else { entry.file_name().to_string_lossy().contains('.') };
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).map_err(io_error(to))?;
    for entry in fs::read_dir(from).map_err(io_error(from))? {
        let entry = entry.map_err(io_error(from))?;
        let target = to.join(entry.file_name());
        if source_vfs::is_dir(&entry.path()) {
            copy_tree(&entry.path(), &target)?;
        } else {
            source_vfs::copy(entry.path(), &target).map_err(io_error(&target))?;
        }
    }
    Ok(())
}

fn resolved(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Rebuilds the report's CELLs into a new patch plugin, or with `into_plugin` into a copy of that
/// load-order plugin written to `output_dir`.
///
/// A patch is a plain ESP or, with `plugin_type` `"esm"`, an ESM; it is an ESP whenever it masters a
/// plain ESP, which an ESM would load ahead of. A plugin copy keeps its own records and takes only
/// the stamps; its files are named after it. With `pack` they go in `<Plugin> - Main.ba2` unless the
/// plugin already ships one, else they stay loose. A patch masters `required_masters` whether or not
/// it copies anything from them.
pub fn build_patch(
    spec: &LoadOrderSpec,
    report: &CheckReport,
    output_dir: &Path,
    options: &BuildOptions,
    log: &dyn Fn(&str),
) -> Result<BuildResult> {
    let work_dir = options.work_dir.as_path();
    let into_plugin = options.into_plugin.as_deref();
    let mut patch_name;
    let plugins: Vec<PathBuf>;
    if let Some(into) = into_plugin {
        patch_name = file_name(into);
        if !spec.plugins.iter().any(|p| file_name(p).eq_ignore_ascii_case(&patch_name)) {
            return Err(PrevisError::invalid(format!("{patch_name} is not in the load order")));
        }
        if is_light_plugin(into)? {
            return Err(PrevisError::invalid(format!(
                "{patch_name} is a light (ESL) plugin; the game ignores previsbines in those"
            )));
        }
        plugins = spec.plugins.clone();
    } else {
        if !matches!(options.plugin_type.as_str(), "esp" | "esm") {
            return Err(PrevisError::invalid("the patch must be an esp or an esm"));
        }
        let patch_stem = Path::new(&options.patch_name).file_stem().unwrap_or_default().to_string_lossy().into_owned();
        patch_name = format!("{patch_stem}.{}", options.plugin_type);
        let key = patch_stem.to_lowercase();
        plugins = spec.plugins.iter().filter(|p| !(stem_lower(p) == key && extension_is(p, &["esp", "esm"]))).cloned().collect();
        if plugins.len() != spec.plugins.len() {
            log(&format!("Left the existing {patch_stem} out of the load order"));
        }
    }
    let mut stem = Path::new(&patch_name).file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let (precombine_cells, seed_cells) = select_cells(report);
    if seed_cells.is_empty() {
        return Err(PrevisError::invalid("the report has no CELLs to rebuild"));
    }
    let _ = fs::remove_dir_all(work_dir);
    let data_dir = work_dir.join("data");
    fs::create_dir_all(&data_dir).map_err(io_error(&data_dir))?;

    log(&format!("Copying {} CELL(s) into the seed", seed_cells.len()));
    let seed_request: SeedRequest = serde_json::from_value(json!({
        "plugins": plugins,
        "base_plugins": spec.base_plugins,
        "cells": seed_cells,
        "precombine_cells": precombine_cells,
        "output": work_dir.join(&patch_name),
        "date": options.date,
        "stand_in": into_plugin.is_some(),
        "required_masters": if into_plugin.is_some() { vec![] } else { options.required_masters.clone() },
    }))
    .map_err(|e| PrevisError::invalid(e.to_string()))?;
    let seed = patch::write_seed(&seed_request)?;
    for skip in &seed.skipped {
        log(&format!("Skipped {}: {}", skip.form_key, skip.reason));
    }
    let seed_ids: Vec<(&str, u32)> = seed.cells.iter().filter(|c| !c.context).map(|c| (c.form_key.as_str(), c.form_id)).collect();
    if seed_ids.is_empty() {
        return Ok(BuildResult { patch: None, archive: None, seed, precombines: None, previs: None, patch_outcome: None, recheck: None });
    }
    if into_plugin.is_none() && patch_name.to_lowercase().ends_with(".esm") {
        let mut plain = vec![];
        for master in &seed.masters {
            if let Some(path) = plugins.iter().find(|p| file_name(p).eq_ignore_ascii_case(master))
                && !loads_as_master(path)?
            {
                plain.push(master.as_str());
            }
        }
        if !plain.is_empty() {
            patch_name = format!("{stem}.esp");
            log(&format!("Writing {patch_name} instead of an ESM: it masters {}, which an ESM would load ahead of", plain.join(", ")));
        }
    }

    let mut loose: Vec<PathBuf> = vec![];
    let mut archives: Vec<PathBuf> = vec![];
    for source in &spec.data_sources {
        match source {
            DataSource::Loose { path } => loose.push(path.clone()),
            DataSource::Archive { path } => archives.push(path.clone()),
        }
    }
    let mut master_dirs: Vec<PathBuf> = vec![];
    for parent in plugins.iter().map(|p| p.parent().map(Path::to_path_buf).unwrap_or_default()) {
        if !master_dirs.contains(&parent) {
            master_dirs.push(parent);
        }
    }
    let loose_roots: Vec<PathBuf> = std::iter::once(data_dir.clone()).chain(loose.iter().rev().cloned()).collect();
    let archives: Vec<PathBuf> = archives.into_iter().rev().collect();
    let pool = || crate::worker_pool(options.workers);

    let rebuild: Vec<u32> = precombine_cells.iter().filter_map(|key| seed_ids.iter().find(|(k, _)| k == key).map(|(_, id)| *id)).collect();
    let mut precombines = None;
    let mut resources = None;
    if !rebuild.is_empty() {
        log(&format!("Building precombines for {} CELL(s)", rebuild.len()));
        let request = PrecombineRequest {
            read_from: None,
            plugin: seed.plugin.clone(),
            master_dirs: master_dirs.clone(),
            loose_roots: loose_roots.clone(),
            archives: archives.clone(),
            output_dir: data_dir.clone(),
            interior_cdx_only: false,
            single_cdx: true,
            cells: Some(rebuild),
            skip_own_cells: Vec::new(),
            join_exterior_shapes: true,
            share_exterior_shadows: false,
        };
        let (summary, index) = pool().install(|| -> Result<_> {
            let prepared = precombine_generation::prepare(
                &request,
                &work_dir.join("precombine_report.json"),
                &work_dir.join("precombine_timing.json"),
                &|_, _| {},
            )?;
            prepared.finalize_with_resources(options.date)
        })?;
        log(&format!(
            "Precombined {} CELL(s) into {} group(s); {} outside the supported subset",
            summary.cells, summary.groups, summary.skipped_unsupported
        ));
        precombines = Some(summary);
        resources = Some(index);
    }

    log("Solving previs");
    let plan: PlanRequest = serde_json::from_value(json!({
        "plugin": seed.plugin,
        "master_dirs": master_dirs,
        "loose_roots": loose_roots,
        "archives": archives,
        "single_cdx": true,
        "scene_dir": work_dir.join("scenes"),
        "worlds": [],
        "interiors": true,
        "accept_reference_layer": false,
        "small_model_cull": options.small_model_cull,
        "outdoor_gates": options.outdoor_gates,
        "solve_into": data_dir,
        // The rest of the seed is context: the ring previs reads targets from.
        "cells": seed_ids.iter().map(|(_, id)| id).collect::<Vec<_>>(),
    }))
    .map_err(|e| PrevisError::invalid(e.to_string()))?;
    let previs = pool().install(|| -> Result<_> {
        let prepared = crate::generation::prepare_with_resources(
            &plan,
            &work_dir.join("previs_plan.json"),
            &work_dir.join("previs_timing.json"),
            &|_, _| {},
            resources,
        )?;
        prepared.finalize(options.date, false)
    })?;
    for warning in &previs.warnings {
        log(warning);
    }
    log(&format!("Solved {} previs cluster(s); {} outside the supported subset", previs.generated, previs.skipped_unsupported));

    fs::create_dir_all(output_dir).map_err(io_error(output_dir))?;
    let patch_path = output_dir.join(&patch_name);
    let outcome = if let Some(into) = into_plugin {
        if resolved(&patch_path) == resolved(into) {
            return Err(PrevisError::invalid("write the stamped copy somewhere other than the plugin itself"));
        }
        let written = patch::write_into_plugin(&IntoPluginRequest { seed: clone_seed(&seed)?, target: into.to_path_buf(), output: patch_path.clone() })?;
        log(&format!(
            "Wrote {patch_name} with new previsbines for {} CELL(s); {} could not be rebuilt",
            written.cells.len(),
            written.unchanged.len()
        ));
        if !written.added_cells.is_empty() {
            log(&format!(
                "{patch_name} now also overrides {} CELL(s) its previs clusters need: {}",
                written.added_cells.len(),
                written.added_cells.join(", ")
            ));
        }
        if written.added_children > 0 {
            log(&format!(
                "{patch_name} now overrides {} master reference(s) only to keep their date before the new precombines",
                written.added_children
            ));
        }
        let report = to_value(&written)?;
        PatchOutcome { cells: written.cells, unchanged: written.unchanged, added_cells: written.added_cells, report }
    } else {
        let esm = patch_name.to_lowercase().ends_with(".esm");
        let written = patch::write_patch(&PatchRequest { seed: clone_seed(&seed)?, output: patch_path.clone(), esm })?;
        log(&format!(
            "Wrote {patch_name} with {} CELL(s); {} could not be rebuilt and were left out",
            written.cells.len(),
            written.unchanged.len()
        ));
        let report = to_value(&written)?;
        PatchOutcome { cells: written.cells, unchanged: written.unchanged, added_cells: vec![], report }
    };
    stem = Path::new(&patch_name).file_stem().unwrap_or_default().to_string_lossy().into_owned();
    if into_plugin.is_none() {
        // Loaded beside the new patch, an earlier one of the other type would stamp the same CELLs with files that are gone.
        let earlier = patch_path.with_extension(if patch_name.to_lowercase().ends_with(".esm") { "esp" } else { "esm" });
        if source_vfs::is_file(&earlier) {
            if is_our_patch(&earlier)? {
                fs::remove_file(&earlier).map_err(io_error(&earlier))?;
                log(&format!("Removed the earlier {}", file_name(&earlier)));
            } else {
                log(&format!("Left {} in place: it is not a patch of this tool", file_name(&earlier)));
            }
        }
    }
    for sidecar in [format!("{stem} - Geometry.csg"), format!("{stem}.cdx")] {
        let (source, target) = (work_dir.join(&sidecar), output_dir.join(&sidecar));
        if source_vfs::is_file(&source) {
            source_vfs::copy(&source, &target).map_err(io_error(&target))?;
        } else if source_vfs::exists(&target) {
            fs::remove_file(&target).map_err(io_error(&target))?;
        }
    }

    let archive_path = output_dir.join(format!("{stem} - Main.ba2"));
    if source_vfs::exists(&archive_path) {
        fs::remove_file(&archive_path).map_err(io_error(&archive_path))?;
    }
    let shipped = into_plugin.is_some_and(|p| p.parent().is_some_and(|d| source_vfs::exists(&d.join(archive_path.file_name().unwrap()))));
    let mut new_sources = vec![];
    let archive = if !has_dotted_file(&data_dir)? {
        None
    } else if options.pack && !shipped {
        log(&format!("Packing {}", file_name(&archive_path)));
        bsarchive_native::pack::pack_archive(
            &data_dir,
            &archive_path,
            // Players install this on 1.10.163 too, which refuses a BA2 above version 1; AE reads both.
            "fo4og",
            true,
            bsarchive_native::pack::archive_type_default_level("fo4og"),
            false,
            None,
            None,
            Default::default(),
        )
        .map_err(|e| PrevisError::invalid(format!("packing {}: {e}", archive_path.display())))?;
        new_sources.push(DataSource::Archive { path: archive_path.clone() });
        Some(archive_path)
    } else {
        if shipped {
            log(&format!("{patch_name} already ships {}; the meshes and tomes stay loose for you to add to it", file_name(&archive_path)));
        }
        copy_tree(&data_dir, output_dir)?;
        new_sources.push(DataSource::Loose { path: output_dir.to_path_buf() });
        None
    };

    log("Checking the load order with the new previsbines");
    let mut stamped_plugins: Vec<PathBuf> = plugins
        .iter()
        .map(|p| if file_name(p).eq_ignore_ascii_case(&patch_name) { patch_path.clone() } else { p.clone() })
        .collect();
    if into_plugin.is_none() {
        stamped_plugins.push(patch_path.clone());
    }
    let mut data_sources = spec.data_sources.clone();
    data_sources.extend(new_sources);
    let recheck_request = CheckRequest {
        plugins: stamped_plugins,
        data_sources,
        base_plugins: spec.base_plugins.clone(),
        fixer_plugins: detect::default_fixer_plugins(),
        options: Default::default(),
    };
    let recheck = pool().install(|| detect::check(&recheck_request, &|_: &str, _: usize, _: usize| {}))?;
    let report_path = output_dir.join(format!("{stem} - report.json"));
    let summary = json!({
        "seed": seed,
        "precombines": precombines,
        "previs": previs,
        "patch": outcome.report,
        "recheck_summary": recheck.summary,
    });
    let body = serde_json::to_vec_pretty(&summary).map_err(|e| PrevisError::invalid(e.to_string()))?;
    fs::write(&report_path, body).map_err(io_error(&report_path))?;
    Ok(BuildResult {
        patch: Some(patch_path),
        archive,
        seed,
        precombines,
        previs: Some(previs),
        patch_outcome: Some(outcome),
        recheck: Some(recheck),
    })
}

/// `SeedReport` is consumed by each writer request but still reported afterwards.
fn clone_seed(seed: &SeedReport) -> Result<SeedReport> {
    let value = serde_json::to_value(seed).map_err(|e| PrevisError::invalid(e.to_string()))?;
    serde_json::from_value(value).map_err(|e| PrevisError::invalid(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::{CellReport, CheckSummary, ClusterReport};

    fn cell(key: &str, action: Option<Action>, cluster: Option<&str>) -> CellReport {
        CellReport {
            form_key: key.into(),
            editor_id: None,
            world: None,
            grid: None,
            interior: true,
            winning_plugin: "A.esp".into(),
            overridden_by_mod: false,
            cluster: cluster.map(String::from),
            action,
            findings: vec![],
        }
    }

    fn cluster(key: &str, grid: Option<(i32, i32)>, members: &[&str], action: Option<Action>) -> ClusterReport {
        ClusterReport {
            form_key: key.into(),
            world: None,
            grid,
            members: members.iter().map(|m| m.to_string()).collect(),
            previs_owner: None,
            action,
            findings: vec![],
        }
    }

    #[test]
    fn select_cells_expands_exterior_clusters_only() {
        let report = CheckReport {
            summary: CheckSummary::default(),
            cells: vec![
                cell("2:A", Some(Action::RebuildPrecombines), None),
                cell("1:A", Some(Action::RebuildPrevis), Some("9:A")),
                cell("3:A", Some(Action::RebuildPrevis), Some("8:A")),
                cell("4:A", Some(Action::Fix), None),
            ],
            clusters: vec![
                cluster("9:A", Some((0, 0)), &["9:A", "A:A"], Some(Action::RebuildPrevis)),
                cluster("8:A", None, &["8:A"], None),
            ],
        };
        let (precombine, seed) = select_cells(&report);
        assert_eq!(precombine, ["2:A"]);
        assert_eq!(seed, ["2:A", "3:A", "9:A", "A:A"]);
    }

    #[test]
    fn only_patches_of_this_tool_may_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = |name: &str, author: &[u8]| {
            let mut header = Vec::new();
            crate::metadata::encode_subrecord(&mut header, b"HEDR", &[0; 12]);
            crate::metadata::encode_subrecord(&mut header, b"CNAM", author);
            let path = dir.path().join(name);
            fs::write(&path, [b"TES4".as_slice(), &(header.len() as u32).to_le_bytes(), &[0; 16], &header].concat()).unwrap();
            path
        };
        assert!(is_our_patch(&plugin("Patch.esp", patch::PATCH_AUTHOR)).unwrap());
        assert!(!is_our_patch(&plugin("Mine.esp", b"Somebody\0")).unwrap());
        fs::write(dir.path().join("Broken.esp"), b"TES4").unwrap();
        assert!(!is_our_patch(&dir.path().join("Broken.esp")).unwrap());
    }

    #[test]
    fn empty_report_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let report = CheckReport { summary: CheckSummary::default(), cells: vec![], clusters: vec![] };
        let spec = LoadOrderSpec { plugins: vec![], data_sources: vec![], base_plugins: vec![] };
        let options = BuildOptions {
            work_dir: dir.path().join("work"),
            patch_name: DEFAULT_PATCH_NAME.into(),
            into_plugin: None,
            pack: true,
            required_masters: vec![],
            plugin_type: "esp".into(),
            workers: Some(1),
            small_model_cull: false,
            outdoor_gates: false,
            date: 0,
        };
        let error = build_patch(&spec, &report, dir.path(), &options, &|_| {}).err().unwrap();
        assert_eq!(error.to_string(), "invalid: the report has no CELLs to rebuild");
    }

    /// Replaces the temp folders with placeholders, `\` with `/`, and zeroes every `*seconds` number.
    fn normalise(value: &mut serde_json::Value, folders: &[(String, &str)]) {
        match value {
            serde_json::Value::String(text) => {
                for (folder, label) in folders {
                    *text = text.replace(folder.as_str(), label);
                }
                *text = text.replace('\\', "/");
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(|v| normalise(v, folders)),
            serde_json::Value::Object(map) => {
                for (key, item) in map.iter_mut() {
                    if key.ends_with("seconds") && item.is_number() {
                        *item = serde_json::json!(0.0);
                    } else {
                        normalise(item, folders);
                    }
                }
            }
            _ => {}
        }
    }

    /// `$MK_PARITY_DIR/k3/previs_build`: `fixture/` (the input tree) and `expected/` (the expected output folder, with
    /// `report.json` normalised the same way as here).
    #[test]
    fn build_patch_matches_the_baseline_on_a_tiny_fixture() {
        let golden = match std::env::var_os("MK_PARITY_DIR") {
            Some(dir) => PathBuf::from(dir).join("k3").join("previs_build"),
            None => return,
        };
        if !source_vfs::is_dir(&golden.join("expected")) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        copy_tree(&golden.join("fixture"), &data).unwrap();
        let plugins = vec![data.join("Fallout4.esm")];
        let data_sources = vec![DataSource::Loose { path: data.clone() }];
        let request = CheckRequest {
            plugins: plugins.clone(),
            data_sources: data_sources.clone(),
            base_plugins: vec!["Fallout4.esm".into()],
            fixer_plugins: detect::default_fixer_plugins(),
            options: detect::CheckOptions { rebuild_all: true, ..Default::default() },
        };
        let report = crate::worker_pool(Some(1)).install(|| detect::check(&request, &|_: &str, _: usize, _: usize| {})).unwrap();
        let spec = LoadOrderSpec { plugins, data_sources, base_plugins: vec!["Fallout4.esm".into()] };
        let (output, work) = (temp.path().join("out"), temp.path().join("out-work"));
        let options = BuildOptions {
            work_dir: work.clone(),
            patch_name: DEFAULT_PATCH_NAME.into(),
            into_plugin: None,
            pack: true,
            required_masters: vec![],
            plugin_type: "esp".into(),
            workers: Some(1),
            small_model_cull: false,
            outdoor_gates: false,
            date: crate::metadata::pack_generation_date(2026, 10, 11).unwrap(),
        };
        build_patch(&spec, &report, &output, &options, &|_| {}).unwrap();

        let folders = [(work.to_string_lossy().into_owned(), "<WORK>"), (output.to_string_lossy().into_owned(), "<OUT>"), (data.to_string_lossy().into_owned(), "<DATA>")];
        let mut expected_names: Vec<String> = fs::read_dir(golden.join("expected")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        let mut actual_names: Vec<String> = fs::read_dir(&output).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        expected_names.sort();
        actual_names.sort();
        assert_eq!(actual_names, expected_names, "output folder listing");
        for name in &expected_names {
            let expected = source_vfs::read(golden.join("expected").join(name)).unwrap();
            let actual = source_vfs::read(output.join(name)).unwrap();
            if name.ends_with("report.json") {
                let mut actual: serde_json::Value = serde_json::from_slice(&actual).unwrap();
                normalise(&mut actual, &folders);
                let expected: serde_json::Value = serde_json::from_slice(&expected).unwrap();
                assert_eq!(actual, expected, "{name}");
            } else if name.ends_with(".ba2") {
                // The build packs a different BA2 body on every run; only its size is stable.
                assert_eq!(actual.len(), expected.len(), "{name} size");
                assert_eq!(actual[4..8], 1u32.to_le_bytes(), "{name} loads on 1.10.163");
            } else {
                assert!(actual == expected, "{name} differs ({} vs {} bytes)", actual.len(), expected.len());
            }
        }
    }
}
