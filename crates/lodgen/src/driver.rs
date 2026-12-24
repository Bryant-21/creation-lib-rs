use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regen_core::budget::{DEFAULT_MEMORY_BUDGET, MIB};
use regen_core::{AssetJob, DataPath, ItemFailure, JobCx, JobKey, JobKind, Jobs, SinkError};

use crate::atlas::{AtlasList, AtlasResult};
use crate::descriptors::{OutDesc, QuadDesc, terrain_quads_for};
use crate::game::Game;
use crate::input::{StaticDesc, WorldspaceInput};
use crate::progress::{LodGenStats, LodJobs, LodPaths, ObjectModelTelemetry, ObjectQuadTelemetry, ObjectSimplifyStats, Progress, QuadCtx, QuadOutputs};
use crate::settings::{LodSettings, OptimizeUnseen, TerrainSource};

fn floor_m(v: i32, m: i32) -> i32 {
    if m <= 0 { v } else { v.div_euclid(m) * m }
}

fn ceil_m(v: i32, m: i32) -> i32 {
    if m <= 0 { v } else { floor_m(v, m) + if v.rem_euclid(m) != 0 { m } else { 0 } }
}

pub(crate) fn trim_allocator() {
    #[cfg(feature = "real-esp")]
    esp_authoring_core::trim_allocator();
}

pub(crate) fn effective_worker_count(workers: usize) -> usize {
    if workers > 0 {
        return workers;
    }
    std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(1).max(1)
}

pub(crate) fn build_worker_pool(workers: usize) -> Option<Arc<rayon::ThreadPool>> {
    mk_core::worker_pool::shared(effective_worker_count(workers)).ok()
}

pub(crate) fn ref_lod_cell(r: &StaticDesc) -> (i32, i32) {
    ((r.pos[0] / 4096.0).floor() as i32, (r.pos[1] / 4096.0).floor() as i32)
}

fn level_slot(level: i32) -> usize {
    match level {
        8 => 1,
        16 => 2,
        32 => 3,
        _ => 0,
    }
}

/// The engine needs a power-of-two root stride of at least `lod_max`.
fn root_stride(s: i32, lod_max: i32) -> i32 {
    if lod_max < 0 {
        return lod_max;
    }
    let s = s.max(1);
    if s > 1 << 30 {
        return i32::MIN;
    }
    (s as u32).next_power_of_two().max(lod_max as u32) as i32
}

fn configured_southwest(world: &WorldspaceInput, settings: &LodSettings) -> (i32, i32) {
    let global = &settings.global;
    if let Some([x, y]) = global.southwest_cell {
        (x, y)
    } else if let Some(b) = global.bounds {
        (b.w, b.s)
    } else {
        world.sw_cell
    }
}

pub(crate) fn aligned_configured_southwest(world: &WorldspaceInput, settings: &LodSettings) -> (i32, i32) {
    let (x, y) = configured_southwest(world, settings);
    let a = settings.global.align;
    (floor_m(x, a), floor_m(y, a))
}

/// Land bounds grown by the LOD cell of every ref with a LOD model in some slot.
fn content_bounds(world: &WorldspaceInput) -> Option<(i32, i32, i32, i32)> {
    let mut bounds = world.land_cell_bounds();
    for r in world.refs.iter().filter(|r| r.lod_models.iter().any(Option::is_some)) {
        let (x, y) = ref_lod_cell(r);
        bounds = Some(match bounds {
            None => (x, y, x, y),
            Some((a, b, c, d)) => (a.min(x), b.min(y), c.max(x), d.max(y)),
        });
    }
    bounds
}

pub(crate) fn widen_source_window(world: &WorldspaceInput, sw: (i32, i32), s: i32, lod_max: i32) -> ((i32, i32), i32) {
    let Some((min_x, min_y, max_x, max_y)) = content_bounds(world) else { return (sw, s) };
    let l = lod_max.max(1);
    let covers = |sw: i32, min: i32, max: i32| sw <= min && (max as i64) < sw as i64 + s as i64;
    if s <= 0 || (covers(sw.0, min_x, max_x) && covers(sw.1, min_y, max_y)) {
        return (sw, s);
    }
    let shift = |sw: i32, min: i32| if min < sw { sw - ceil_m(sw - min, l) } else { sw };
    let new_sw = (shift(sw.0, min_x), shift(sw.1, min_y));
    let mut stride = s as i64 * 2;
    while (max_x as i64) >= new_sw.0 as i64 + stride || (max_y as i64) >= new_sw.1 as i64 + stride {
        stride *= 2;
    }
    (new_sw, stride.min(i32::MAX as i64) as i32)
}

