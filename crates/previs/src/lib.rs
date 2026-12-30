//! Standalone Fallout 4 previs generation reproducing Creation Kit 1.11.137.
//!
//! Scene construction, record ingestion and CELL metadata are independent implementations of the clean-room
//! evidence in `tools/re/projects/ck_previs_precombine/`.

pub mod asset_index;
pub mod assets;
pub mod build;
pub mod cdx;
pub mod cell_offsets;
pub mod cleanup;
pub mod collision_scale;
pub mod combined;
pub mod combined_physics;
pub mod crc;
pub mod csg;
pub mod detect;
pub mod eligibility;
mod embed;
pub mod error;
mod exterior_draws;
pub mod f32ops;
pub mod generation;
pub mod gpu;
pub mod group;
pub mod havok_mesh;
pub mod jobs;
pub mod load_order;
pub mod metadata;
pub mod nif;
pub mod patch;
pub mod plugin;
pub mod precombine;
pub mod precombine_generation;
pub mod precombine_stage;
pub mod previs;
pub mod psg;
pub mod records;
pub mod rooms;
pub mod runtime;
pub mod scene;
pub mod shader;
pub mod stage;
pub mod swap;
pub mod tome;
pub mod umbra_build;
mod umbra_cells;
mod umbra_coarse;
pub mod umbra_hierarchy;
pub mod umbra_query;
pub mod umbra_solve;
pub mod umbra_tome;
pub mod umbra_validate;

/// Half the logical CPUs: the stages share the machine with the game,
/// editors and other conversions, so they never default to every core.
pub fn default_workers() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get()).div_ceil(2).max(1)
}

/// The process's shared pool of `workers` threads (default [`default_workers`]), for tools that
/// run a stage outside a regen.
pub fn worker_pool(workers: Option<usize>) -> std::sync::Arc<rayon::ThreadPool> {
    mk_core::worker_pool::shared(workers.filter(|&n| n > 0).unwrap_or_else(default_workers)).expect("rayon pool")
}

/// Wraps `sink` so it runs at most once per `interval` and always for the last
/// item (`done == total`). A worker that finds another one reporting skips its
/// update; the last item waits.
pub fn throttled_progress(
    interval: std::time::Duration,
    sink: impl Fn(&str, usize, usize) + Sync,
) -> impl Fn(&str, usize, usize) + Sync {
    let last_report = std::sync::Mutex::new(None::<std::time::Instant>);
    move |stage: &str, done: usize, total: usize| {
        let finished = done == total;
        let guard = if finished { last_report.lock().ok() } else { last_report.try_lock().ok() };
        let Some(mut last) = guard else { return };
        if !finished && last.is_some_and(|at| at.elapsed() < interval) {
            return;
        }
        *last = Some(std::time::Instant::now());
        sink(stage, done, total);
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(64);
    for byte in Sha256::digest(data) {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 15) as usize] as char);
    }
    output
}
