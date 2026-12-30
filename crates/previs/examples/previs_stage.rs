//! Runs the previs stage the way the pipeline does (`stage::plan` with
//! `solve_into`) and writes its report as `<solve_into>\previs_plan.json`.
//!
//! `cargo run --release --example previs_stage -- <plugin> <game data> <extracted root> <solve_into> [workers] [world,...|-] [no-interiors]`
//! `SCENE_DIR=<dir>` also keeps every scene file there.
//! `EXTRA_ARCHIVES` (a path list) adds BA2s outside the game data, e.g. a mod's own.
//! `GPU=1` voxelizes occluders on the GPU; `CELLS=<hex,...>` plans only those CELLs' clusters.
//! `BUDGET_GIB=<n>` replaces the machine's memory budget (12 is a 16 GB PC's).
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use previs_native::jobs::StageJobs;
use previs_native::stage::{PlanRequest, plan_with};
use regen_core::{MemoryBudget, Sink};

#[path = "support/memory.rs"]
mod memory;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let plugin = PathBuf::from(&args[0]);
    let data = PathBuf::from(&args[1]);
    let extracted = PathBuf::from(&args[2]);
    let solve_into = PathBuf::from(&args[3]);
    let workers = args.get(4).and_then(|w| w.parse().ok());
    let worlds = match args.get(5).map(String::as_str) {
        None | Some("-") => Vec::new(),
        Some(list) => list.split(',').map(str::to_string).collect(),
    };
    let interiors = args.get(6).map(String::as_str) != Some("no-interiors");
    let mod_root = plugin.parent().unwrap().to_path_buf();
    let mut archives: Vec<PathBuf> = std::fs::read_dir(&data)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy().to_lowercase();
            name.ends_with(".ba2") && (name.contains(" - meshes") || name.contains(" - materials"))
        })
        .collect();
    archives.sort();
    if let Some(extra) = std::env::var_os("EXTRA_ARCHIVES") {
        archives.extend(std::env::split_paths(&extra));
    }
    let scene_dir = std::env::var_os("SCENE_DIR").map(PathBuf::from);
    let request = PlanRequest {
        read_from: None,
        skip_own_cells: Vec::new(),
        plugin: plugin.clone(),
        master_dirs: vec![mod_root.clone(), data],
        loose_roots: vec![mod_root.join("data"), extracted],
        archives,
        scene_dir: scene_dir.clone().unwrap_or_else(|| solve_into.join("scenes")),
        worlds,
        interiors,
        accept_reference_layer: false,
        small_model_cull: false,
        outdoor_gates: false,
        solve_into: Some(solve_into.clone()),
        keep_scenes: scene_dir.is_some(),
        interior_cdx_only: false,
        single_cdx: false,
        gpu_occupancy: std::env::var_os("GPU").is_some(),
        cells: std::env::var("CELLS").ok().map(|list| {
            // Plugin-local IDs, under the plugin's own index (its master count).
            let mut header = Vec::new();
            std::io::Read::read_to_end(&mut std::io::Read::take(std::fs::File::open(&plugin).unwrap(), 1 << 20), &mut header).unwrap();
            let size = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
            let masters = header[24..24 + size].windows(4).filter(|w| w == b"MAST").count() as u32;
            list.split(',').map(|c| masters << 24 | u32::from_str_radix(c.trim(), 16).unwrap()).collect()
        }),
    };
    let budget = std::env::var("BUDGET_GIB").map_or_else(|_| MemoryBudget::default(), |gib| MemoryBudget::new(gib.parse::<u64>().unwrap() << 30));
    let _plugin = budget.hold_resident(std::fs::metadata(&plugin).unwrap().len());
    let sink = Sink::loose(solve_into.clone());
    let cancel = AtomicBool::new(false);
    let jobs = StageJobs { sink: &sink, budget: &budget, cancel: &cancel };
    let mut memory = memory::MemoryMonitor::start();
    let started = std::time::Instant::now();
    let progress = |done: usize, total: usize| eprintln!("{:.1}s {done}/{total}", started.elapsed().as_secs_f64());
    let (report, _) = previs_native::worker_pool(workers).install(|| plan_with(&request, &jobs, &progress)).unwrap();
    let elapsed = started.elapsed();
    let peaks = memory.finish();
    std::fs::write(solve_into.join("previs_plan.json"), serde_json::to_string_pretty(&report).unwrap()).unwrap();
    std::fs::write(solve_into.join("previs_timing.json"), serde_json::to_string_pretty(&report.timing).unwrap()).unwrap();
    println!(
        "{} jobs, {} stamps, {} skipped in {elapsed:.1?}",
        report.jobs.len(),
        report.stamps.len(),
        report.skipped.len()
    );
    let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    if let Some(peaks) = peaks {
        println!("peak working set {:.2} GiB, private {:.2} GiB", gib(peaks.sampled_peak_working_set_bytes as u64), gib(peaks.sampled_peak_private_bytes as u64));
    }
    println!("budget {:.1} GiB, peak reserved for clusters {:.2} GiB", gib(budget.total()), gib(budget.stats().peak_in_flight));
    let (service, poll) = previs_native::gpu::service_seconds();
    if request.gpu_occupancy {
        println!("GPU {:?}: service thread busy {service:.1}s, waiting on the device {poll:.1}s", previs_native::gpu::adapter());
    }
}