pub(crate) fn lod_settings_window(world: &WorldspaceInput, settings: &LodSettings) -> ((i32, i32), i32) {
    let global = &settings.global;
    let a = global.align;
    let aligned = aligned_configured_southwest(world, settings);
    let northeast = match global.bounds {
        Some(b) => (b.e, b.n),
        None => world.ne_cell,
    };
    let stride = match global.stride {
        Some(s) if s > 0 => s,
        _ => return (aligned, root_stride(crate::output::lodsettings::next_stride(aligned, northeast), global.lod_max)),
    };
    let s = root_stride(stride, global.lod_max);
    if global.southwest_cell.is_some() || global.bounds.is_some() {
        return (aligned, s);
    }
    let Some((min_x, min_y, max_x, max_y)) = content_bounds(world) else { return (aligned, s) };
    let axis = |min: i32, max: i32| {
        let sw = floor_m(min, a);
        if sw as i64 + s as i64 - 1 >= max as i64 {
            sw
        } else if a <= 0 {
            max - s + 1
        } else {
            floor_m(min + (max - min + 1 - s) / 2, a)
        }
    };
    ((axis(min_x, max_x), axis(min_y, max_y)), s)
}

pub(crate) fn object_emit_bounds(settings: &LodSettings, lod_sw: (i32, i32), stride: i32) -> (i32, i32, i32, i32) {
    let east = lod_sw.0.saturating_add(stride).saturating_sub(1);
    let north = lod_sw.1.saturating_add(stride).saturating_sub(1);
    match settings.global.bounds {
        Some(b) => (b.w.max(lod_sw.0), b.s.max(lod_sw.1), b.e.min(east), b.n.min(north)),
        None => (lod_sw.0, lod_sw.1, east, north),
    }
}

pub(crate) fn object_quad_origin(pos: f32, south_west: i32, level: i32, quad_offset: f32) -> i32 {
    let r = if level == 0 { 0 } else { south_west.wrapping_rem(level) };
    let o = ((pos as f64 - r as f64 * 4096.0) / quad_offset as f64).floor() as i32;
    o.wrapping_mul(level).wrapping_add(r)
}

fn chunk_keeps(settings: &LodSettings, level: i32, x: i32, y: i32) -> bool {
    match &settings.global.chunk {
        Some(chunk) if chunk.level == level => chunk.w <= x && x <= chunk.e && chunk.s <= y && y <= chunk.n,
        _ => true,
    }
}

/// Refs bucketed into the quads of one level, anchored on the `.lod` window.
fn bucket_quads(world: &WorldspaceInput, settings: &LodSettings, level: i32, keep: impl Fn(&StaticDesc) -> bool) -> Vec<QuadDesc> {
    let slot = match level {
        4 => 0,
        8 => 1,
        16 => 2,
        32 => 3,
        _ => 0,
    };
    let quad_offset = (level * 4096) as f32;
    let (lod_sw, stride) = lod_settings_window(world, settings);
    let (w, s, e, n) = object_emit_bounds(settings, lod_sw, stride);
    let inside = |x: i32, y: i32| w <= x && x <= e && s <= y && y <= n;
    let mut quads: Vec<QuadDesc> = Vec::new();
    let mut by_origin: HashMap<(i32, i32), usize> = HashMap::new();
    for (index, r) in world.refs.iter().enumerate() {
        if !keep(r) {
            continue;
        }
        let (cx, cy) = ref_lod_cell(r);
        if !inside(cx, cy) {
            continue;
        }
        let x = object_quad_origin(r.pos[0], lod_sw.0, level, quad_offset);
        let y = object_quad_origin(r.pos[1], lod_sw.1, level, quad_offset);
        if !inside(x, y) || !chunk_keeps(settings, level, x, y) {
            continue;
        }
        let at = *by_origin.entry((x, y)).or_insert_with(|| {
            quads.push(QuadDesc {
                z_order: 0,
                x,
                y,
                quad_level: level,
                quad_index: slot,
                quad_offset,
                static_indices: Vec::new(),
                statics: Vec::new(),
                out_values: OutDesc::default(),
            });
            quads.len() - 1
        });
        quads[at].static_indices.push(index);
    }
    for quad in &mut quads {
        quad.static_indices.sort_by(|&a, &b| {
            let (ax, ay) = ref_lod_cell(&world.refs[a]);
            let (bx, by) = ref_lod_cell(&world.refs[b]);
            ax.cmp(&bx).then(by.cmp(&ay))
        });
    }
    quads
}

