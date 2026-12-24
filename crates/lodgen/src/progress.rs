use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::game::Game;
use crate::input::WorldspaceInput;
use crate::settings::LodSettings;

#[derive(Clone, Debug)]
pub struct LodPaths {
    pub data_dirs: Vec<PathBuf>,
    pub output_dir: PathBuf,
    pub source_data_dir: Option<PathBuf>,
}

#[derive(Clone)]
pub struct LodJobs {
    pub sink: Arc<regen_core::Sink>,
    pub budget: Arc<regen_core::MemoryBudget>,
    pub cancel: Arc<AtomicBool>,
    pub inputs: [u8; 32],
}

impl LodJobs {
    pub fn local(output_dir: &Path) -> Self {
        Self {
            sink: Arc::new(regen_core::Sink::loose(output_dir.to_path_buf())),
            budget: Arc::new(regen_core::MemoryBudget::default()),
            cancel: Arc::new(AtomicBool::new(false)),
            inputs: [0; 32],
        }
    }
}

pub trait Progress {
    fn report(&mut self, msg: &str, frac: f32);
}

#[derive(Default, Debug, Clone)]
pub struct LodGenStats {
    pub btr: u32,
    pub bto: u32,
    pub btt: u32,
    pub dds: u32,
    pub lod_written: bool,
    pub warnings: Vec<String>,
}

#[derive(Default, Debug)]
pub struct QuadOutputs {
    pub meshes: Vec<PathBuf>,
    pub textures: Vec<PathBuf>,
    pub object_lod: Option<ObjectQuadTelemetry>,
}

#[derive(Default, Debug, Clone)]
pub struct ObjectSimplifyStats {
    pub shapes_considered: u64,
    pub shapes_skipped: u64,
    pub shapes_simplified: u64,
    pub attr_simplifier_count: u64,
    pub sloppy_count: u64,
    pub budget_clamp_count: u64,
    pub triangles_before: u64,
    pub triangles_after: u64,
}

impl ObjectSimplifyStats {
    pub fn add(&mut self, other: &ObjectSimplifyStats) {
        self.shapes_considered += other.shapes_considered;
        self.shapes_skipped += other.shapes_skipped;
        self.shapes_simplified += other.shapes_simplified;
        self.attr_simplifier_count += other.attr_simplifier_count;
        self.sloppy_count += other.sloppy_count;
        self.budget_clamp_count += other.budget_clamp_count;
        self.triangles_before += other.triangles_before;
        self.triangles_after += other.triangles_after;
    }

    pub fn triangles_saved(&self) -> u64 {
        self.triangles_before.saturating_sub(self.triangles_after)
    }
}

#[derive(Default, Debug, Clone)]
pub struct ObjectModelTelemetry {
    pub model: String,
    pub shape_count: u64,
    pub triangles_before: u64,
    pub triangles_after: u64,
}

impl ObjectModelTelemetry {
    pub fn triangles_saved(&self) -> u64 {
        self.triangles_before.saturating_sub(self.triangles_after)
    }
}

#[derive(Default, Debug, Clone)]
pub struct ObjectQuadTelemetry {
    pub level: i32,
    pub x: i32,
    pub y: i32,
    pub bto_path: Option<PathBuf>,
    pub bto_bytes: u64,
    pub output_shape_count: u64,
    pub shape_build_secs: f64,
    pub write_report: crate::output::bto::BtoWriteReport,
    pub simplify: ObjectSimplifyStats,
    pub models: Vec<ObjectModelTelemetry>,
}

pub struct QuadCtx<'a> {
    pub world: &'a WorldspaceInput,
    pub settings: &'a LodSettings,
    pub game: &'a Game,
    pub paths: &'a LodPaths,
    pub level: i32,
}
