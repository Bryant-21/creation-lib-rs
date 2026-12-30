//! Whole-plugin previs planning: every exterior cluster and interior CELL.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::assets::AssetResolver;
use crate::eligibility::{Eligibility, TargetSpace};
use crate::error::{PrevisError, Result};
use crate::metadata::CellMetadata;
use crate::precombine_stage::XcriEntry;
use crate::previs::{self, ClusterPlan, Context, ModelCache, PlannedReference, WorkingSet};
use crate::records::{self, ReferencePolicy};
use crate::scene::{SceneBuilder, SceneSink, TeeSink, exterior_volume};
use crate::jobs::{Cluster, LocalJobs, StageJobs};
use crate::sha256_hex;
use regen_core::JobCx;
use crate::umbra_solve::{Aabb, GpuStats, Occupancy, OccupancySink, OccupancyTiming, Reach, SolveParams, SolveTiming, Solved, scene_volume, solve_occupancy_profiled};

#[derive(Debug, Deserialize)]
pub struct PlanRequest {
    pub plugin: PathBuf,
    pub master_dirs: Vec<PathBuf>,
    /// Loose asset roots (each containing `meshes\`, `materials\`), highest priority first.
    pub loose_roots: Vec<PathBuf>,
    pub archives: Vec<PathBuf>,
    /// Where scene files go: every planned scene without `solve_into`, and
    /// with it only when `keep_scenes` asks for them (for debugging).
    pub scene_dir: PathBuf,
    #[serde(default)]
    pub worlds: Vec<String>,
    #[serde(default)]
    pub interiors: bool,
    #[serde(default)]
    pub accept_reference_layer: bool,
    /// Make gates of outdoor doors: closed, they hide the street behind them.
    #[serde(default)]
    pub outdoor_gates: bool,
    /// Keep CK's 4096-unit cull distance on models under 100 units. Off by
    /// default: it hides small precombined parts of larger piles (a crate
    /// stacked on a pallet) from 4096 units away, indoors and out.
    #[serde(default)]
    pub small_model_cull: bool,
    /// When set, each cluster is solved as it is planned and its tome written
    /// to `<solve_into>\<uvd_relative>`. The planner streams its geometry
    /// straight into the solve's voxel occupancy; no scene is built.
    #[serde(default)]
    pub solve_into: Option<PathBuf>,
    #[serde(default)]
    pub keep_scenes: bool,
    /// Leave exterior CELLs out of the index when the stage rewrites it
    /// (`precombine_stage::write_index`).
    #[serde(default)]
    pub interior_cdx_only: bool,
    #[serde(default)]
    pub single_cdx: bool,
    /// Voxelize occluders and label the solve's blocks on the GPU when an adapter
    /// is present (`crate::gpu`); the tomes are byte-identical to the CPU's.
    #[serde(default)]
    pub gpu_occupancy: bool,
    /// Plan only these CELLs (raw FormIDs): the interiors listed and the
    /// clusters holding the exteriors listed. Other CELLs in the plugin are
    /// context only (a repair seed's neighbouring ring).
    #[serde(default)]
    pub cells: Option<Vec<u32>>,
    #[serde(default)]
    pub skip_own_cells: Vec<u32>,
    #[serde(skip)]
    pub read_from: Option<PathBuf>,
}

/// shortcut: exterior clusters, and interiors nothing can be planned for, reserve this fixed amount; size exterior
/// geometry separately when its sparse occupancy can be estimated before planning.
const CLUSTER_JOB_BYTES: u64 = 768 << 20;
const MODEL_CACHE_BYTES: u64 = 1 << 30;

fn yes() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CellEntry {
    pub cell_form_id: u32,
    #[serde(default = "yes")]
    pub previs: bool,
    #[serde(default)]
    pub root_visibility_cell: Option<u32>,
    #[serde(default)]
    pub previs_reference_ids: Vec<u32>,
    #[serde(default)]
    pub precombine: bool,
    #[serde(default)]
    pub xcri: Option<XcriEntry>,
}

#[derive(Debug, Serialize)]
pub struct Job {
    pub root_cell: u32,
    pub world: Option<String>,
    pub grid: Option<(i32, i32)>,
    pub scene_name: String,
    /// Empty when no scene file was written (see `PlanRequest::keep_scenes`).
    pub scene_path: PathBuf,
    pub scene_sha256: String,
    pub uvd_relative: String,
    pub task_bounds: Option<[f32; 6]>,
    pub cells: Vec<CellEntry>,
    pub references: Vec<PlannedReference>,
    /// Empty for CK byte-identical scenes; otherwise why this one is not
    /// (see `previs::NonParity`).
    pub non_parity: Vec<String>,
    /// The tome is already written (`PlanRequest::solve_into`).
    pub solved: bool,
}