fn run_levels(settings: &LodSettings) -> Vec<i32> {
    [4, 8, 16, 32].into_iter().filter(|&l| settings.global.lod_min <= l && l <= settings.global.lod_max).collect()
}

fn settings_key(settings: &LodSettings) -> [u8; 32] {
    let mut keyed = settings.clone();
    keyed.global.workers = 0;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&serde_json::to_vec(&keyed).expect("settings serialize"));
    for path in [&settings.terrain.btd_path, &settings.terrain.btd4_path] {
        match path.as_deref().filter(|p| !p.is_empty()) {
            Some(p) => hasher.update(&regen_core::jobs::input_fingerprint(Path::new(p))),
            None => hasher.update(&[0u8; 32]),
        };
    }
    *hasher.finalize().as_bytes()
}

type QuadResult = Result<(QuadOutputs, Vec<String>), String>;

struct QuadJob<'a, F: Fn(&QuadDesc) -> anyhow::Result<QuadOutputs> + Sync> {
    key: JobKey,
    estimate: u64,
    quad: &'a QuadDesc,
    work: &'a F,
}

fn offer(cx: &JobCx<'_>, paths: impl Iterator<Item = PathBuf>, refused: &mut Vec<String>) {
    let sink = cx.sink();
    for path in paths {
        let Ok(relative) = path.strip_prefix(sink.data_root()) else { continue };
        let relative = relative.to_string_lossy();
        match DataPath::new(&relative) {
            Ok(at) => match sink.adopt(&at, cx.by()) {
                Ok(_) | Err(SinkError::Duplicate { .. }) => {}
                Err(error) => refused.push(error.to_string()),
            },
            Err(error) => refused.push(error.to_string()),
        }
    }
}

impl<F: Fn(&QuadDesc) -> anyhow::Result<QuadOutputs> + Sync> AssetJob for QuadJob<'_, F> {
    const KIND: JobKind = JobKind::LodTile;
    type Out = QuadResult;

    fn key(&self) -> JobKey {
        self.key
    }

    fn estimate(&self) -> u64 {
        self.estimate
    }

    fn run(&self, cx: &JobCx<'_>) -> Result<Self::Out, ItemFailure> {
        Ok(match (self.work)(self.quad) {
            Ok(outputs) => {
                let mut refused = Vec::new();
                offer(cx, outputs.meshes.iter().chain(outputs.textures.iter()).cloned(), &mut refused);
                Ok((outputs, refused))
            }
            Err(error) => Err(error.to_string()),
        })
    }
}

/// One `regen_core` batch over `quads`; results in quad order.
#[allow(clippy::too_many_arguments)]
fn run_quads<F: Fn(&QuadDesc) -> anyhow::Result<QuadOutputs> + Sync>(
    pass: &str,
    world: &WorldspaceInput,
    settings: &LodSettings,
    jobs: &LodJobs,
    quads: &[QuadDesc],
    estimates: &[u64],
    work: &F,
) -> Vec<QuadResult> {
    let settings_key = settings_key(settings);
    let world_key = world.editor_id.to_lowercase();
    let batch: Vec<QuadJob<'_, F>> = quads
        .iter()
        .zip(estimates)
        .map(|(quad, &estimate)| {
            let params = format!("{pass}|{world_key}|{}|{}|{}", quad.quad_level, quad.x, quad.y);
            QuadJob {
                key: JobKey::new(JobKind::LodTile, params.as_bytes(), &[settings_key, jobs.inputs]),
                estimate: JobKind::LodTile.estimate(estimate),
                quad,
                work,
            }
        })
        .collect();
    let runner = Jobs {
        workers: Some(effective_worker_count(settings.global.workers)),
        budget: &jobs.budget,
        sink: &jobs.sink,
        gpu: None,
        cancel: &jobs.cancel,
    };
    runner
        .run(&batch)
        .into_iter()
        .map(|result| match result {
            Ok(out) => out,
            Err(ItemFailure::Cancelled) => Err("cancelled".to_owned()),
            Err(ItemFailure::Failed(text)) => Err(text),
        })
        .collect()
}

