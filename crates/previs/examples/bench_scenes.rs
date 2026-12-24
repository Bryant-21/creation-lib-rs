//! Repeats a frozen scene as concurrent cluster jobs, including occupancy,
//! solving and tome serialization: `<scene> <report.json> <workers> <jobs> [sky]`.
use std::time::Instant;

use previs_native::scene::Scene;
use previs_native::umbra_solve::{Occupancy, Reach, SolveParams, Solved, scene_volume, solve_occupancy_profiled};
use serde::Serialize;
use regen_core::{AssetJob, ItemFailure, JobCx, JobKey, JobKind, Jobs, Sink};

#[path = "support/memory.rs"]
mod memory;

#[derive(Serialize)]
struct Output {
    sha256: String,
    bytes: usize,
    objects: usize,
    tiles: usize,
    cells: usize,
    occupied_blocks: usize,
}

struct SceneJob<'a> {
    index: usize,
    estimate: u64,
    solve: &'a (dyn Fn() -> Output + Sync),
}

impl AssetJob for SceneJob<'_> {
    const KIND: JobKind = JobKind::PrevisCluster;
    type Out = Output;
    fn key(&self) -> JobKey { JobKey::new(Self::KIND, &self.index.to_le_bytes(), &[]) }
    fn estimate(&self) -> u64 { self.estimate }
    fn run(&self, _: &JobCx<'_>) -> Result<Output, ItemFailure> { Ok((self.solve)()) }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    assert!(args.len() >= 4, "<scene> <report.json> <workers> <jobs> [sky]");
    let mut memory = memory::MemoryMonitor::start();
    let scene = Scene::decode(&std::fs::read(&args[0]).unwrap()).unwrap();
    let volume = scene_volume(&scene.volumes).unwrap();
    let reach = Reach {
        sky: args.get(4).is_some_and(|v| v == "sky"),
        points: scene.volumes.iter().filter(|v| (0..3).all(|k| v[k] == v[k + 3])).map(|v| [v[0], v[1], v[2]]).collect(),
    };
    let workers: usize = args[2].parse().unwrap();
    let jobs: usize = args[3].parse().unwrap();
    let pool = previs_native::worker_pool(Some(workers));
    let params = SolveParams::default();
    let gpu = std::env::var_os("GPU").is_some();
    let budget = regen_core::MemoryBudget::new(12 << 30);
    let _cache = budget.hold_resident(1 << 30);
    let estimate = if std::env::var("ADMISSION").is_ok_and(|v| v == "fixed") {
        768 << 20
    } else {
        previs_native::umbra_solve::estimated_working_bytes(volume, &params)
    };
    let started = Instant::now();
    let solve = || {
        let occupancy = Occupancy::from_scene_on(&scene, &params, gpu);
        let (solved, timing) = solve_occupancy_profiled(occupancy, volume, &params, &reach);
        let Solved::Model(model) = solved else { panic!("no view volume") };
        let tome = previs_native::umbra_build::build_from_model(&model).unwrap();
        drop(model);
        previs_native::umbra_validate::validate(&tome).unwrap();
        let bytes = previs_native::umbra_tome::write(&tome);
        Output {
            sha256: previs_native::sha256_hex(&bytes),
            bytes: bytes.len(),
            objects: tome.num_objects as usize,
            tiles: tome.tiles.iter().flatten().filter(|t| t.is_leaf()).count(),
            cells: tome.tiles.iter().flatten().map(|t| t.num_cells()).sum(),
            occupied_blocks: timing.occupied_blocks,
        }
    };
    let scheduled: Vec<_> = (0..jobs).map(|index| SceneJob { index, estimate, solve: &solve }).collect();
    let sink = Sink::loose(std::path::Path::new(&args[1]).parent().unwrap().to_path_buf());
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let runner = Jobs { workers: Some(workers), budget: &budget, sink: &sink, gpu: None, cancel: &cancel };
    let outputs: Vec<Output> = pool.install(|| runner.run(&scheduled)).into_iter().map(Result::unwrap).collect();
    let seconds = started.elapsed().as_secs_f64();
    let report = serde_json::json!({ "seconds": seconds, "workers": workers, "jobs": jobs, "outputs": outputs, "memory": memory.finish(), "budget_bytes": budget.total(), "estimate_bytes": estimate, "peak_admitted_bytes": budget.stats().peak_in_flight });
    std::fs::write(&args[1], serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    println!("{jobs} cluster jobs on {workers} workers: {seconds:.3}s");
}