#[derive(Debug, Serialize)]
pub struct Stamp {
    pub root_cell: u32,
    pub world: String,
    pub grid: (i32, i32),
    pub cells: Vec<CellEntry>,
    pub non_parity: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Skip {
    pub world: Option<String>,
    pub grid: Option<(i32, i32)>,
    pub cell: Option<u32>,
    /// `true` for inputs outside the verified subset; `false` for malformed data.
    pub unsupported: bool,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct PlanReport {
    pub plugin_name: String,
    pub jobs: Vec<Job>,
    pub stamps: Vec<Stamp>,
    pub skipped: Vec<Skip>,
    #[serde(skip)]
    pub timing: PlanTiming,
}

#[derive(Debug, Default, Serialize)]
pub struct PlanTiming {
    pub model_cache: crate::previs::ModelCacheStats,
    pub neighbour_cache: crate::previs::ModelCacheStats,
    pub xcri_cache: crate::previs::ModelCacheStats,
    pub geometry_chunk_cache: crate::previs::ModelCacheStats,
    pub load_seconds: f64,
    pub assets_seconds: f64,
    pub enumerate_seconds: f64,
    pub clusters_wall_seconds: f64,
    pub workers: usize,
    pub clusters: Vec<ClusterTiming>,
    pub summaries: Vec<ClusterSummary>,
}

#[derive(Debug, Serialize)]
pub struct ClusterSummary {
    pub kind: &'static str,
    pub count: usize,
    pub cluster_elapsed_sum_seconds: f64,
    pub prepare_sum_seconds: f64,
    pub solve_sum_seconds: f64,
    pub p50_seconds: f64,
    pub p95_seconds: f64,
    pub max_seconds: f64,
    pub slowest_cells: Vec<Option<u32>>,
}

impl PlanTiming {
    fn summarize(&mut self) {
        self.summaries = [("interior", false), ("exterior", true)]
            .into_iter()
            .map(|(kind, exterior)| {
                let mut clusters: Vec<_> = self.clusters.iter().filter(|c| c.world.is_some() == exterior).collect();
                clusters.sort_by(|a, b| a.total_seconds.total_cmp(&b.total_seconds));
                let percentile = |percent: usize| {
                    clusters.get((clusters.len() * percent).div_ceil(100).saturating_sub(1)).map_or(0.0, |c| c.total_seconds)
                };
                ClusterSummary {
                    kind,
                    count: clusters.len(),
                    cluster_elapsed_sum_seconds: clusters.iter().map(|c| c.total_seconds).sum(),
                    prepare_sum_seconds: clusters.iter().map(|c| c.prepare_seconds).sum(),
                    solve_sum_seconds: clusters.iter().map(|c| c.solve_seconds).sum(),
                    p50_seconds: percentile(50),
                    p95_seconds: percentile(95),
                    max_seconds: percentile(100),
                    slowest_cells: clusters.iter().rev().take(10).map(|c| c.cell).collect(),
                }
            })
            .collect();
    }
}

#[derive(Debug, Default, Serialize)]
pub struct ClusterTiming {
    pub outcome: &'static str,
    pub world: Option<String>,
    pub grid: Option<(i32, i32)>,
    pub cell: Option<u32>,
    pub total_seconds: f64,
    pub start_seconds: f64,
    pub prepare_seconds: f64,
    pub camera_seconds: f64,
    pub estimated_working_bytes: u64,
    pub working_region: Option<[[f32; 3]; 2]>,
    pub occupancy: OccupancyTiming,
    pub scene_seconds: f64,
    pub solve_seconds: f64,
    pub build_seconds: f64,
    pub validate_seconds: f64,
    pub encode_seconds: f64,
    pub write_seconds: f64,
    pub uvd_bytes: usize,
    pub solver: SolveTiming,
    pub gpu: GpuStats,
}

enum Tome {
    Written,
    NoViewVolume,
}

/// Solves an occupancy in its planned view volume and writes the validated
/// tome to `<root>\<uvd>`.
fn solve_tome(cx: &JobCx<'_>, uvd: &str, occupancy: Occupancy, volume: &[f32; 12], params: &SolveParams, reach: &Reach, timing: &mut ClusterTiming) -> Result<Tome> {
    timing.gpu = occupancy.gpu_stats;
    let started = Instant::now();
    let (solved, solver) = solve_occupancy_profiled(occupancy, scene_volume(std::slice::from_ref(volume)).unwrap(), params, reach);
    timing.solve_seconds = started.elapsed().as_secs_f64();
    timing.solver = solver;
    let model = match solved {
        Solved::Model(model) => model,
        Solved::NoViewVolume => return Ok(Tome::NoViewVolume),
    };
    let started = Instant::now();
    let tome = crate::umbra_build::build_from_model(&model)?;
    drop(model);
    timing.build_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    crate::umbra_validate::validate(&tome)?;
    timing.validate_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    let bytes = crate::umbra_tome::write(&tome);
    timing.encode_seconds = started.elapsed().as_secs_f64();
    timing.uvd_bytes = bytes.len();
    let started = Instant::now();
    crate::jobs::put(cx, uvd, &bytes)?;
    timing.write_seconds = started.elapsed().as_secs_f64();
    Ok(Tome::Written)
}

pub fn uvd_relative(plugin_name: &str, root_cell: u32) -> String {
    format!("Vis\\{plugin_name}\\{:08X}.uvd", root_cell & 0x00FF_FFFF)
}

fn cell_entries(cells: Vec<(u32, CellMetadata)>) -> Vec<CellEntry> {
    cells
        .into_iter()
        .map(|(cell, metadata)| CellEntry {
            cell_form_id: cell,
            previs: metadata.previs,
            root_visibility_cell: metadata.root_visibility_cell,
            previs_reference_ids: metadata.previs_reference_ids,
            precombine: metadata.precombine,
            xcri: metadata.xcri.map(|x| XcriEntry {
                mesh_ids: x.mesh_ids,
                reference_mesh_pairs: x.reference_mesh_pairs,
            }),
        })
        .collect()
}

fn cluster_root(value: i32) -> i32 {
    3 * (value + 1).div_euclid(3)
}

enum Target {
    Exterior { world: u32, world_name: String, x: i32, y: i32 },
    Interior { cell: u32, working: Option<WorkingSet> },
}

type TargetResult = std::result::Result<Target, (Option<String>, String)>;

fn cluster_working_bytes(target: &TargetResult) -> u64 {
    match target {
        Ok(Target::Interior { working: Some(working), .. }) => working.bytes,
        _ => CLUSTER_JOB_BYTES,
    }
}

pub fn plan(request: &PlanRequest) -> Result<PlanReport> {
    plan_with_progress(request, &|_, _| {})
}

pub fn plan_with_progress(request: &PlanRequest, progress: &(dyn Fn(usize, usize) + Sync)) -> Result<PlanReport> {
    let root = request.solve_into.as_ref().unwrap_or(&request.scene_dir);
    plan_with(request, &LocalJobs::new(root).jobs(), progress).map(|(report, _)| report)
}

/// [`plan_with_progress`] on the run's jobs: one job per cluster, each tome written through
/// `jobs`' sink. Also returns the target plugin it read.
pub fn plan_with(request: &PlanRequest, jobs: &StageJobs, progress: &(dyn Fn(usize, usize) + Sync)) -> Result<(PlanReport, crate::plugin::Plugin)> {
    plan_with_estimate(request, jobs, progress, &cluster_working_bytes)
}

fn plan_with_estimate(
    request: &PlanRequest,
    jobs: &StageJobs,
    progress: &(dyn Fn(usize, usize) + Sync),
    estimate: &(dyn Fn(&TargetResult) -> u64 + Sync),
) -> Result<(PlanReport, crate::plugin::Plugin)> {
    if let Some(root) = &request.solve_into {
        jobs.check_root(root)?;
    }
    let started = Instant::now();
    let mut load_order = crate::precombine_stage::load_order(&request.plugin, request.read_from.as_deref(), &request.master_dirs)?;
    let mut timing = PlanTiming { load_seconds: started.elapsed().as_secs_f64(), workers: rayon::current_num_threads(), ..PlanTiming::default() };
    let started = Instant::now();
    let assets = AssetResolver::new(request.loose_roots.clone(), &request.archives)?;
    timing.assets_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    let cache_permit = jobs.budget.hold_resident(MODEL_CACHE_BYTES);
    let models = ModelCache::with_budget(MODEL_CACHE_BYTES as usize);
    let eligibility = Eligibility::build(&TargetSpace::new(&load_order));
    let context = Context {
        load_order: &load_order,
        assets: &assets,
        models: &models,
        eligibility: &eligibility,
        policy: ReferencePolicy {
            accept_layer: request.accept_reference_layer,
            outdoor_gates: request.outdoor_gates,
        },
        small_model_cull: request.small_model_cull,
    };
    let plugin = load_order.target();
    if request.solve_into.is_none() || request.keep_scenes {
        std::fs::create_dir_all(&request.scene_dir)
            .map_err(|e| PrevisError::io(request.scene_dir.display().to_string(), e))?;
    }

    let listed: Option<std::collections::HashSet<u32>> = request.cells.as_ref().map(|cells| cells.iter().copied().collect());
    let self_index = plugin.self_index();
    let is_listed = |cell: u32| {
        listed.as_ref().is_none_or(|set| set.contains(&cell))
            && !(cell >> 24 == self_index && request.skip_own_cells.contains(&(cell & 0x00FF_FFFF)))
    };
    let mut targets = Vec::new();
    let wanted: Vec<String> = request.worlds.iter().map(|w| w.to_ascii_lowercase()).collect();
    for world_record in plugin.records_of(b"WRLD") {
        let editor_id = plugin
            .subrecords_at(&world_record)?
            .first(b"EDID")
            .map(crate::plugin::zstring)
            .unwrap_or_default();
        if !wanted.is_empty() && !wanted.contains(&editor_id.to_ascii_lowercase()) {
            continue;
        }
        let world = match records::read_world(plugin, &world_record) {
            Ok(world) => world,
            Err(error) => {
                targets.push(Err((Some(editor_id), error.to_string())));
                continue;
            }
        };
        let mut roots = std::collections::BTreeSet::new();
        for &cell in plugin.world_cells.get(&world_record.form_id).map(Vec::as_slice).unwrap_or(&[]) {
            if !is_listed(cell) {
                continue;
            }
            let record = plugin.record(cell).unwrap();
            if let Some((x, y)) = records::cell_details(plugin, &record).ok().and_then(|cell| cell.grid) {
                roots.insert((cluster_root(x), cluster_root(y)));
            }
        }
        for (x, y) in roots {
            targets.push(Ok(Target::Exterior {
                world: world_record.form_id,
                world_name: world.editor_id.clone(),
                x,
                y,
            }));
        }
    }
    if request.interiors {
        let mut interiors = Vec::new();
        for cell in plugin.records_of(b"CELL") {
            let is_interior = plugin.cells.get(&cell.form_id).is_none_or(|t| t.world.is_none())
                && records::cell_details(plugin, &cell).is_ok_and(|c| c.interior);
            if is_interior && is_listed(cell.form_id) {
                interiors.push((cell.form_id, format!("size|{}|{:08X}", plugin.name, cell.form_id)));
            }
        }
        let size = |cell: u32, _: &JobCx<'_>| Ok(Target::Interior { cell, working: previs::interior_working_set(&context, cell, CLUSTER_JOB_BYTES) });
        targets.extend(jobs.run::<Cluster, _, _>(interiors, |_| CLUSTER_JOB_BYTES, &size, &|| {})?);
    }

    timing.enumerate_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    let total = targets.len();
    let done = std::sync::atomic::AtomicUsize::new(0);
    let run_target = |target: TargetResult, cx: &JobCx<'_>| {
            let start_seconds = started.elapsed().as_secs_f64();
            let started = Instant::now();
            let mut timing = ClusterTiming { start_seconds, ..Default::default() };
            timing.estimated_working_bytes = estimate(&target);
            match &target {
                Ok(Target::Exterior { world_name, x, y, .. }) => {
                    timing.world = Some(world_name.clone());
                    timing.grid = Some((*x, *y));
                }
                Ok(Target::Interior { cell, working }) => {
                    timing.cell = Some(*cell);
                    timing.working_region = working.map(|working| [working.region.min, working.region.max]);
                }
                Err((world, _)) => timing.world = world.clone(),
            }
            let outcome = match target {
                Err((world, reason)) => Outcome::Skip(Skip {
                    world,
                    grid: None,
                    cell: None,
                    unsupported: true,
                    reason,
                }),
                Ok(Target::Exterior { world, world_name, x, y }) => {
                    let volume = exterior_volume(x, y, 0.0);
                    let footprint = Aabb {
                        min: [volume[0], volume[1], f32::NEG_INFINITY],
                        max: [volume[3], volume[4], f32::INFINITY],
                    };
                    let mut sinks = Sinks::new(request, Some(footprint), Reach { sky: true, points: Vec::new() });
                    match sinks.plan(request, |sink| previs::plan_exterior_cluster(&context, world, x, y, sink)) {
                        Ok(plan) => {
                            sinks.reach.points = previs::exterior_camera_points(plugin, &plan);
                            timing.prepare_seconds = started.elapsed().as_secs_f64();
                            finish(request, cx, plugin, Some(world_name), plan, sinks, &mut timing)
                        }
                        Err(error) => Outcome::Skip(Skip {
                            world: Some(world_name),
                            grid: Some((x, y)),
                            cell: None,
                            unsupported: error.is_unsupported(),
                            reason: error.to_string(),
                        }),
                    }
                }
                Ok(Target::Interior { cell, .. }) => {
                    let camera = previs::interior_camera(plugin, cell);
                    timing.camera_seconds = started.elapsed().as_secs_f64();
                    let planned = camera.and_then(|camera| {
                        let mut sinks = Sinks::new(request, camera.region, Reach { sky: false, points: camera.seeds });
                        let plan = sinks.plan(request, |sink| previs::plan_interior_cell(&context, cell, sink))?;
                        Ok((plan, sinks))
                    });
                    match planned {
                        Ok((plan, sinks)) => {
                            timing.prepare_seconds = started.elapsed().as_secs_f64();
                            finish(request, cx, plugin, None, plan, sinks, &mut timing)
                        }
                        Err(error) => Outcome::Skip(Skip {
                            world: None,
                            grid: None,
                            cell: Some(cell),
                            unsupported: error.is_unsupported(),
                            reason: error.to_string(),
                        }),
                    }
                }
            };
            timing.outcome = match &outcome {
                Outcome::Job(job) => if job.solved { "solved" } else { "planned" },
                Outcome::Stamp(_) => "stamp_only",
                Outcome::Skip(skip) => if skip.unsupported { "unsupported" } else { "failed" },
                Outcome::Nothing => "nothing",
            };
            timing.total_seconds = started.elapsed().as_secs_f64();
            if timing.prepare_seconds == 0.0 {
                timing.prepare_seconds = timing.total_seconds;
            }
            progress(done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1, total);
            (outcome, timing)
    };
    let items = targets
        .into_iter()
        .map(|target| {
            let key = match &target {
                Ok(Target::Exterior { world, x, y, .. }) => format!("{}|{world:08X}|{x}|{y}", plugin.name),
                Ok(Target::Interior { cell, .. }) => format!("{}|{cell:08X}", plugin.name),
                Err((world, reason)) => format!("{}|{world:?}|{reason}", plugin.name),
            };
            (target, key)
        })
        .collect();
    let outcomes = jobs.run::<Cluster, _, _>(items, estimate, &run_target, &|| {})?;
    timing.model_cache = models.stats();
    timing.neighbour_cache = models.neighbour_stats();
    timing.xcri_cache = models.xcri_stats();
    timing.geometry_chunk_cache = models.geometry_chunk_stats();
    timing.clusters_wall_seconds = started.elapsed().as_secs_f64();

    let mut report = PlanReport {
        plugin_name: plugin.name.clone(),
        jobs: Vec::new(),
        stamps: Vec::new(),
        skipped: Vec::new(),
        timing,
    };
    for (outcome, timing) in outcomes {
        report.timing.clusters.push(timing);
        match outcome {
            Outcome::Job(job) => report.jobs.push(job),
            Outcome::Stamp(stamp) => report.stamps.push(stamp),
            Outcome::Skip(skip) => report.skipped.push(skip),
            Outcome::Nothing => {}
        }
    }
    report.timing.summarize();
    drop(context);
    drop(models);
    drop(cache_permit);
    let mut plugin = load_order.plugins.pop().expect("the target is last");
    plugin.release_cell_summaries();
    Ok((report, plugin))
}

enum Outcome {
    Job(Job),
    Stamp(Stamp),
    Skip(Skip),
    Nothing,
}

/// Where one cluster's planned geometry goes: the solve's occupancy, a
/// scene, or both.
struct Sinks {
    params: SolveParams,
    occupancy: OccupancySink,
    scene: SceneBuilder,
    reach: Reach,
}

impl Sinks {
    /// `footprint` limits the occupancy to an exterior cluster's CELLs or an
    /// interior's camera region.
    fn new(request: &PlanRequest, footprint: Option<Aabb>, reach: Reach) -> Self {
        let params = SolveParams::default();
        let mut occupancy = OccupancySink::new(&params, footprint.filter(|_| request.solve_into.is_some()));
        if request.gpu_occupancy {
            occupancy.use_gpu();
        }
        Sinks { params, occupancy, scene: SceneBuilder::default(), reach }
    }