pub fn run_terrain(world: &WorldspaceInput, settings: &LodSettings, game: &Game, paths: &LodPaths, progress: &mut dyn Progress) -> anyhow::Result<LodGenStats> {
    run_terrain_jobs(world, settings, game, paths, &LodJobs::local(&paths.output_dir), progress)
}

pub fn run_terrain_jobs(
    world: &WorldspaceInput,
    settings: &LodSettings,
    game: &Game,
    paths: &LodPaths,
    jobs: &LodJobs,
    progress: &mut dyn Progress,
) -> anyhow::Result<LodGenStats> {
    crate::terrain::textures::clear_texture_cache();
    let mut stats = LodGenStats::default();
    let fallback;
    let settings = match crate::terrain::btd_source::unusable_btd(settings) {
        Some(reason) => {
            stats.warnings.push(format!("{reason}; terrain LOD uses LAND"));
            let mut land = settings.clone();
            land.terrain.source = TerrainSource::Land;
            fallback = land;
            &fallback
        }
        None => settings,
    };
    let btd4 = crate::terrain::btd4_source::open(settings)?;
    let external = crate::terrain::external_textures::ExternalTerrainSource::load(settings)?;
    let dense = match crate::terrain::dense_textures::DenseTerrainSource::load(settings, &paths.data_dirs) {
        Ok(dense) => dense,
        Err(reason) => {
            stats.warnings.push(format!("{reason}; terrain LOD textures use LAND"));
            None
        }
    };
    let mut deferred = Vec::new();
    if settings.terrain.levels.iter().any(|l| l.optimize_unseen != OptimizeUnseen::Off) {
        deferred.push("optimize_unseen");
    }
    if settings.terrain.hide_quads {
        deferred.push("hide_quads");
    }
    if !deferred.is_empty() {
        stats.warnings.push(format!(
            "P1-FIDELITY: terrain perf options DEFERRED (output keeps extra geometry but is otherwise faithful): {}",
            deferred.join(", ")
        ));
    }
    let levels = run_levels(settings);
    let total = levels.len() as f32;
    for (i, &level) in levels.iter().enumerate() {
        let quads = terrain_quads_for(world, level, settings);
        progress.report(&format!("LOD{level}: generating {} quads", quads.len()), i as f32 / total);
        let work = |quad: &QuadDesc| {
            let ctx = QuadCtx { world, settings, game, paths, level };
            crate::terrain::generate_quad_with(quad, &ctx, dense.as_ref(), btd4.as_ref(), external.as_ref())
        };
        let estimates = vec![256 * MIB; quads.len()];
        for result in run_quads("terrain", world, settings, jobs, &quads, &estimates, &work) {
            match result {
                Ok((outputs, refused)) => {
                    if !refused.is_empty() {
                        if external.is_some() {
                            anyhow::bail!("External terrain LOD publication failed: {}", refused.join("; "));
                        }
                        stats.warnings.extend(refused.iter().map(|entry| format!("LOD{level} quad sink: {entry}")));
                    }
                    stats.btr += outputs.meshes.len() as u32;
                    stats.dds += outputs.textures.len() as u32;
                }
                Err(error) => {
                    if external.is_some() {
                        return Err(anyhow::anyhow!("{error}").context(format!("External terrain LOD{level} failed")));
                    }
                    stats.warnings.push(format!("LOD{level} quad error: {error}"));
                }
            }
        }
        crate::terrain::textures::clear_texture_cache();
        trim_allocator();
    }
    if settings.global.write_lodsettings {
        let (sw, stride) = lod_settings_window(world, settings);
        let path = paths.output_dir.join(crate::naming::lodsettings(&world.editor_id).replace('\\', "/"));
        crate::output::lodsettings::write(&path, sw, stride, settings.global.lod_min, settings.global.lod_max)?;
        stats.lod_written = true;
    }
    progress.report("done", 1.0);
    Ok(stats)
}

