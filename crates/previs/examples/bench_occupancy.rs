//! Times rasterizing saved scenes into occupancy and hashes the voxels, so a
//! rasterizer change can be checked bit for bit and timed without planning.
//!
//! `cargo run --release --example bench_occupancy -- <file.scene>...` (`REPEAT` runs each, default 3;
//! `GPU=1` rasterizes on the GPU).
use previs_native::scene::Scene;
use previs_native::umbra_solve::{Occupancy, SolveParams};
use sha2::{Digest, Sha256};

fn main() {
    let params = SolveParams::default();
    let repeat: usize = std::env::var("REPEAT").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let gpu = std::env::var_os("GPU").is_some();
    for path in std::env::args().skip(1) {
        let scene = Scene::decode(&std::fs::read(&path).unwrap()).unwrap();
        let mut best = f64::INFINITY;
        let mut occupancy = None;
        for _ in 0..repeat {
            let started = std::time::Instant::now();
            occupancy = Some(Occupancy::from_scene_on(&scene, &params, gpu));
            best = best.min(started.elapsed().as_secs_f64());
        }
        let occupancy = occupancy.unwrap();
        if gpu {
            println!("gpu: {:?}", occupancy.gpu_stats);
        }
        let (solid, gates) = occupancy.voxels();
        let mut hash = Sha256::new();
        solid.iter().flatten().for_each(|v| hash.update(v.to_le_bytes()));
        for (at, gate) in &gates {
            at.iter().for_each(|v| hash.update(v.to_le_bytes()));
            hash.update(gate.to_le_bytes());
        }
        println!("{path}: best {best:.3}s of {repeat}, {} solid, {} gate voxels, sha256 {:x}", solid.len(), gates.len(), hash.finalize());
    }
}