    fn plan(&mut self, request: &PlanRequest, planner: impl FnOnce(&mut dyn SceneSink) -> Result<ClusterPlan>) -> Result<ClusterPlan> {
        match (&request.solve_into, request.keep_scenes) {
            (Some(_), false) => planner(&mut self.occupancy),
            (Some(_), true) => planner(&mut TeeSink(&mut self.occupancy, &mut self.scene)),
            (None, _) => planner(&mut self.scene),
        }
    }
}

fn finish(request: &PlanRequest, cx: &JobCx<'_>, plugin: &crate::plugin::Plugin, world: Option<String>, plan: ClusterPlan, sinks: Sinks, timing: &mut ClusterTiming) -> Outcome {
    timing.cell = Some(plan.root_cell);
    timing.occupancy = sinks.occupancy.timing();
    let Some(volume) = &plan.volume else {
        return match (plan.cells.is_empty(), world, plan.root_grid) {
            (false, Some(world), Some(grid)) => Outcome::Stamp(Stamp {
                root_cell: plan.root_cell,
                world,
                grid,
                cells: cell_entries(plan.cells),
                non_parity: plan.non_parity,
            }),
            _ => Outcome::Nothing,
        };
    };
    let uvd = uvd_relative(plugin.cell_owner(plan.root_cell), plan.root_cell);
    let skip = |world: Option<String>, unsupported: bool, reason: String| {
        Outcome::Skip(Skip { world, grid: plan.root_grid, cell: Some(plan.root_cell), unsupported, reason })
    };
    let started = Instant::now();
    let (scene_path, scene_sha256) = if request.solve_into.is_none() || request.keep_scenes {
        let mut scene = sinks.scene.finish(*volume);
        if !plan.small_model_cull {
            scene.drop_small_model_cull();
        }
        let bytes = scene.encode();
        let path = request.scene_dir.join(format!("{:08X}.scene", plan.root_cell));
        if let Err(error) = write_scene(&path, &bytes) {
            return skip(world, false, error.to_string());
        }
        (path, sha256_hex(&bytes))
    } else {
        (PathBuf::new(), String::new())
    };
    timing.scene_seconds = started.elapsed().as_secs_f64();
    let solved = match &request.solve_into {
        Some(_) => match solve_tome(cx, &uvd, finished_occupancy(sinks.occupancy, plan.small_model_cull), volume, &sinks.params, &sinks.reach, timing) {
            Ok(Tome::Written) => true,
            Ok(Tome::NoViewVolume) => return skip(world, true, "scene has no view volume".to_string()),
            Err(error) => return skip(world, false, format!("solve failed: {error}")),
        },
        None => false,
    };
    Outcome::Job(Job {
        root_cell: plan.root_cell,
        world,
        grid: plan.root_grid,
        scene_name: plan.scene_name,
        scene_path,
        scene_sha256,
        uvd_relative: uvd,
        task_bounds: plan.task_bounds,
        cells: cell_entries(plan.cells),
        references: plan.references,
        non_parity: plan.non_parity,
        solved,
    })
}

fn finished_occupancy(sink: OccupancySink, small_model_cull: bool) -> Occupancy {
    let mut occupancy = sink.finish();
    if !small_model_cull {
        occupancy.drop_small_model_cull();
    }
    occupancy
}

fn write_scene(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes).map_err(|e| PrevisError::io(path.display().to_string(), e))
}

#[cfg(test)]
mod tests {
    #[test]
    fn resident_cache_leaves_forward_progress_for_oversized_cluster() {
        let budget = regen_core::MemoryBudget::new(3 << 29);
        let cache = budget.hold_resident(super::MODEL_CACHE_BYTES);
        let cluster = budget.try_acquire(super::CLUSTER_JOB_BYTES).expect("the first cluster must run");
        assert_eq!(cluster.bytes(), 1 << 29);
        assert!(budget.try_acquire(super::CLUSTER_JOB_BYTES).is_none());
        drop(cluster);
        assert!(budget.try_acquire(8 << 30).is_some());
        drop(cache);
        assert_eq!(budget.acquire(super::CLUSTER_JOB_BYTES).bytes(), super::CLUSTER_JOB_BYTES);
    }
}