pub fn build_object_lod(world: &WorldspaceInput, settings: &LodSettings, game: &Game, paths: &LodPaths, progress: &mut dyn Progress) -> anyhow::Result<LodGenStats> {
    build_object_lod_jobs(world, settings, game, paths, &LodJobs::local(&paths.output_dir), progress)
}

fn empty_atlas(output_dir: &Path) -> AtlasResult {
    AtlasResult {
        map_path: output_dir.join("atlas.txt"),
        diffuse: output_dir.join("atlas.dds"),
        normal: output_dir.join("atlas_n.dds"),
        specular: output_dir.join("atlas_s.dds"),
        atlas_size: (0, 0),
        uv: HashMap::new(),
        list: AtlasList::default(),
        dds_written: 0,
    }
}

fn clear_object_caches() {
    crate::objects::parse_nif::clear_nif_cache();
    trim_allocator();
}

pub fn build_object_lod_jobs(
    world: &WorldspaceInput,
    settings: &LodSettings,
    game: &Game,
    paths: &LodPaths,
    jobs: &LodJobs,
    progress: &mut dyn Progress,
) -> anyhow::Result<LodGenStats> {
    let mut stats = LodGenStats::default();
    let ctx = QuadCtx { world, settings, game, paths, level: settings.global.lod_min };
    let atlas = match crate::atlas::build_object_atlas_with_progress(&world.refs, &ctx, Some(&mut *progress)) {
        Ok(atlas) => atlas,
        Err(error) => {
            stats.warnings.push(format!("object atlas build failed (un-atlassed LOD): {error}"));
            empty_atlas(&paths.output_dir)
        }
    };
    if atlas.atlas_size.0 > 0 {
        stats.dds += atlas.dds_written;
        if atlas.dds_written < 3 {
            stats.warnings.push(format!(
                "atlas DDS encode: only {}/3 files written; LOD may show pink textures in-game",
                atlas.dds_written
            ));
        }
    }
    clear_object_caches();
    let objects = run_objects(world, settings, game, paths, &atlas, jobs, progress)?;
    stats.bto += objects.bto;
    stats.dds += objects.dds;
    stats.warnings.extend(objects.warnings);
    if settings.global.generate_trees {
        let trees = run_trees_jobs(world, settings, game, paths, &atlas, jobs, progress)?;
        stats.btt += trees.btt;
        stats.bto += trees.bto;
        stats.dds += trees.dds;
        stats.warnings.extend(trees.warnings);
    }
    Ok(stats)
}

/// Scheduling-only upper bound of the memory one object quad needs; reaches no output.
fn quad_memory_estimate(world: &WorldspaceInput, quad: &QuadDesc, data_dirs: &[PathBuf], sizes: &mut HashMap<String, u64>) -> u64 {
    let slot = level_slot(quad.quad_level);
    let mut total = 0u64;
    for r in quad.static_refs(world) {
        let Some(model) = r.lod_models[slot].as_deref() else { continue };
        let key = format!(
            "{}|{slot}|{}|{}|{}|{}|{:?}",
            model.to_lowercase(),
            r.base_flags,
            r.is_billboard,
            r.is_grass,
            r.material_name,
            r.material_swap
        );
        let size = *sizes.entry(key).or_insert_with(|| {
            let resolved = crate::asset_source::resolve(data_dirs, model)
                .or_else(|| crate::asset_source::resolve(data_dirs, &format!("Meshes\\{model}")));
            let file = resolved.and_then(|a| a.loose_path().and_then(|p| source_vfs::len(p).ok())).unwrap_or(MIB);
            file.saturating_mul(16)
        });
        total = total.saturating_add(size);
    }
    total
}

