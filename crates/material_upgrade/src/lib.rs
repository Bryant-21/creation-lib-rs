//! FO4 material/texture-set upgrade to BGSM v22+ (PBR): `_s` + BGSM v2 to `_r`/`_l` + BGSM v22, NIF texture-set slots 8/9,
//! and a staged raw-terrain layer bank. Callers only parse options and show reports.

use serde::Serialize;

pub mod bgsm_v22;
pub mod classify;
pub mod execute;
pub mod kernels;
#[cfg(feature = "game-data")]
pub mod mod_upgrade;
pub mod options;
pub mod pbr_core;
pub mod plan;
pub mod sources;
pub mod terrain;
pub mod terrain_btd4;

use crate::execute::{REPORT_PATH, RunResult};
use crate::options::UpgradeOptions;
use crate::plan::{Plan, Summary, Unit};
use crate::sources::AssetSources;

#[derive(Serialize)]
pub struct Report<'a> {
    pub dry_run: bool,
    pub output: String,
    pub summary: Summary,
    pub units: &'a [Unit],
    pub texture_outputs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<&'a RunResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terrain_sidecars: Option<&'a terrain_btd4::SidecarRun>,
}

pub fn report<'a>(
    plan: &'a Plan,
    opts: &UpgradeOptions,
    result: Option<&'a RunResult>,
    terrain_sidecars: Option<&'a terrain_btd4::SidecarRun>,
) -> Report<'a> {
    Report {
        dry_run: result.is_none(),
        output: opts.output.display().to_string(),
        summary: plan.summary(),
        units: &plan.units,
        texture_outputs: plan.textures.iter().flat_map(|t| t.outputs()).collect(),
        result,
        terrain_sidecars,
    }
}

pub fn plan_upgrade(opts: &UpgradeOptions) -> Result<(Plan, AssetSources), String> {
    let all: Vec<_> = opts.base_sources.iter().chain(&opts.sources).chain(&opts.overlay_sources).cloned().collect();
    let sources = AssetSources::open(&all)?;
    let plan = plan::build_plan(opts, &sources)?;
    Ok((plan, sources))
}

/// Plan, execute and write `materialupgrade/upgrade_report.json` into the output mod.
pub fn run_upgrade(
    opts: &UpgradeOptions,
    progress: &mut dyn FnMut(usize, usize, &str) -> bool,
) -> Result<String, String> {
    if opts.output.as_os_str().is_empty() {
        return Err("an output mod folder is required".into());
    }
    let (plan, sources) = plan_upgrade(opts)?;
    let result = execute::execute(&plan, opts, &sources, progress);
    let sidecars = (opts.include_terrain && opts.terrain_sidecars && !result.cancelled)
        .then(|| terrain_btd4::write_sidecars(&plan, opts));
    let text = serde_json::to_string_pretty(&report(&plan, opts, Some(&result), sidecars.as_ref()))
        .map_err(|err| err.to_string())?;
    if !result.cancelled {
        let path = opts.output.join(REPORT_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|err| err.to_string())?;
        std::fs::write(&path, &text).map_err(|err| format!("{}: {err}", path.display()))?;
    }
    Ok(text)
}

pub fn plan_upgrade_report(opts: &UpgradeOptions) -> Result<String, String> {
    let (plan, _) = plan_upgrade(opts)?;
    serde_json::to_string_pretty(&report(&plan, opts, None, None)).map_err(|err| err.to_string())
}

/// Given the replace set, returns the material/texture-set keys still upgraded.
pub fn select_upgrade_keys(opts: &UpgradeOptions) -> Result<Vec<String>, String> {
    let (plan, _) = plan_upgrade(opts)?;
    Ok(plan.units.iter().filter(|u| u.is_upgrade()).map(|u| u.key.clone()).collect())
}