fn process_resident_bytes() -> u64 {
    let Ok(pid) = sysinfo::get_current_pid() else { return 0 };
    let mut system = sysinfo::System::new();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).map_or(0, |p| p.memory())
}

fn top_models(models: &[ObjectModelTelemetry], k: usize) -> String {
    let mut sorted: Vec<&ObjectModelTelemetry> = models.iter().collect();
    sorted.sort_by(|a, b| {
        b.triangles_after
            .cmp(&a.triangles_after)
            .then(b.triangles_saved().cmp(&a.triangles_saved()))
            .then(a.model.cmp(&b.model))
    });
    sorted
        .iter()
        .take(k)
        .map(|m| format!("{} shapes={} before={} after={} saved={}", m.model, m.shape_count, m.triangles_before, m.triangles_after, m.triangles_saved()))
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn run_objects(
    world: &WorldspaceInput,
    settings: &LodSettings,
    game: &Game,
    paths: &LodPaths,
    atlas: &AtlasResult,
    jobs: &LodJobs,
    progress: &mut dyn Progress,
) -> anyhow::Result<LodGenStats> {
    let mut stats = LodGenStats::default();
    let levels = run_levels(settings);
    let total = levels.len() as f32;
    let instancing = (settings.objects.instance_records && atlas.atlas_size.0 > 0)
        .then(|| crate::objects::RecordInstancing::new(&world.editor_id, atlas));
    let with_trees = settings.global.generate_trees && settings.trees.trees_3d;
    for (i, &level) in levels.iter().enumerate() {
        let quads = bucket_quads(world, settings, level, |r| with_trees || !crate::trees::is_tree(r));
        progress.report(&format!("LOD{level}: generating {} object quads", quads.len()), i as f32 / total);
        let budget_total = jobs.budget.total();
        let sizing = level == 8 || (level >= 16 && budget_total < DEFAULT_MEMORY_BUDGET);
        let estimates: Vec<u64> = if sizing {
            let mut sizes = HashMap::new();
            let estimates = quads
                .iter()
                .map(|quad| (256 * MIB).saturating_add(quad_memory_estimate(world, quad, &paths.data_dirs, &mut sizes)))
                .collect();
            clear_object_caches();
            estimates
        } else {
            let each = match level {
                16 => 5 * 1024 * MIB,
                32 => 10 * 1024 * MIB,
                _ => 256 * MIB,
            };
            vec![each; quads.len()]
        };
        let _resident = (level >= 16 && sizing).then(|| {
            let charged = budget_total - jobs.budget.available();
            jobs.budget.hold_resident(process_resident_bytes().saturating_sub(charged))
        });
        let largest = estimates.iter().copied().max().unwrap_or(0);
        progress.report(
            &format!(
                "LOD{level}: object memory budget {} MiB available, largest quad estimate {} MiB",
                jobs.budget.available() / MIB,
                largest / MIB
            ),
            i as f32 / total,
        );
        let work = |quad: &QuadDesc| {
            let ctx = QuadCtx { world, settings, game, paths, level };
            crate::objects::generate_quad(quad, &ctx, atlas, instancing.as_ref())
        };
        // Record instancing claims ids and layers first-come-first-served: quads run one at a time in quad order.
        let results: Vec<QuadResult> = if instancing.is_some() {
            quads
                .iter()
                .zip(&estimates)
                .flat_map(|(quad, estimate)| {
                    run_quads("objects", world, settings, jobs, std::slice::from_ref(quad), std::slice::from_ref(estimate), &work)
                })
                .collect()
        } else {
            run_quads("objects", world, settings, jobs, &quads, &estimates, &work)
        };
        let mut simplify = ObjectSimplifyStats::default();
        let mut models: BTreeMap<String, ObjectModelTelemetry> = BTreeMap::new();
        let mut huge: Vec<ObjectQuadTelemetry> = Vec::new();
        let huge_threshold = settings.objects.object_lod_huge_bto_warn_mb.saturating_mul(MIB);
        for result in results {
            match result {
                Ok((outputs, refused)) => {
                    stats.warnings.extend(refused.iter().map(|entry| format!("LOD{level} object quad sink: {entry}")));
                    stats.bto += outputs.meshes.len() as u32;
                    stats.dds += outputs.textures.len() as u32;
                    if let Some(telemetry) = outputs.object_lod {
                        simplify.add(&telemetry.simplify);
                        for m in &telemetry.models {
                            let entry = models.entry(m.model.clone()).or_insert_with(|| ObjectModelTelemetry { model: m.model.clone(), ..Default::default() });
                            entry.shape_count += m.shape_count;
                            entry.triangles_before += m.triangles_before;
                            entry.triangles_after += m.triangles_after;
                        }
                        if huge_threshold > 0 && telemetry.bto_bytes >= huge_threshold {
                            huge.push(telemetry);
                        }
                    }
                }
                Err(error) => stats.warnings.push(format!("LOD{level} object quad error: {error}")),
            }
        }
        let k = settings.objects.object_lod_top_model_count.max(1);
        let done_frac = ((i + 1) as f32 / total).min(1.0);
        let models: Vec<ObjectModelTelemetry> = models.into_values().collect();
        if simplify.shapes_considered > 0 || !models.is_empty() {
            progress.report(
                &format!(
                    "object LOD L{level}: shapes={} tris={} top_out=[{}]",
                    simplify.shapes_considered,
                    simplify.triangles_after,
                    top_models(&models, k)
                ),
                done_frac,
            );
        }
        huge.sort_by(|a, b| b.bto_bytes.cmp(&a.bto_bytes));
        for tile in huge.iter().take(k) {
            let path = match &tile.bto_path {
                Some(path) => path.display().to_string(),
                None => format!("LOD{} {} {}", tile.level, tile.x, tile.y),
            };
            stats.warnings.push(format!(
                "object LOD L{} huge BTO {:.1}MB {path} top_models=[{}]",
                tile.level,
                tile.bto_bytes as f64 / 1_048_576.0,
                top_models(&tile.models, k)
            ));
        }
        clear_object_caches();
    }
    if let Some(instancing) = &instancing {
        let finished = instancing.finish(&world.editor_id, settings, paths)?;
        stats.dds += finished.dds;
        stats.warnings.extend(finished.warnings);
    }
    progress.report("done", 1.0);
    Ok(stats)
}

pub fn run_trees(
    world: &WorldspaceInput,
    settings: &LodSettings,
    game: &Game,
    paths: &LodPaths,
    atlas: &AtlasResult,
    progress: &mut dyn Progress,
) -> anyhow::Result<LodGenStats> {
    run_trees_jobs(world, settings, game, paths, atlas, &LodJobs::local(&paths.output_dir), progress)
}

/// Tree-list indices of a written `.btt`; stops at the first short read.
fn btt_indices(path: &Path) -> Vec<i32> {
    let Ok(bytes) = source_vfs::read(path) else { return Vec::new() };
    let read = |at: usize| bytes.get(at..at + 4).map(|b| i32::from_le_bytes(b.try_into().expect("four bytes")));
    let mut indices = Vec::new();
    let Some(types) = read(0) else { return indices };
    let mut at = 4usize;
    for _ in 0..types.max(0) {
        let (Some(index), Some(count)) = (read(at), read(at + 4)) else { break };
        indices.push(index);
        at += 8 + count.max(0) as usize * 32;
        if at > bytes.len() {
            break;
        }
    }
    indices
}

pub fn run_trees_jobs(
    world: &WorldspaceInput,
    settings: &LodSettings,
    game: &Game,
    paths: &LodPaths,
    atlas: &AtlasResult,
    jobs: &LodJobs,
    progress: &mut dyn Progress,
) -> anyhow::Result<LodGenStats> {
    let mut stats = LodGenStats::default();
    if settings.global.generate_trees && settings.trees.trees_3d {
        return Ok(stats);
    }
    let billboard_mode = !settings.trees.trees_3d;
    let manifest = if billboard_mode {
        let ctx = QuadCtx { world, settings, game, paths, level: settings.global.lod_min };
        let manifest = crate::trees::load_billboard_manifest(&ctx);
        if manifest.is_none() {
            let id = &world.editor_id;
            stats.warnings.push(format!(
                "Billboard manifest not found for '{id}' \u{2014} run the Python billboard generator first. Expected: {id}_billboard_manifest.json"
            ));
        }
        manifest
    } else {
        None
    };
    let levels = run_levels(settings);
    let total = levels.len() as f32;
    let mut placed = BTreeSet::new();
    for (i, &level) in levels.iter().enumerate() {
        let quads = bucket_quads(world, settings, level, crate::trees::is_tree);
        progress.report(&format!("LOD{level}: generating {} tree quads", quads.len()), i as f32 / total);
        let work = |quad: &QuadDesc| {
            let ctx = QuadCtx { world, settings, game, paths, level };
            if billboard_mode {
                let trees: Vec<&StaticDesc> = quad.static_refs(world).filter(|r| crate::trees::is_tree(r)).collect();
                if trees.is_empty() {
                    return Ok(QuadOutputs::default());
                }
                crate::trees::billboard_place::generate_quad(quad, &ctx, atlas, &trees, manifest.as_ref())
            } else {
                crate::trees::generate_quad(quad, &ctx, atlas)
            }
        };
        let estimates = vec![256 * MIB; quads.len()];
        for result in run_quads("trees", world, settings, jobs, &quads, &estimates, &work) {
            match result {
                Ok((outputs, refused)) => {
                    stats.warnings.extend(refused.iter().map(|entry| format!("LOD{level} tree quad sink: {entry}")));
                    for mesh in &outputs.meshes {
                        if mesh.to_string_lossy().ends_with(".btt") {
                            stats.btt += 1;
                            placed.extend(btt_indices(mesh));
                        } else {
                            stats.bto += 1;
                        }
                    }
                    stats.dds += outputs.textures.len() as u32;
                }
                Err(error) => stats.warnings.push(format!("LOD{level} tree quad error: {error}")),
            }
        }
        clear_object_caches();
    }
    if let (true, Some(manifest)) = (billboard_mode, &manifest) {
        let entries: Vec<crate::output::btt::LstEntry> = manifest
            .entries
            .iter()
            .filter(|e| placed.contains(&e.index))
            .map(|e| crate::output::btt::LstEntry {
                index: e.index,
                width: e.width,
                height: e.height,
                uv_min_x: e.uv_min_x,
                uv_max_x: e.uv_max_x,
                uv_min_y: e.uv_min_y,
                uv_max_y: e.uv_max_y,
            })
            .collect();
        let path = paths.output_dir.join(crate::naming::tree_list(&world.editor_id).replace('\\', "/"));
        crate::output::btt::write_tree_list(&path, &entries)?;
    }
    if billboard_mode {
        progress.report("done", 1.0);
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quad_origin_known_answers() {
        assert_eq!(object_quad_origin((-25 * 4096 + 1) as f32, -25, 4, 16384.0), -25);
        assert_eq!(object_quad_origin((-21 * 4096 + 128) as f32, -25, 4, 16384.0), -21);
        assert_eq!(object_quad_origin(-1.0, 0, 4, 16384.0), -4);
        assert_eq!(object_quad_origin((-126 * 4096 - 1) as f32, -126, 8, 32768.0), -134);
        assert_eq!(object_quad_origin(0.0, -126, 8, 32768.0), -6);
        assert_eq!(object_quad_origin((-100 * 4096 + 1) as f32, -126, 8, 32768.0), -102);
    }

    #[test]
    fn widening_known_answers() {
        let cells = |coords: &[(i32, i32)]| {
            let cells = coords
                .iter()
                .map(|&(x, y)| crate::input::CellInput {
                    x,
                    y,
                    heights: vec![0.0; 1089],
                    vertex_colors: vec![[255; 3]; 1089],
                    layers: Vec::new(),
                    hidden_quadrants: [false; 4],
                    water_height: f32::MIN,
                })
                .collect();
            WorldspaceInput::from_cells("W", cells)
        };
        assert_eq!(widen_source_window(&cells(&[(-99, -99), (100, 100)]), (-64, -64), 128, 32), ((-128, -128), 256));
        assert_eq!(widen_source_window(&cells(&[(-60, -60), (60, 60)]), (-64, -64), 128, 32), ((-64, -64), 128));
    }
}
