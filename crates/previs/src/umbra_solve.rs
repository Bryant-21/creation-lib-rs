//! Clean-room visibility solve: turns a previs scene into the cell/portal graph an Umbra tome encodes.
//!
//! Umbra culls by walking portals from the camera's cell, so the solve only describes empty space. It is
//! conservative: every portal is at least as large as its opening, and every target is listed in each cell it
//! can be seen from. The scene arrives as an [`Occupancy`] of solid voxels on the world lattice.

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::Serialize;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::combined::CombinedRow;
use crate::f32ops::Vec3;
use crate::gpu;
use crate::umbra_cells::{self, Node, Rect};
use crate::umbra_query::MAX_TILE_DEPTH;
use crate::scene::{
    Geometry, INSTANCE_BOX_LISTED, INSTANCE_GATE, INSTANCE_OCCLUDER, INSTANCE_TARGET, INSTANCE_UNLISTED, Instance, LandSurface, Scene, SceneSink, ShapeBox, ShapeBoxSink,
    instance, land_instance, visible_lands,
};

#[derive(Clone, Copy, Debug)]
pub struct SolveParams {
    /// Tile split grid (retail `T 512`); tome bounds are snapped to it.
    pub tile_size: f32,
    /// Cells are labelled within blocks of this edge, so a doorway or leak inside a block cannot join two spaces
    /// into one cell whose portals bypass it. Must divide `tile_size`. Also CK's smallest occluder: the scale its
    /// cell optimizer merges at (at 512 one bunker got three times CK's cell count, at 128 about as many).
    pub block_size: f32,
    /// Occluder voxel edge; gaps narrower than about two voxels close.
    pub voxel_size: f32,
    /// Boxes with solid voxels wider than this split on the tile grid before
    /// the per-tile cell budget applies.
    pub max_voxel_tile: f32,
    /// Sibling tiles join while their cells total fewer than this (CK's
    /// collapse; retail leaf tiles hold 50-90 cells, never over 95).
    pub max_tile_cells: u32,
    /// Cell-tree boxes this small stop splitting and take their majority cell. At 128 a thin wall inside a block
    /// hands open space on one side to the cell on the other (0.3% of one bunker) for about 20% less tome.
    pub min_tree_leaf: f32,
    /// Sealed empty pockets with fewer voxels than this (a 3-voxel cube: hollows inside walls and props) cannot
    /// hold the camera and count as solid.
    pub min_cell_voxels: usize,
    /// Objects are listed in every cell with a voxel this close to their bounds (every CK listing is within 32
    /// units of its cell).
    pub list_margin: f32,
}

impl Default for SolveParams {
    fn default() -> Self {
        Self {
            tile_size: 512.0,
            block_size: 128.0,
            voxel_size: 16.0,
            max_voxel_tile: 4096.0,
            max_tile_cells: 96,
            min_tree_leaf: 16.0,
            min_cell_voxels: 27,
            list_margin: 32.0,
        }
    }
}

impl SolveParams {
    /// A lattice whose voxels are this one's blocks, to count the blocks a scene touches.
    pub(crate) fn of_blocks(&self) -> Self {
        Self { voxel_size: self.block_size, block_size: self.block_size * 8.0, ..*self }
    }

    fn block_voxels(&self) -> usize {
        (self.block_size / self.voxel_size).round().max(1.0) as usize
    }
}

const BASE_WORKING_BYTES: u64 = 256 << 20;

/// Admission estimate for a bounded camera volume, as if geometry filled it: labels and relabel scratch.
pub fn estimated_working_bytes(bounds: Aabb, params: &SolveParams) -> u64 {
    let blocks = (0..3).map(|axis| {
        ((bounds.max[axis] / params.block_size).ceil() - (bounds.min[axis] / params.block_size).floor()).max(1.0) as u64
    }).fold(1u64, u64::saturating_mul);
    let voxels = (params.block_size / params.voxel_size) as u64;
    BASE_WORKING_BYTES.saturating_add(blocks.saturating_mul(voxels.pow(3).saturating_mul(12)))
}

/// Admission estimate for geometry that touches `blocks` blocks. A solve's memory follows those, not the empty space
/// around them: FO76's largest interiors peak at 4 to 7 KiB for each, tome included.
pub fn occupied_working_bytes(blocks: u64) -> u64 {
    BASE_WORKING_BYTES + blocks * (8 << 10)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb {
    pub min: Vec3,
    pub max: Vec3,
}

impl Aabb {
    fn overlaps(&self, other: &Aabb) -> bool {
        (0..3).all(|a| self.min[a] <= other.max[a] && other.min[a] <= self.max[a])
    }

    fn grown(&self, by: f32) -> Aabb {
        Aabb { min: self.min.map(|v| v - by), max: self.max.map(|v| v + by) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PortalTarget {
    Tile { tile: u32, cell: u32 },
    Outside,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Portal {
    /// 0–5: axis is `face >> 1`, the low bit selects the max side.
    pub face: u8,
    pub plane: f32,
    pub extent: [[f32; 2]; 2],
    pub target: PortalTarget,
}

/// A way through a door to `cell` of the same tile, open only while the
/// door is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GatePortal {
    pub gate: u32,
    pub cell: u32,
    pub bounds: Aabb,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub bounds: Aabb,
    pub portals: Vec<Portal>,
    pub gates: Vec<GatePortal>,
    pub objects: Vec<u32>,
}

/// Point-to-cell lookup inside a tile: leaves are `None` for solid space.
#[derive(Clone, Debug, PartialEq)]
pub enum KdNode {
    Split { axis: u8, value: f32, low: Box<KdNode>, high: Box<KdNode> },
    Leaf { cell: Option<u32> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tile {
    pub bounds: Aabb,
    pub tree: KdNode,
    pub cells: Vec<Cell>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Object {
    /// Bethesda target ID (`Instance::object_id`).
    pub user_id: u32,
    pub bounds: Aabb,
    /// The runtime culls the object beyond this distance (`f32::MAX`: never).
    pub max_distance: f32,
    /// The voxels its triangles touch, sorted (`None` for a box-only target). A surface is seen only from the empty
    /// voxels next to it, so the object is listed in their cells; a box reaching through a wall would otherwise
    /// show it from the room behind. An empty one is listed nowhere.
    pub surface: Option<Arc<[[i32; 3]]>>,
    /// The box the tome gives the game when it is not `bounds`: for a placed reference, CK's, the base's OBND placed by
    /// the reference. The game draws a listed object when this box's screen rect meets a reached cell's coverage.
    pub tome_box: Option<Aabb>,
}

impl Object {
    pub fn tome_bounds(&self) -> Aabb {
        self.tome_box.unwrap_or(self.bounds)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VisModel {
    pub bounds: Aabb,
    /// Tile hierarchy over `bounds`; its leaves hold indices into `tiles`.
    pub top: KdNode,
    pub tiles: Vec<Tile>,
    pub objects: Vec<Object>,
    pub gates: Vec<u32>,
}

const NO_GATE: u32 = u32::MAX;

fn transform_point(t: &[f32; 12], p: &Vec3) -> Vec3 {
    std::array::from_fn(|a| t[a * 4] * p[0] + t[a * 4 + 1] * p[1] + t[a * 4 + 2] * p[2] + t[a * 4 + 3])
}

fn triangle_bounds(tri: &[Vec3; 3]) -> Aabb {
    Aabb {
        min: std::array::from_fn(|a| tri[0][a].min(tri[1][a]).min(tri[2][a])),
        max: std::array::from_fn(|a| tri[0][a].max(tri[1][a]).max(tri[2][a])),
    }
}

fn sub(a: &Vec3, b: &Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: &Vec3, b: &Vec3) -> Vec3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn dot(a: &Vec3, b: &Vec3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn triangle_overlaps_box(tri: &[Vec3; 3], centre: &Vec3, half: &Vec3) -> bool {
    let v = [sub(&tri[0], centre), sub(&tri[1], centre), sub(&tri[2], centre)];
    let edges = [sub(&v[1], &v[0]), sub(&v[2], &v[1]), sub(&v[0], &v[2])];
    let separated = |axis: &Vec3| {
        let p = [dot(&v[0], axis), dot(&v[1], axis), dot(&v[2], axis)];
        let radius = half[0] * axis[0].abs() + half[1] * axis[1].abs() + half[2] * axis[2].abs();
        p[0].min(p[1]).min(p[2]) > radius || p[0].max(p[1]).max(p[2]) < -radius
    };
    // Axes run cheapest and most rejecting first; the order does not change the verdict. On a box axis `separated`
    // is exact: the zero terms add a signed zero and the radius is the half size.
    for a in 0..3 {
        let p = [v[0][a], v[1][a], v[2][a]];
        if p[0].min(p[1]).min(p[2]) > half[a] || p[0].max(p[1]).max(p[2]) < -half[a] {
            return false;
        }
    }
    let normal = cross(&edges[0], &edges[1]);
    if normal != [0.0; 3] && separated(&normal) {
        return false;
    }
    let units = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for unit in &units {
        for edge in &edges {
            let axis = cross(unit, edge);
            if axis != [0.0; 3] && separated(&axis) {
                return false;
            }
        }
    }
    true
}

/// Solid occluder voxels on the world lattice (voxel `i` spans `[i * voxel, (i + 1) * voxel)` on each axis),
/// with the targets, gates and Z range the solve reads from a scene.
///
/// A planner rasterizes each triangle as it arrives and keeps none. A voxel is solid when an occluder triangle
/// touches it by the closed separating-axis test on the voxel's box: a face exactly on a voxel face marks the
/// voxels on both sides, as CK's does (HOW_PREVIS_WORKS.md, 2.2).
pub struct Occupancy {
    voxel: f32,
    block: usize,
    words: usize,
    slots: FxHashMap<[i32; 3], u32>,
    bits: Vec<u64>,
    /// The last block looked up, which the next voxel usually shares.
    recent: Option<([i32; 3], u32)>,
    footprint: Option<[[i32; 2]; 3]>,
    /// Voxels a door's triangles touch, with the door's gate index; [`Self::seal`] keeps those no other occluder
    /// touches and makes them solid, so a closed door separates cells.
    gate_voxels: Vec<([i32; 3], u32)>,
    pub objects: Vec<Object>,
    pub gates: Vec<u32>,
    z_range: [f32; 2],
    scratch: Vec<Vec3>,
    /// The voxels the target being added touches so far, as this set's solid ones.
    touched: Option<Box<Occupancy>>,
    gpu: Option<gpu::Batch>,
    /// Queued triangles of targets, whose touched voxels are wanted too, and where each target's start.
    gpu_targets: (gpu::Batch, Vec<QueuedTarget>),
    pub gpu_stats: GpuStats,
}

struct QueuedTarget {
    /// Its index in [`Occupancy::objects`].
    object: usize,
    first_triangle: usize,
    solid: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct GpuStats {
    pub triangles: usize,
    pub fallback: usize,
    pub flushes: usize,
    pub seconds: f64,
    pub failed: bool,
}

impl Occupancy {
    /// An empty occupancy on `params`' lattice. With a `footprint` (a world box, unbounded axes infinite) only
    /// voxels inside it are kept, since geometry out of the camera's reach does not occlude.
    pub fn new(params: &SolveParams, footprint: Option<Aabb>) -> Self {
        let block = params.block_voxels();
        assert!(block.is_power_of_two(), "block_size / voxel_size must be a power of two");
        let voxel = params.voxel_size;
        let index = |v: f32| (v as f64 / voxel as f64).floor() as i32;
        Occupancy {
            footprint: footprint.map(|f| std::array::from_fn(|a| [index(f.min[a]), (f.max[a] as f64 / voxel as f64).ceil() as i32])),
            ..Self::on(voxel, block)
        }
    }

    /// An empty occupancy without a footprint.
    fn on(voxel: f32, block: usize) -> Self {
        Occupancy {
            voxel,
            block,
            words: (block * block * block).div_ceil(64),
            slots: FxHashMap::default(),
            bits: Vec::new(),
            recent: None,
            footprint: None,
            gate_voxels: Vec::new(),
            objects: Vec::new(),
            gates: Vec::new(),
            z_range: [f32::INFINITY, f32::NEG_INFINITY],
            scratch: Vec::new(),
            touched: None,
            gpu: None,
            gpu_targets: Default::default(),
            gpu_stats: GpuStats::default(),
        }
    }

    /// Rasterizes later non-gate triangles, and labels the solve's blocks, on the GPU when an adapter is present
    /// and the lattice is supported (see [`crate::gpu`]); returns whether it will. Results are bit-identical
    /// either way.
    pub fn use_gpu(&mut self) -> bool {
        if self.gpu.is_none() && gpu::supports(self.voxel, self.block) && gpu::available() {
            self.gpu = Some(gpu::Batch::default());
        }
        self.gpu.is_some()
    }

    fn flush_gpu(&mut self) {
        let Some(batch) = self.gpu.as_mut().filter(|b| !b.is_empty()).map(std::mem::take) else {
            return;
        };
        let started = Instant::now();
        let (voxel, block, words) = (self.voxel, self.block, self.words);
        let (mut batch, result) = gpu::rasterize(batch, voxel, block, |origin, dims, bits| {
            let per_block = words * 2;
            for (index, block_bits) in bits.chunks_exact(per_block).enumerate() {
                if block_bits.iter().all(|&w| w == 0) {
                    continue;
                }
                let at = [index % dims[0], index / dims[0] % dims[1], index / (dims[0] * dims[1])];
                let key = std::array::from_fn(|a| origin[a] + at[a] as i32);
                let slot = self.slot(key, true).unwrap() as usize * words;
                for (word, pair) in self.bits[slot..slot + words].iter_mut().zip(block_bits.chunks_exact(2)) {
                    *word |= pair[0] as u64 | (pair[1] as u64) << 32;
                }
            }
        });
        let redo: Vec<usize> = match result {
            Ok(fallback) => fallback,
            Err(_) => {
                self.gpu_stats.failed = true;
                (0..batch.len()).collect()
            }
        };
        for &index in &redo {
            self.fill_columns(&batch.get(index), NO_GATE, None, true);
        }
        self.gpu_stats.triangles += batch.len();
        self.gpu_stats.fallback += redo.len();
        self.gpu_stats.flushes += 1;
        self.gpu_stats.seconds += started.elapsed().as_secs_f64();
        batch.clear();
        self.gpu = Some(batch);
    }

    /// Finds the queued targets' surfaces and marks the solid ones' voxels.
    fn flush_targets(&mut self) {
        let (batch, targets) = std::mem::take(&mut self.gpu_targets);
        if batch.is_empty() {
            return;
        }
        let started = Instant::now();
        let mut touched = self.touched.take().unwrap_or_else(|| Box::new(Self::on(self.voxel, self.block)));
        let mut next = 0;
        for run in batch.hit_runs() {
            let hits = gpu::hits(&batch, run.clone(), self.voxel);
            self.gpu_stats.failed |= hits.is_err();
            let mut columns = hits.as_ref().map_or(&[][..], |hits| &hits.columns);
            for triangle in run.clone() {
                while next < targets.len() && targets[next].first_triangle == triangle {
                    if next > 0 {
                        self.set_surface(&targets[next - 1], &mut touched);
                    }
                    next += 1;
                }
                let queued = batch.get(triangle);
                let on_cpu = hits.as_ref().map_or(1, |hits| hits.fallback[triangle - run.start]) != 0;
                if !columns.is_empty() {
                    let [ua, va] = other_axes(queued.axis);
                    let width = (queued.hi[ua] - queued.lo[ua]) as usize;
                    let (own, rest) = columns.split_at(width * (queued.hi[va] - queued.lo[va]) as usize);
                    columns = rest;
                    for (index, &hit) in own.iter().enumerate().filter(|(_, hit)| !on_cpu && *hit & 0xff != 0) {
                        let mut at = [0; 3];
                        at[ua] = queued.lo[ua] + (index % width) as i32;
                        at[va] = queued.lo[va] + (index / width) as i32;
                        for bit in (0..8).filter(|bit| hit >> bit & 1 == 1) {
                            at[queued.axis] = queued.lo[queued.axis] + (hit >> 8) as i32 + bit;
                            touched.set_solid(at);
                        }
                    }
                }
                if on_cpu {
                    self.gpu_stats.fallback += 1;
                    self.fill_columns(&queued, NO_GATE, Some(&mut touched), false);
                }
            }
        }
        self.set_surface(&targets[next - 1], &mut touched);
        self.touched = Some(touched);
        self.gpu_stats.triangles += batch.len();
        self.gpu_stats.flushes += 1;
        self.gpu_stats.seconds += started.elapsed().as_secs_f64();
    }

    /// Adds the voxels in `touched` to a target's surface, leaving none there.
    fn set_surface(&mut self, target: &QueuedTarget, touched: &mut Occupancy) {
        for &at in self.objects[target.object].surface.as_deref().unwrap_or_default() {
            touched.set_solid(at);
        }
        let surface = touched.take_solid();
        if target.solid {
            surface.iter().for_each(|&at| self.set_solid(at));
        }
        self.objects[target.object].surface = (!surface.is_empty()).then(|| surface.into());
    }

    pub fn drop_small_model_cull(&mut self) {
        for object in &mut self.objects {
            object.max_distance = f32::MAX;
        }
    }

    pub fn from_scene(scene: &Scene, params: &SolveParams) -> Self {
        Self::from_scene_on(scene, params, false)
    }

    pub fn from_scene_on(scene: &Scene, params: &SolveParams, gpu: bool) -> Self {
        let mut occupancy = Occupancy::new(params, None);
        if gpu {
            occupancy.use_gpu();
        }
        for instance in &scene.instances {
            if let Some(geometry) = scene.geometries.get(instance.model_index as usize) {
                occupancy.add_instance(instance, geometry);
            }
        }
        occupancy.seal();
        occupancy
    }

    pub fn add_instance(&mut self, instance: &Instance, geometry: &Geometry) {
        let occludes = instance.flags & (INSTANCE_OCCLUDER | INSTANCE_GATE) != 0;
        let target = instance.flags & INSTANCE_TARGET != 0;
        let gate = if instance.flags & INSTANCE_GATE != 0 {
            self.gates.push(instance.object_id);
            self.gates.len() as u32 - 1
        } else {
            NO_GATE
        };
        let bounds = if target { target_bounds(geometry, &instance.transform) } else { None };
        let listed_by_box = instance.flags & (INSTANCE_UNLISTED | INSTANCE_BOX_LISTED) != 0;
        let mut touched =
            (bounds.is_some() && !listed_by_box).then(|| self.touched.take().unwrap_or_else(|| Box::new(Self::on(self.voxel, self.block))));
        let first_triangle = self.gpu_targets.0.len();
        if occludes || touched.is_some() {
            let mut world = std::mem::take(&mut self.scratch);
            world.clear();
            world.extend(geometry.vertices.iter().map(|v| transform_point(&instance.transform, v)));
            for t in &geometry.triangles {
                let (Some(a), Some(b), Some(c)) = (world.get(t[0] as usize), world.get(t[1] as usize), world.get(t[2] as usize))
                else {
                    continue;
                };
                self.rasterize(&[*a, *b, *c], gate, touched.as_deref_mut(), occludes);
            }
            self.scratch = world;
        }
        let surface = touched.as_deref_mut().map(Occupancy::take_solid).unwrap_or_default();
        self.touched = touched.or(self.touched.take());
        if let Some(bounds) = bounds {
            if self.gpu_targets.0.len() > first_triangle {
                self.gpu_targets.1.push(QueuedTarget { object: self.objects.len(), first_triangle, solid: occludes });
            }
            let surface = if instance.flags & INSTANCE_UNLISTED != 0 { Some(Arc::default()) } else { (!surface.is_empty()).then(|| surface.into()) };
            self.objects.push(Object { user_id: instance.object_id, bounds, max_distance: cull_distance(instance), surface, tome_box: None });
        }
        if self.gpu_targets.0.full() {
            self.flush_targets();
        }
    }

    #[cfg(test)]
    fn add_triangle(&mut self, tri: &[Vec3; 3], gate: u32) {
        self.rasterize(tri, gate, None, true);
    }

    /// Marks the voxels `tri` touches solid when `solid`, and in `touched`.
    fn rasterize(&mut self, tri: &[Vec3; 3], gate: u32, mut touched: Option<&mut Occupancy>, solid: bool) {
        let bounds = triangle_bounds(tri);
        if solid {
            self.z_range = [self.z_range[0].min(bounds.min[2]), self.z_range[1].max(bounds.max[2])];
        }
        if !(0..3).all(|a| bounds.min[a].is_finite() && bounds.max[a].is_finite()) {
            return;
        }
        let voxel = self.voxel;
        // From the voxel below a bound on a voxel face, which touches it too.
        let mut lo: [i32; 3] = std::array::from_fn(|a| (bounds.min[a] as f64 / voxel as f64).ceil() as i32 - 1);
        let mut hi: [i32; 3] = std::array::from_fn(|a| (bounds.max[a] as f64 / voxel as f64).floor() as i32 + 1);
        if let Some(footprint) = self.footprint {
            for a in 0..3 {
                lo[a] = lo[a].max(footprint[a][0]);
                hi[a] = hi[a].min(footprint[a][1]);
            }
        }
        if (0..3).any(|a| lo[a] >= hi[a]) {
            return;
        }
        let normal = cross(&sub(&tri[1], &tri[0]), &sub(&tri[2], &tri[0]));
        // Walk columns along the dominant normal axis and test only the voxels
        // the triangle's plane crosses: cost follows area, not bounding volume.
        let axis = (0..3).max_by(|&a, &b| normal[a].abs().total_cmp(&normal[b].abs())).unwrap();
        if normal[axis] == 0.0 {
            return;
        }
        let offset = dot(&normal, &tri[0]);
        let queued = gpu::Queued { tri: *tri, normal, offset, axis, lo, hi };
        if gate == NO_GATE
            && let Some(batch) = &mut self.gpu
            && gpu::exact_on_gpu(tri, &lo, &hi)
        {
            if touched.is_some() {
                if self.gpu_targets.0.push(&queued) {
                    return;
                }
            } else if batch.push(&queued) {
                if batch.full() {
                    self.flush_gpu();
                }
                return;
            }
        }
        // Most triangles are smaller than a voxel, and the target's others already touch all theirs.
        if let Some(touched) = touched.as_deref_mut()
            && (0..3).all(|a| hi[a] - lo[a] <= 2)
            && (lo[2]..hi[2]).all(|z| (lo[1]..hi[1]).all(|y| (lo[0]..hi[0]).all(|x| touched.is_solid([x, y, z]))))
        {
            return;
        }
        self.fill_columns(&queued, gate, touched, solid);
    }

    fn fill_columns(
        &mut self,
        &gpu::Queued { ref tri, normal, offset, axis, lo, hi }: &gpu::Queued,
        gate: u32,
        mut touched: Option<&mut Occupancy>,
        solid: bool,
    ) {
        let voxel = self.voxel;
        let half = voxel * 0.5;
        let [ua, va] = other_axes(axis);
        let plane_at = |u: f32, v: f32| (offset - normal[ua] * u - normal[va] * v) / normal[axis];
        for v in lo[va]..hi[va] {
            for u in lo[ua]..hi[ua] {
                let (u0, v0) = (u as f32 * voxel, v as f32 * voxel);
                let corners = [plane_at(u0, v0), plane_at(u0 + voxel, v0), plane_at(u0, v0 + voxel), plane_at(u0 + voxel, v0 + voxel)];
                let (low, high) = corners.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(l, h), &c| (l.min(c), h.max(c)));
                let from = ((low / voxel).floor() - 1.0).max(lo[axis] as f32) as i32;
                let to = ((high / voxel).floor() + 2.0).min(hi[axis] as f32).max(from as f32) as i32;
                for w in from..to {
                    let mut at = [0; 3];
                    at[axis] = w;
                    at[ua] = u;
                    at[va] = v;
                    let known = match touched.as_deref_mut() {
                        Some(touched) => touched.is_solid(at),
                        None => solid && gate == NO_GATE && self.is_solid(at),
                    };
                    if known {
                        continue;
                    }
                    let centre = at.map(|i| i as f32 * voxel + half);
                    if triangle_overlaps_box(tri, &centre, &[half; 3]) {
                        if let Some(touched) = touched.as_deref_mut() {
                            touched.set_solid(at);
                        }
                        if solid {
                            if gate == NO_GATE {
                                self.set_solid(at);
                            } else {
                                self.gate_voxels.push((at, gate));
                            }
                        }
                    }
                }
            }
        }
    }

    fn locate(&self, at: [i32; 3]) -> ([i32; 3], usize) {
        let shift = self.block.trailing_zeros();
        let mask = self.block as i32 - 1;
        let local = at.map(|v| (v & mask) as usize);
        (at.map(|v| v >> shift), (local[2] * self.block + local[1]) * self.block + local[0])
    }

    fn slot(&mut self, block: [i32; 3], create: bool) -> Option<u32> {
        if let Some((recent, slot)) = self.recent
            && recent == block
        {
            return Some(slot);
        }
        let slot = match self.slots.get(&block) {
            Some(&slot) => slot,
            None if create => {
                let slot = (self.bits.len() / self.words) as u32;
                self.bits.resize(self.bits.len() + self.words, 0);
                self.slots.insert(block, slot);
                slot
            }
            None => return None,
        };
        self.recent = Some((block, slot));
        Some(slot)
    }

    fn is_solid(&mut self, at: [i32; 3]) -> bool {
        let (block, bit) = self.locate(at);
        self.slot(block, false).is_some_and(|slot| self.bits[slot as usize * self.words + bit / 64] >> (bit % 64) & 1 != 0)
    }

    fn set_solid(&mut self, at: [i32; 3]) {
        let (block, bit) = self.locate(at);
        let slot = self.slot(block, true).unwrap();
        self.bits[slot as usize * self.words + bit / 64] |= 1 << (bit % 64);
    }

    /// Every solid voxel, sorted, leaving none.
    fn take_solid(&mut self) -> Vec<[i32; 3]> {
        let shift = self.block.trailing_zeros();
        let mask = self.block - 1;
        let mut out = Vec::new();
        for (block, slot) in self.slots.drain() {
            let start = slot as usize * self.words;
            for (index, &word) in self.bits[start..start + self.words].iter().enumerate() {
                let mut word = word;
                while word != 0 {
                    let bit = index * 64 + word.trailing_zeros() as usize;
                    let local = [bit & mask, bit >> shift & mask, bit >> (2 * shift)];
                    out.push(std::array::from_fn(|a| (block[a] << shift) + local[a] as i32));
                    word &= word - 1;
                }
            }
        }
        self.bits.clear();
        self.recent = None;
        out.sort_unstable();
        out
    }

    fn block_bits(&self, block: [i32; 3]) -> Option<&[u64]> {
        debug_assert!(self.gpu.as_ref().is_none_or(gpu::Batch::is_empty), "read before the GPU batch was flushed");
        let slot = *self.slots.get(&block)? as usize;
        Some(&self.bits[slot * self.words..(slot + 1) * self.words])
    }

    /// Adds `other`'s solid voxels and Z range; its queued triangles join this
    /// occupancy's queue, or are rasterized if this one has none.
    ///
    /// Its targets' queued triangles must have gone to [`Self::append`] or [`Self::flush_targets`].
    fn merge(&mut self, mut other: Occupancy) {
        debug_assert!(other.gpu_targets.0.is_empty(), "queued targets would be lost");
        if let Some(queued) = other.gpu.take() {
            match &mut self.gpu {
                Some(batch) => {
                    batch.append(queued);
                    if batch.full() {
                        self.flush_gpu();
                    }
                }
                None => {
                    other.gpu = Some(queued);
                    other.flush_gpu();
                }
            }
        }
        self.gpu_stats.triangles += other.gpu_stats.triangles;
        self.gpu_stats.fallback += other.gpu_stats.fallback;
        self.gpu_stats.flushes += other.gpu_stats.flushes;
        self.gpu_stats.seconds += other.gpu_stats.seconds;
        self.gpu_stats.failed |= other.gpu_stats.failed;
        for (block, slot) in &other.slots {
            let source = &other.bits[*slot as usize * other.words..(*slot as usize + 1) * other.words];
            let target = self.slot(*block, true).unwrap() as usize * self.words;
            for (word, bits) in self.bits[target..target + self.words].iter_mut().zip(source) {
                *word |= bits;
            }
        }
        self.z_range = [self.z_range[0].min(other.z_range[0]), self.z_range[1].max(other.z_range[1])];
    }

    /// [`Self::merge`] of `other` with its objects, after this one's.
    fn append(&mut self, mut other: Occupancy) {
        let (objects, triangles) = (self.objects.len(), self.gpu_targets.0.len());
        let (batch, targets) = std::mem::take(&mut other.gpu_targets);
        self.gpu_targets.0.append(batch);
        self.gpu_targets.1.extend(
            targets.into_iter().map(|t| QueuedTarget { object: t.object + objects, first_triangle: t.first_triangle + triangles, ..t }),
        );
        self.objects.append(&mut other.objects);
        self.merge(other);
        if self.gpu_targets.0.full() {
            self.flush_targets();
        }
    }

    /// Rasterizes queued triangles and orders the gate voxels; call once every instance is in.
    ///
    /// A door voxel another occluder also touches belongs to that occluder, as in CK's tomes: a door reaching
    /// through a floor or wall joins no cells across it.
    pub fn seal(&mut self) {
        self.flush_targets();
        self.flush_gpu();
        let mut gate_voxels = std::mem::take(&mut self.gate_voxels);
        gate_voxels.sort_unstable();
        gate_voxels.dedup();
        gate_voxels.retain(|&(at, _)| !self.is_solid(at));
        for &(at, _) in &gate_voxels {
            self.set_solid(at);
        }
        self.gate_voxels = gate_voxels;
    }

    pub(crate) fn solid_voxels(&self) -> u64 {
        self.bits.iter().map(|w| u64::from(w.count_ones())).sum()
    }

    fn blocks_within(&self, bounds: &Aabb) -> Vec<[i32; 3]> {
        let edge = self.voxel * self.block as f32;
        let lo: [i32; 3] = std::array::from_fn(|a| (bounds.min[a] / edge).round() as i32);
        let hi: [i32; 3] = std::array::from_fn(|a| (bounds.max[a] / edge).round() as i32);
        self.slots.keys().copied().filter(|b| (0..3).all(|a| lo[a] <= b[a] && b[a] < hi[a])).collect()
    }

    fn block_cells(&self, block: [i32; 3], min_cell_voxels: usize) -> (Block, u32) {
        let mut cells = Block::from_bits(self.block_bits(block).unwrap(), self.block);
        let count = label_block(&mut cells, self.block, [self.block; 3], 0, min_cell_voxels, &mut Vec::new(), &mut Vec::new());
        (cells, count)
    }

    /// [`Self::block_cells`] of each of `blocks`, on the GPU when this occupancy uses it (the labels are integers,
    /// so they match either way). Adds the time spent to `busy_nanos`.
    fn blocks_cells(&self, blocks: &[[i32; 3]], min_cell_voxels: usize, mut faces: Option<&mut Vec<gpu::FaceWords>>, busy_nanos: &AtomicU64) -> Vec<(Block, u32)> {
        if self.gpu.is_some() && self.block == 8 {
            let started = Instant::now();
            let bits: Vec<u64> = blocks.iter().flat_map(|b| self.block_bits(*b).unwrap()).copied().collect();
            let mut out = Vec::with_capacity(blocks.len());
            let labelled = gpu::label_blocks(&bits, min_cell_voxels, faces.is_some(), |_, cell, count, mask| {
                if let (Some(words), Some(mask)) = (faces.as_deref_mut(), mask) {
                    words.push(mask);
                }
                out.push((Block { solid: cell.iter().map(|&c| c == NO_CELL).collect(), cell }, count));
            });
            add_elapsed(busy_nanos, started);
            if labelled.is_ok() {
                if out.iter().all(|(block, count)| block.cell.iter().all(|&c| c == NO_CELL || c < *count)) {
                    return out;
                }
                gpu::distrust(&gpu::DISTRUSTED, "block label past its cell count");
            }
            if let Some(words) = faces { words.clear(); }
        }
        blocks
            .par_iter()
            .map(|b| {
                let started = Instant::now();
                let labelled = self.block_cells(*b, min_cell_voxels);
                add_elapsed(busy_nanos, started);
                labelled
            })
            .collect()
    }

    pub fn voxels(&self) -> (Vec<[i32; 3]>, Vec<([i32; 3], u32)>) {
        let b = self.block as i32;
        let mut solid = Vec::new();
        for (block, slot) in &self.slots {
            let bits = &self.bits[*slot as usize * self.words..(*slot as usize + 1) * self.words];
            for bit in 0..self.block.pow(3) {
                if bits[bit / 64] >> (bit % 64) & 1 != 0 {
                    let local = [bit % self.block, bit / self.block % self.block, bit / (self.block * self.block)];
                    solid.push(std::array::from_fn(|a| block[a] * b + local[a] as i32));
                }
            }
        }
        solid.sort_unstable();
        (solid, self.gate_voxels.clone())
    }
}

pub fn target_bounds(geometry: &Geometry, transform: &[f32; 12]) -> Option<Aabb> {
    if geometry.vertices.is_empty() {
        return None;
    }
    let mut bounds = Aabb { min: [f32::INFINITY; 3], max: [f32::NEG_INFINITY; 3] };
    for v in &geometry.vertices {
        let p = transform_point(transform, v);
        for a in 0..3 {
            bounds.min[a] = bounds.min[a].min(p[a]);
            bounds.max[a] = bounds.max[a].max(p[a]);
        }
    }
    Some(bounds)
}

/// A target's cull distance: CK marks small models with the vector
/// `(0, 0, distance)`, else `(0, 0, -1)`.
fn cull_distance(instance: &Instance) -> f32 {
    if instance.vector[2] > 0.0 { instance.vector[2] } else { f32::MAX }
}

pub fn shape_box((geometry, transform, flags): &CombinedRow) -> ShapeBox {
    ShapeBox {
        flags: *flags,
        triangles: geometry.triangles.len() as u32,
        bounds: target_bounds(geometry, transform),
        max_distance: cull_distance(&instance(0, 0, *transform, *flags, geometry)),
    }
}

/// Streams a planned scene into an [`Occupancy`]. Reference models are pooled as a scene pools them: every
/// instance of a model is rasterized from the first reference's copy.
pub struct OccupancySink {
    occupancy: Occupancy,
    params: SolveParams,
    footprint: Option<Aabb>,
    pool: FxHashMap<String, Vec<Option<Geometry>>>,
    pending: Occupancy,
    queued: Vec<QueuedRow>,
    queued_triangles: usize,
    pending_rows: usize,
    pending_targets: bool,
    combined_objects: Vec<Object>,
    has_target: bool,
    has_geometry: bool,
    timing: OccupancyTiming,
    gpu: bool,
}

/// A group shape waiting for [`OccupancySink::rasterize_queued`].
enum QueuedRow {
    Shape(Instance, Geometry),
    Box(Object),
}

/// Group shapes are rasterized in batches of this many, or of [`BATCH_TRIANGLES`], on the pool: a large interior's
/// take most of its planning.
const BATCH_ROWS: usize = 512;
const BATCH_TRIANGLES: usize = 1 << 17;

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct OccupancyTiming {
    pub land_seconds: f64,
    pub direct_seconds: f64,
    pub combined_seconds: f64,
    pub commit_seconds: f64,
    pub instances: usize,
    pub triangles_submitted: usize,
}

impl OccupancySink {
    pub fn new(params: &SolveParams, footprint: Option<Aabb>) -> Self {
        OccupancySink {
            occupancy: Occupancy::new(params, footprint),
            params: *params,
            footprint,
            pool: FxHashMap::default(),
            pending: Occupancy::new(params, footprint),
            queued: Vec::new(),
            queued_triangles: 0,
            pending_rows: 0,
            pending_targets: false,
            combined_objects: Vec::new(),
            has_target: false,
            has_geometry: false,
            timing: OccupancyTiming::default(),
            gpu: false,
        }
    }

    pub fn use_gpu(&mut self) -> bool {
        self.gpu = self.occupancy.use_gpu() && self.pending.use_gpu();
        self.gpu
    }

    pub fn timing(&self) -> OccupancyTiming { self.timing }

    pub fn finish(self) -> Occupancy {
        let mut occupancy = self.occupancy;
        occupancy.objects.extend(self.combined_objects);
        occupancy.seal();
        occupancy
    }

    fn empty_occupancy(&self) -> Occupancy {
        let mut occupancy = Occupancy::new(&self.params, self.footprint);
        if self.gpu {
            occupancy.use_gpu();
        }
        occupancy
    }

    fn take_pending(&mut self) -> Occupancy {
        self.rasterize_queued();
        self.pending_rows = 0;
        self.pending_targets = false;
        let next = self.empty_occupancy();
        std::mem::replace(&mut self.pending, next)
    }

    fn queue(&mut self, row: QueuedRow, triangles: usize) {
        self.queued.push(row);
        self.queued_triangles += triangles;
        if self.queued.len() >= BATCH_ROWS || self.queued_triangles >= BATCH_TRIANGLES {
            self.rasterize_queued();
        }
    }

    fn rasterize_queued(&mut self) {
        self.queued_triangles = 0;
        let mut rows = std::mem::take(&mut self.queued);
        let parts: Vec<Occupancy> = rows
            .par_chunks_mut(8)
            .map(|rows| {
                let mut part = self.empty_occupancy();
                for row in rows {
                    match row {
                        QueuedRow::Shape(instance, geometry) => part.add_instance(instance, &std::mem::take(geometry)),
                        QueuedRow::Box(object) => part.objects.push(object.clone()),
                    }
                }
                part
            })
            .collect();
        for part in parts {
            self.pending.append(part);
        }
    }
}

impl SceneSink for OccupancySink {
    fn lands(&mut self, lands: &[LandSurface]) {
        let started = Instant::now();
        for (index, land) in visible_lands(lands).into_iter().enumerate() {
            let (geometry, instance) = land_instance(land, index as u32);
            self.timing.instances += 1;
            self.timing.triangles_submitted += geometry.triangles.len();
            self.occupancy.add_instance(&instance, &geometry);
            self.has_target = true;
            self.has_geometry = true;
        }
        self.timing.land_seconds += started.elapsed().as_secs_f64();
    }

    fn pooled(&mut self, model_key: &str, direct: Scene) {
        let started = Instant::now();
        self.has_geometry |= !direct.geometries.is_empty();
        if !self.pool.contains_key(model_key) {
            self.pool.insert(model_key.to_string(), Vec::new());
        }
        let models = self.pool.get_mut(model_key).unwrap();
        for (local, geometry) in direct.geometries.into_iter().enumerate() {
            if models.len() <= local {
                models.resize_with(local + 1, || None);
            }
            models[local].get_or_insert(geometry);
        }
        for instance in &direct.instances {
            if let Some(Some(geometry)) = models.get(instance.model_index as usize) {
                self.timing.instances += 1;
                self.timing.triangles_submitted += geometry.triangles.len();
                self.occupancy.add_instance(instance, geometry);
            }
            self.has_target |= instance.flags & INSTANCE_TARGET != 0;
        }
        self.timing.direct_seconds += started.elapsed().as_secs_f64();
    }

    fn combined(&mut self, (geometry, transform, flags): CombinedRow) {
        let started = Instant::now();
        self.timing.instances += 1;
        self.timing.triangles_submitted += geometry.triangles.len();
        let instance = instance(self.pending_rows as u32, 0, transform, flags, &geometry);
        let triangles = geometry.triangles.len();
        self.queue(QueuedRow::Shape(instance, geometry), triangles);
        self.pending_rows += 1;
        self.pending_targets |= flags & INSTANCE_TARGET != 0;
        self.timing.combined_seconds += started.elapsed().as_secs_f64();
    }

    fn commit_combined(&mut self, occluders_only: bool, object_id: &dyn Fn(usize) -> u32) {
        let started = Instant::now();
        let targets = self.pending_targets;
        let mut pending = self.take_pending();
        pending.flush_targets();
        if !occluders_only {
            self.has_target |= targets;
            self.combined_objects.extend(
                pending.objects.iter().map(|o| Object { user_id: object_id(o.user_id as usize), ..o.clone() }),
            );
        }
        self.occupancy.merge(pending);
        self.has_geometry = true;
        self.timing.commit_seconds += started.elapsed().as_secs_f64();
    }

    fn discard_combined(&mut self) {
        self.queued.clear();
        self.take_pending();
    }

    fn has_target(&self) -> bool {
        self.has_target
    }

    fn has_geometry(&self) -> bool {
        self.has_geometry
    }

    fn shape_boxes(&mut self) -> Option<&mut dyn ShapeBoxSink> {
        Some(self)
    }
}

impl ShapeBoxSink for OccupancySink {
    /// [`SceneSink::combined`] of a row that cannot occlude: only a target
    /// leaves anything behind, its box under the row index.
    fn combined_box(&mut self, shape: &ShapeBox, flags: u32) {
        debug_assert_eq!(flags & !(INSTANCE_TARGET | INSTANCE_UNLISTED), 0, "a box cannot occlude");
        let started = Instant::now();
        self.timing.instances += 1;
        self.timing.triangles_submitted += shape.triangles as usize;
        if flags & INSTANCE_TARGET != 0
            && let Some(bounds) = shape.bounds
        {
            let surface = (flags & INSTANCE_UNLISTED != 0).then(Arc::default);
            let object = Object { user_id: self.pending_rows as u32, bounds, max_distance: shape.max_distance, surface, tome_box: None };
            self.queue(QueuedRow::Box(object), 0);
        }
        self.pending_rows += 1;
        self.pending_targets |= flags & INSTANCE_TARGET != 0;
        self.timing.combined_seconds += started.elapsed().as_secs_f64();
    }
}

/// The voxels of one leaf tile, stored per `block`-voxel cube: only blocks holding a solid voxel have voxel
/// data; every other block is uniform air, one cell (`air`).
struct Grid {
    origin: Vec3,
    dims: [usize; 3],
    voxel: f32,
    block: usize,
    block_dims: [usize; 3],
    blocks: Vec<Option<Block>>,
    air: Vec<u32>,
    gate_voxels: Vec<([usize; 3], u32)>,
    /// While a tile is pending, joins and merges relabel cells lazily: a
    /// touched block's stored label plus its `offset` (an air block's label
    /// as is) indexes `labels`, which holds the cell. Empty once resolved.
    offset: Vec<u32>,
    labels: Vec<u32>,
}

#[derive(Clone)]
struct Block {
    solid: Vec<bool>,
    cell: Vec<u32>,
}

impl Block {
    fn from_bits(bits: &[u64], block: usize) -> Self {
        let volume = block * block * block;
        Block { solid: (0..volume).map(|bit| bits[bit / 64] >> (bit % 64) & 1 != 0).collect(), cell: vec![NO_CELL; volume] }
    }
}

const NO_CELL: u32 = u32::MAX;
/// A camera-tree choice: the voxel's tree leaf holds no cell.
const LEAF_NO_CELL: u32 = NO_CELL - 1;

impl Grid {
    fn new(origin: Vec3, dims: [usize; 3], voxel: f32, block: usize) -> Self {
        let block_dims: [usize; 3] = std::array::from_fn(|a| dims[a].div_ceil(block));
        let count = block_dims[0] * block_dims[1] * block_dims[2];
        Grid {
            origin,
            dims,
            voxel,
            block,
            block_dims,
            blocks: std::iter::repeat_with(|| None).take(count).collect(),
            air: vec![NO_CELL; count],
            gate_voxels: Vec::new(),
            offset: vec![0; count],
            labels: Vec::new(),
        }
    }

    fn block_cell(&self, block: &Block, local: usize) -> u32 {
        block.cell[local]
    }

    fn relabel(&mut self, merged: &[u32]) {
        if self.labels.is_empty() {
            self.labels = merged.to_vec();
        } else {
            self.labels.iter_mut().for_each(|c| *c = merged[*c as usize]);
        }
    }

    fn pending_cell_at(&self, x: usize, y: usize, z: usize) -> u32 {
        let (index, local) = self.locate(x, y, z);
        let label = match &self.blocks[index] {
            Some(block) if block.cell[local] == NO_CELL => return NO_CELL,
            Some(block) => block.cell[local] + self.offset[index],
            None => self.air[index],
        };
        if self.labels.is_empty() { label } else { self.labels[label as usize] }
    }

    fn resolve(&mut self) {
        if self.labels.is_empty() {
            return;
        }
        let labels = std::mem::take(&mut self.labels);
        for ((air, block), offset) in self.air.iter_mut().zip(&mut self.blocks).zip(&mut self.offset) {
            match block {
                None => *air = labels[*air as usize],
                Some(block) => block.cell.iter_mut().filter(|c| **c != NO_CELL).for_each(|c| *c = labels[(*c + *offset) as usize]),
            }
            *offset = 0;
        }
    }

    #[cfg(test)]
    fn merge(&mut self, merged: Vec<u32>) {
        self.relabel(&merged);
        self.resolve();
    }

    fn shift_mask(&self) -> (u32, usize) {
        (self.block.trailing_zeros(), self.block - 1)
    }

    fn block_index(&self, bx: usize, by: usize, bz: usize) -> usize {
        (bz * self.block_dims[1] + by) * self.block_dims[0] + bx
    }

    fn locate(&self, x: usize, y: usize, z: usize) -> (usize, usize) {
        let (shift, mask) = self.shift_mask();
        let index = self.block_index(x >> shift, y >> shift, z >> shift);
        (index, ((((z & mask) << shift) | (y & mask)) << shift) | (x & mask))
    }

    fn cell_at(&self, x: usize, y: usize, z: usize) -> u32 {
        let (index, local) = self.locate(x, y, z);
        match &self.blocks[index] {
            Some(block) => self.block_cell(block, local),
            None => self.air[index],
        }
    }

    fn block_range(&self, bx: usize, by: usize, bz: usize) -> ([usize; 3], [usize; 3]) {
        let lo = [bx * self.block, by * self.block, bz * self.block];
        let hi = std::array::from_fn(|a| (lo[a] + self.block).min(self.dims[a]));
        (lo, hi)
    }

    /// Calls `visit(cell, voxels)` for the cells in voxel range `[lo, hi)`:
    /// once per air block, once per voxel of a touched block. Stops when
    /// `visit` returns false.
    fn scan(&self, lo: [usize; 3], hi: [usize; 3], mut visit: impl FnMut(u32, usize) -> bool) {
        let b = self.block;
        let (shift, mask) = self.shift_mask();
        for bz in lo[2] / b..hi[2].div_ceil(b) {
            for by in lo[1] / b..hi[1].div_ceil(b) {
                for bx in lo[0] / b..hi[0].div_ceil(b) {
                    let (block_lo, block_hi) = self.block_range(bx, by, bz);
                    let from: [usize; 3] = std::array::from_fn(|a| block_lo[a].max(lo[a]));
                    let to: [usize; 3] = std::array::from_fn(|a| block_hi[a].min(hi[a]));
                    let index = self.block_index(bx, by, bz);
                    match &self.blocks[index] {
                        None => {
                            let voxels = (to[0] - from[0]) * (to[1] - from[1]) * (to[2] - from[2]);
                            if !visit(self.air[index], voxels) {
                                return;
                            }
                        }
                        Some(block) => {
                            for z in from[2]..to[2] {
                                for y in from[1]..to[1] {
                                    for x in from[0]..to[0] {
                                        let local = ((((z & mask) << shift) | (y & mask)) << shift) | (x & mask);
                                        if !visit(self.block_cell(block, local), 1) {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn range(&self, bounds: &Aabb) -> Option<([usize; 3], [usize; 3])> {
        let (mut lo, mut hi) = ([0; 3], [0; 3]);
        for a in 0..3 {
            let low = ((bounds.min[a] - self.origin[a]) / self.voxel).floor();
            let high = ((bounds.max[a] - self.origin[a]) / self.voxel).floor();
            if high < 0.0 || low >= self.dims[a] as f32 {
                return None;
            }
            lo[a] = low.max(0.0) as usize;
            hi[a] = (high as usize + 1).min(self.dims[a]);
        }
        Some((lo, hi))
    }
}

/// Labels the 6-connected empty voxels of one block (its first `size`
/// voxels on each axis) from label `next` on; a sealed pocket smaller than
/// `min_cell_voxels` becomes solid. Returns the next free label.
fn label_block(
    block: &mut Block,
    b: usize,
    size: [usize; 3],
    mut next: u32,
    min_cell_voxels: usize,
    stack: &mut Vec<[usize; 3]>,
    members: &mut Vec<usize>,
) -> u32 {
    for z in 0..size[2] {
        for y in 0..size[1] {
            for x in 0..size[0] {
                let start = (z * b + y) * b + x;
                if block.solid[start] || block.cell[start] != NO_CELL {
                    continue;
                }
                block.cell[start] = next;
                stack.push([x, y, z]);
                members.clear();
                members.push(start);
                let mut sealed = true;
                while let Some(p) = stack.pop() {
                    for axis in 0..3 {
                        for step in [-1isize, 1] {
                            let q = p[axis] as isize + step;
                            if q < 0 || q >= size[axis] as isize {
                                sealed = false;
                                continue;
                            }
                            let mut n = p;
                            n[axis] = q as usize;
                            let local = (n[2] * b + n[1]) * b + n[0];
                            if !block.solid[local] && block.cell[local] == NO_CELL {
                                block.cell[local] = next;
                                stack.push(n);
                                members.push(local);
                            }
                        }
                    }
                }
                // A component reaching the block face may continue in the
                // next block, however small its part here.
                if sealed && members.len() < min_cell_voxels {
                    for &local in members.iter() {
                        block.solid[local] = true;
                        block.cell[local] = NO_CELL;
                    }
                    continue;
                }
                next += 1;
            }
        }
    }
    next
}

fn label_cells(grid: &mut Grid, min_cell_voxels: usize) -> u32 {
    let b = grid.block;
    let mut next = 0u32;
    let mut stack = Vec::new();
    let mut members = Vec::new();
    for bz in 0..grid.block_dims[2] {
        for by in 0..grid.block_dims[1] {
            for bx in 0..grid.block_dims[0] {
                let index = grid.block_index(bx, by, bz);
                let (lo, hi) = grid.block_range(bx, by, bz);
                let size = [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]];
                match grid.blocks[index].as_mut() {
                    None => {
                        grid.air[index] = next;
                        next += 1;
                    }
                    Some(block) => next = label_block(block, b, size, next, min_cell_voxels, &mut stack, &mut members),
                }
            }
        }
    }
    next
}

/// The cells a camera in each voxel may start its walk from, voxel `(z * dims[1] + y) * dims[0] + x`: an empty
/// voxel's own cell; for a solid voxel, the cells of its empty face neighbours (the camera can stand in the
/// open part of a surface voxel); for solid voxels away from empty space, any cell.
struct CameraCells {
    origin: Vec3,
    dims: [usize; 3],
    voxel: f32,
    rows: Vec<usize>,
    runs: Vec<CameraRun>,
    choices: Vec<u32>,
}

struct CameraRun {
    end: u32,
    start: u32,
}

/// How many voxels into solid space a camera still gets the nearest cell. A surface voxelized deeper than one
/// voxel, or whose open side lies across the tile face, would otherwise leave a camera standing in it with no
/// start cell, and the runtime would cull everything.
const SOLID_REACH: usize = 4;

/// For solid voxels 2..=`SOLID_REACH` face steps from a cell, the cell of the
/// nearest one (voxels one step away take their neighbours' cells directly),
/// as `(voxel, cell)` in voxel order; solid voxels lie only in touched blocks.
fn nearest_cells(grid: &Grid) -> Vec<(usize, u32)> {
    let dims = grid.dims;
    const UNSEEN: u8 = 0;
    const BESIDE: u8 = 1;
    const INHERITED: u8 = 2;
    let strides = [1, dims[0], dims[0] * dims[1]];
    let neighbours = move |i: usize| {
        let at = [i % dims[0], i / dims[0] % dims[1], i / strides[2]];
        (0..3).flat_map(move |a| {
            let low = (at[a] > 0).then(|| i - strides[a]);
            let high = (at[a] + 1 < dims[a]).then(|| i + strides[a]);
            low.into_iter().chain(high)
        })
    };
    // Whether a solid voxel borders open space is classified once: those
    // keep their neighbours' cells, so the search never enters them.
    let [nx, ny, nz] = dims;
    let mut count = 0;
    let offsets: Vec<_> = grid.blocks.iter().map(|block| {
        let offset = count;
        count += block.as_ref().map_or(0, |block| block.cell.len());
        offset
    }).collect();
    let mut state = vec![UNSEEN; count];
    let cell_at = |i: usize| grid.cell_at(i % nx, i / nx % ny, i / (nx * ny));
    let mut frontier: Vec<(usize, u32)> = Vec::new();
    let (shift, mask) = grid.shift_mask();
    let (mut touched, mut starts) = (Vec::new(), Vec::with_capacity(grid.block_dims[1] + 1));
    for z in 0..nz {
        if z & mask == 0 {
            touched.clear();
            starts.clear();
            for by in 0..grid.block_dims[1] {
                starts.push(touched.len());
                touched.extend((0..grid.block_dims[0]).filter(|&bx| grid.blocks[grid.block_index(bx, by, z >> shift)].is_some()).map(|bx| {
                    let x0 = bx * grid.block;
                    x0..(x0 + grid.block).min(nx)
                }));
            }
            starts.push(touched.len());
        }
        for y in 0..ny {
            let by = y >> shift;
            for x in touched[starts[by]..starts[by + 1]].iter().cloned().flatten() {
                let i = (z * ny + y) * nx + x;
                if grid.cell_at(x, y, z) == NO_CELL {
                    let beside = [
                        (x > 0).then(|| i - 1),
                        (x + 1 < nx).then(|| i + 1),
                        (y > 0).then(|| i - strides[1]),
                        (y + 1 < ny).then(|| i + strides[1]),
                        (z > 0).then(|| i - strides[2]),
                        (z + 1 < nz).then(|| i + strides[2]),
                    ];
                    if let Some(cell) = beside.into_iter().flatten().map(cell_at).find(|&c| c != NO_CELL) {
                        let (block, local) = grid.locate(x, y, z);
                        state[offsets[block] + local] = BESIDE;
                        frontier.push((i, cell));
                    }
                }
            }
        }
    }
    let mut inherited = Vec::new();
    let mut next = Vec::new();
    for _ in 1..SOLID_REACH {
        for &(i, cell) in &frontier {
            for n in neighbours(i) {
                let (block, local) = grid.locate(n % nx, n / nx % ny, n / (nx * ny));
                if cell_at(n) == NO_CELL && state[offsets[block] + local] == UNSEEN {
                    state[offsets[block] + local] = INHERITED;
                    next.push((n, cell));
                }
            }
        }
        inherited.extend_from_slice(&next);
        std::mem::swap(&mut frontier, &mut next);
        next.clear();
    }
    inherited.sort_unstable_by_key(|&(voxel, _)| voxel);
    inherited
}

impl CameraCells {
    // Code 255 represents multiple choices or the single cell 254 (including an inherited one).
    fn escaped_choices(grid: &Grid, at: [usize; 3]) -> u64 {
        if grid.cell_at(at[0], at[1], at[2]) != NO_CELL { return 255; }
        let mut selected = [0u8; 8];
        let mut n = 0;
        for axis in 0..3 {
            for q in [at[axis].checked_sub(1), (at[axis] + 1 < grid.dims[axis]).then_some(at[axis] + 1)].into_iter().flatten() {
                let mut p = at;
                p[axis] = q;
                let c = grid.cell_at(p[0], p[1], p[2]);
                if c != NO_CELL && !selected[..n].contains(&((c + 1) as u8)) {
                    selected[n] = (c + 1) as u8;
                    n += 1;
                }
            }
        }
        if n == 0 { 255 } else { u64::from_le_bytes(selected) }
    }

    fn from_gpu(grid: &Grid, touched_count: usize, ticket: std::sync::MutexGuard<'_, ()>) -> Result<Self, String> {
        const AIR: u32 = 1 << 31;
        let mut lookup = Vec::with_capacity(grid.blocks.len());
        let mut touched = Vec::with_capacity(touched_count);
        let mut cells = Vec::with_capacity(touched_count * 128);
        for (i, block) in grid.blocks.iter().enumerate() {
            if let Some(block) = block {
                lookup.push(touched.len() as u32);
                touched.push(i as u32);
                cells.extend(block.cell.as_chunks::<4>().0.iter().map(|v| u32::from_le_bytes(v.map(|c| (c as u8).wrapping_add(1)))));
            } else {
                if grid.air[i] == NO_CELL { return Err("unlabelled camera air block".into()); }
                lookup.push(AIR | grid.air[i]);
            }
        }
        let (lookup, words) = gpu::camera::runs(grid.dims.map(|v| v as u32), grid.block_dims.map(|v| v as u32), lookup, touched, cells)?;
        drop(ticket);
        let [nx, ny, nz] = grid.dims;
        let mut rows = Vec::with_capacity(ny * nz + 1);
        let mut runs: Vec<CameraRun> = Vec::new();
        let mut choices = Vec::new();
        for z in 0..nz {
            for y in 0..ny {
                rows.push(runs.len());
                let mut previous = u64::MAX;
                let mut x = 0;
                while x < nx {
                    let (block, local) = grid.locate(x, y, z);
                    let slot = lookup[block];
                    let base_x = x;
                    let end = ((x | 7) + 1).min(nx);
                    let (base, mut starts) = if slot & AIR != 0 { (0, 1) } else {
                        let base = slot as usize * gpu::camera::BLOCK_WORDS;
                        let mask = (words[base + 128 + local / 32] >> (local % 32)) & 255;
                        (base, mask & ((1 << (end - x)) - 1))
                    };
                    while starts != 0 {
                        let offset = starts.trailing_zeros() as usize;
                        starts &= starts - 1;
                        let mut packed = if slot & AIR != 0 {
                            u64::from((slot & !AIR) + 1)
                        } else {
                            let i = local + offset;
                            let code = (words[base + i / 4] >> (i % 4 * 8)) & 255;
                            if code == 255 { Self::escaped_choices(grid, [base_x + offset, y, z]) } else { u64::from(code) }
                        };
                        let run_end = end.min(base_x + starts.trailing_zeros() as usize) as u32;
                        if packed == previous {
                            runs.last_mut().unwrap().end = run_end;
                        } else {
                            previous = packed;
                            runs.push(CameraRun { end: run_end, start: choices.len() as u32 });
                            while packed != 0 {
                                choices.push((packed as u32 & 255) - 1);
                                packed >>= 8;
                            }
                        }
                    }
                    x = end;
                }
            }
        }
        rows.push(runs.len());
        Ok(Self { origin: grid.origin, dims: grid.dims, voxel: grid.voxel, rows, runs, choices })
    }

    fn for_leaf<'a>(grid: &Grid, count: u32, gpu_enabled: bool, work: &mut SplitWork, ticket: impl FnOnce() -> Option<std::sync::MutexGuard<'a, ()>>, distrusted: &std::sync::atomic::AtomicBool) -> Self {
        // One submission covers all touched blocks; small leaves cost less to build on the worker.
        const MIN_BLOCKS: usize = 64;
        if gpu_enabled && !distrusted.load(Ordering::Relaxed) && grid.block == 8 && count <= 255 && grid.blocks.len() >= MIN_BLOCKS {
            let touched = grid.blocks.iter().filter(|block| block.is_some()).count();
            if touched >= MIN_BLOCKS && gpu::camera::fits(grid.blocks.len(), touched) {
                // Competing leaves finish on their worker instead of waiting behind a readback.
                let Some(ticket) = ticket() else {
                    work.gpu_camera_busy_leaves += 1;
                    return Self::new(grid);
                };
                match Self::from_gpu(grid, touched, ticket) {
                    // Some GPUs return bytes naming no cell; the tree built from them indexes past the leaf's cells.
                    Ok(camera) => match camera.choices.iter().find(|&&cell| cell >= count) {
                        None => {
                            work.gpu_camera_leaves += 1;
                            work.gpu_camera_blocks += touched;
                            return camera;
                        }
                        Some(cell) => {
                            gpu::distrust(distrusted, &format!("camera cell {cell} of {count}"));
                            work.gpu_camera_failures += 1;
                        }
                    },
                    Err(error) => {
                        static REPORTED: std::sync::Once = std::sync::Once::new();
                        REPORTED.call_once(|| eprintln!("previs: GPU camera cells fell back to CPU: {error}"));
                        work.gpu_camera_failures += 1;
                    }
                }
            }
        }
        Self::new(grid)
    }

    fn new(grid: &Grid) -> Self {
        let [nx, ny, nz] = grid.dims;
        let (shift, mask) = grid.shift_mask();
        let index = |x: usize, y: usize, z: usize| (z * ny + y) * nx + x;
        let inherited = nearest_cells(grid);
        let mut inherited = inherited.iter().peekable();
        let mut rows = Vec::with_capacity(ny * nz + 1);
        let mut runs: Vec<CameraRun> = Vec::new();
        let mut choices = Vec::new();
        for z in 0..nz {
            for y in 0..ny {
                rows.push(runs.len());
                let row = (((z & mask) << shift) | (y & mask)) << shift;
                let mut x = 0;
                while x < nx {
                    let mut neighbours = [NO_CELL; 6];
                    let mut len = 0;
                    let block_index = grid.block_index(x >> shift, y >> shift, z >> shift);
                    let block_end = ((x | mask) + 1).min(nx);
                    let (cell, uniform_end) = match &grid.blocks[block_index] {
                        Some(block) => {
                            let local = row + (x & mask);
                            let cell = block.cell[local];
                            let end = if cell == NO_CELL { x + 1 } else {
                                x + 1 + block.cell[local + 1..local + block_end - x].iter().take_while(|&&next| next == cell).count()
                            };
                            (cell, end)
                        }
                        None => (grid.air[block_index], block_end),
                    };
                    let mut end = x + 1;
                    if cell != NO_CELL {
                        neighbours[0] = cell;
                        len = 1;
                        end = uniform_end;
                    } else {
                        for axis in 0..3 {
                            let at = [x, y, z];
                            for step in [at[axis].checked_sub(1), Some(at[axis] + 1).filter(|&q| q < grid.dims[axis])] {
                                let Some(q) = step else { continue };
                                let mut n = at;
                                n[axis] = q;
                                let neighbour = grid.cell_at(n[0], n[1], n[2]);
                                if neighbour != NO_CELL && !neighbours[..len].contains(&neighbour) {
                                    neighbours[len] = neighbour;
                                    len += 1;
                                }
                            }
                        }
                        if len == 0 {
                            let at = index(x, y, z);
                            while inherited.next_if(|&&(voxel, _)| voxel < at).is_some() {}
                            if let Some(&&(_, cell)) = inherited.peek().filter(|&&&(voxel, _)| voxel == at) {
                                neighbours[0] = cell;
                                len = 1;
                            }
                        }
                    }
                    if x > 0 {
                        let previous = runs.last_mut().unwrap();
                        let start = previous.start as usize;
                        if choices[start..] == neighbours[..len] {
                            previous.end = end as u32;
                            x = end;
                            continue;
                        }
                    }
                    runs.push(CameraRun { end: end as u32, start: choices.len() as u32 });
                    choices.extend_from_slice(&neighbours[..len]);
                    x = end;
                }
            }
        }
        rows.push(runs.len());
        CameraCells { origin: grid.origin, dims: grid.dims, voxel: grid.voxel, rows, runs, choices }
    }

    fn scan(&self, lo: [usize; 3], hi: [usize; 3], mut visit: impl FnMut(&[u32], usize) -> bool) {
        if lo[0] == hi[0] {
            return;
        }
        for z in lo[2]..hi[2] {
            for y in lo[1]..hi[1] {
                let row = z * self.dims[1] + y;
                let runs = &self.runs[self.rows[row]..self.rows[row + 1]];
                let first = runs.partition_point(|run| run.end as usize <= lo[0]);
                let mut left = lo[0];
                for index in self.rows[row] + first..self.rows[row + 1] {
                    let run = &self.runs[index];
                    let end = self.runs.get(index + 1).map_or(self.choices.len(), |next| next.start as usize);
                    let right = (run.end as usize).min(hi[0]);
                    if !visit(&self.choices[run.start as usize..end], right - left) {
                        return;
                    }
                    if right == hi[0] {
                        break;
                    }
                    left = right;
                }
            }
        }
    }

    /// Voxels without a cell on the tome's outer faces (`outer`: -x, +x, -y, +y, -z, +z) accept no cell, where
    /// `no_cell_at` says so, instead of a cell beside them (GPU and CPU builders alike).
    fn clear_no_cell(&mut self, grid: &Grid, outer: [bool; 6], no_cell_at: impl Fn([usize; 3]) -> bool) {
        if !outer.contains(&true) {
            return;
        }
        let [nx, ny, nz] = self.dims;
        let (old_runs, old_choices) = (std::mem::take(&mut self.runs), std::mem::take(&mut self.choices));
        let mut rows = Vec::with_capacity(self.rows.len());
        let none = [LEAF_NO_CELL];
        for z in 0..nz {
            for y in 0..ny {
                let row = z * ny + y;
                rows.push(self.runs.len());
                let whole = (outer[2] && y == 0) || (outer[3] && y + 1 == ny) || (outer[4] && z == 0) || (outer[5] && z + 1 == nz);
                let mut left = 0;
                for index in self.rows[row]..self.rows[row + 1] {
                    let run = &old_runs[index];
                    let end = old_runs.get(index + 1).map_or(old_choices.len(), |next| next.start as usize);
                    let choices = &old_choices[run.start as usize..end];
                    let right = run.end as usize;
                    let mut x = left;
                    while x < right {
                        let face = whole || (outer[0] && x == 0) || (outer[1] && x + 1 == nx);
                        let (stop, cleared) = if face {
                            (x + 1, grid.cell_at(x, y, z) == NO_CELL && no_cell_at([x, y, z]))
                        } else {
                            (if outer[1] && right == nx { right.min(nx - 1).max(x + 1) } else { right }, false)
                        };
                        let pick: &[u32] = if cleared { &none } else { choices };
                        let merge = self.runs.len() > rows[rows.len() - 1] && {
                            let last = self.runs.last().unwrap();
                            self.choices[last.start as usize..] == *pick
                        };
                        if merge {
                            self.runs.last_mut().unwrap().end = stop as u32;
                        } else {
                            self.runs.push(CameraRun { end: stop as u32, start: self.choices.len() as u32 });
                            self.choices.extend_from_slice(pick);
                        }
                        x = stop;
                    }
                    left = right;
                }
            }
        }
        rows.push(self.runs.len());
        self.rows = rows;
    }
}

/// Splits `[lo, hi)` at box midpoints (which the tome stores implicitly) until every leaf has a cell all its
/// voxels accept; a leaf whose voxels accept any cell is empty. Boxes no wider than `min_leaf` take the cell
/// most of their voxels accept.
fn build_tree(grid: &CameraCells, lo: Vec3, hi: Vec3, min_leaf: f32) -> KdNode {
    let range = |a: usize| {
        let start = ((lo[a] - grid.origin[a]) / grid.voxel).floor().max(0.0) as usize;
        let end = ((hi[a] - grid.origin[a]) / grid.voxel).ceil().min(grid.dims[a] as f32) as usize;
        let start = start.min(grid.dims[a] - 1);
        (start, end.max(start + 1).min(grid.dims[a]))
    };
    let [(x0, x1), (y0, y1), (z0, z1)] = [range(0), range(1), range(2)];
    let (from, to) = ([x0, y0, z0], [x1, y1, z1]);
    let mut common = [NO_CELL; 6];
    let mut common_len = None;
    grid.scan(from, to, |choices, _| {
        if choices.is_empty() {
            return true;
        }
        let len = match common_len {
            None => {
                common[..choices.len()].copy_from_slice(choices);
                choices.len()
            }
            Some(len) => {
                let mut retained = 0;
                for index in 0..len {
                    if choices.contains(&common[index]) {
                        common[retained] = common[index];
                        retained += 1;
                    }
                }
                retained
            }
        };
        common_len = Some(len);
        len != 0
    });
    let mixed = common_len == Some(0);
    let first = common_len.filter(|&len| len != 0).map(|_| common[0]).filter(|&cell| cell != LEAF_NO_CELL);
    let extent = |a: usize| hi[a] - lo[a];
    let axis = (0..3).max_by(|&a, &b| extent(a).total_cmp(&extent(b)).then(b.cmp(&a))).unwrap();
    if !mixed {
        return KdNode::Leaf { cell: first };
    }
    if extent(axis) <= min_leaf {
        let mut votes: FxHashMap<u32, usize> = FxHashMap::default();
        grid.scan(from, to, |choices, voxels| {
            for &cell in choices {
                *votes.entry(cell).or_default() += voxels;
            }
            true
        });
        let majority = votes.into_iter().max_by_key(|&(cell, n)| (n, std::cmp::Reverse(cell))).map(|(c, _)| c);
        return KdNode::Leaf { cell: majority.filter(|&cell| cell != LEAF_NO_CELL) };
    }
    let value = (lo[axis] + hi[axis]) * 0.5;
    let (mut low_hi, mut high_lo) = (hi, lo);
    low_hi[axis] = value;
    high_lo[axis] = value;
    KdNode::Split {
        axis: axis as u8,
        value,
        low: Box::new(build_tree(grid, lo, low_hi, min_leaf)),
        high: Box::new(build_tree(grid, high_lo, hi, min_leaf)),
    }
}

pub fn scene_volume(volumes: &[[f32; 12]]) -> Option<Aabb> {
    let mut volumes = volumes.iter();
    let first = volumes.next()?;
    let mut bounds = Aabb { min: [first[0], first[1], first[2]], max: [first[3], first[4], first[5]] };
    for v in volumes {
        for a in 0..3 {
            bounds.min[a] = bounds.min[a].min(v[a]);
            bounds.max[a] = bounds.max[a].max(v[a + 3]);
        }
    }
    Some(bounds)
}

/// Grows the planner's Z range (whose top is fixed at 8192) to cover all
/// scene geometry (`z_range`) on the 128 grid; X/Y stay on the cell grid.
fn covering_volume(mut volume: Aabb, z_range: [f32; 2]) -> Aabb {
    volume.min[2] = volume.min[2].min(z_range[0]);
    volume.max[2] = volume.max[2].max(z_range[1]);
    volume.min[2] = (volume.min[2] / 128.0).floor() * 128.0;
    volume.max[2] = (volume.max[2] / 128.0).ceil() * 128.0;
    volume
}

/// Snaps `volume` outward to the world tile grid, as CK's tome bounds are, so every tile spans a power of two
/// of voxels (see [`split_plane`]).
fn tile_aligned(volume: Aabb, tile: f32) -> Aabb {
    Aabb { min: volume.min.map(|v| (v / tile).floor() * tile), max: volume.max.map(|v| (v / tile).ceil() * tile) }
}

fn cell_voxel_boxes(grid: &Grid, cells: u32) -> Vec<([usize; 3], [usize; 3])> {
    let mut boxes = vec![([usize::MAX; 3], [0; 3]); cells as usize];
    let mut grow = |cell: u32, lo: [usize; 3], hi: [usize; 3]| {
        let target = &mut boxes[cell as usize];
        for a in 0..3 {
            target.0[a] = target.0[a].min(lo[a]);
            target.1[a] = target.1[a].max(hi[a]);
        }
    };
    for bz in 0..grid.block_dims[2] {
        for by in 0..grid.block_dims[1] {
            for bx in 0..grid.block_dims[0] {
                let index = grid.block_index(bx, by, bz);
                let (lo, hi) = grid.block_range(bx, by, bz);
                let Some(block) = &grid.blocks[index] else {
                    grow(grid.air[index], lo, hi);
                    continue;
                };
                for z in lo[2]..hi[2] {
                    for y in lo[1]..hi[1] {
                        let row = ((z - lo[2]) * grid.block + y - lo[1]) * grid.block;
                        let mut x = lo[0];
                        while x < hi[0] {
                            let local = row + x - lo[0];
                            let cell = grid.block_cell(block, local);
                            let start = x;
                            x += 1;
                            while x < hi[0] && grid.block_cell(block, row + x - lo[0]) == cell {
                                x += 1;
                            }
                            if cell != NO_CELL {
                                grow(cell, [start, y, z], [x, y + 1, z + 1]);
                            }
                        }
                    }
                }
            }
        }
    }
    boxes
}

fn cell_bounds(grid: &Grid, cells: u32, tile: &Aabb) -> Vec<Aabb> {
    cell_voxel_boxes(grid, cells)
        .into_iter()
        .map(|(lo, hi)| Aabb {
            min: std::array::from_fn(|a| grid.origin[a] + lo[a] as f32 * grid.voxel),
            max: std::array::from_fn(|a| (grid.origin[a] + hi[a] as f32 * grid.voxel).min(tile.max[a])),
        })
        .collect()
}

fn face_voxel(axis: usize, layer: usize, u: usize, v: usize) -> [usize; 3] {
    match axis {
        0 => [layer, u, v],
        1 => [u, layer, v],
        _ => [u, v, layer],
    }
}

fn other_axes(axis: usize) -> [usize; 2] {
    match axis {
        0 => [1, 2],
        1 => [0, 2],
        _ => [0, 1],
    }
}

/// The cell ids on each boundary face of a voxel tile (indexed `face = axis * 2 + side`,
/// `v * dims[u axis] + u`): all a finished tile needs to link to its neighbours.
struct Faces {
    origin: Vec3,
    dims: [usize; 3],
    voxel: f32,
    cells: [Vec<u32>; 6],
}

/// A finished leaf tile. Its voxel grid is dropped as soon as the tile is
/// built, so a solve never holds more than the tiles being built.
struct Leaf {
    tile: Tile,
    faces: Option<Faces>,
    objects: Vec<(u32, Vec<u32>)>,
}

/// Marks in-tile portal targets until the tile's final index is known.
const THIS_TILE: u32 = u32::MAX;

const EPSILON: f32 = 1e-3;

struct Split<'a> {
    occupancy: &'a Occupancy,
    volume: Aabb,
    params: &'a SolveParams,
    work: Mutex<SplitWork>,
}

#[derive(Debug, Default, Serialize)]
pub struct SplitWork {
    pub count_blocks_seconds: f64,
    pub counted_blocks: usize,
    pub grid_seconds: f64,
    pub merge_seconds: f64,
    /// Parts of `merge_seconds`: an input tile's block graph and the optimizer on it, a seam's graph and
    /// the pairing across it, the joined grid, relabelling either, and resolving a closed tile's labels.
    pub tile_graph_seconds: f64,
    pub tile_optimize_seconds: f64,
    pub seam_graph_seconds: f64,
    pub seam_pairing_seconds: f64,
    pub join_grids_seconds: f64,
    pub relabel_seconds: f64,
    pub resolve_seconds: f64,
    pub input_tiles: usize,
    pub gpu_tile_faces: TileFaceWork,
    pub block_cells: usize,
    pub input_cells: usize,
    pub seams: usize,
    pub seam_merged: usize,
    pub leaf_bounds_seconds: f64,
    pub leaf_portals_seconds: f64,
    pub leaf_objects_seconds: f64,
    pub camera_cells_seconds: f64,
    pub gpu_camera_leaves: usize,
    pub gpu_camera_blocks: usize,
    pub gpu_camera_busy_leaves: usize,
    pub gpu_camera_failures: usize,
    pub camera_tree_seconds: f64,
}

impl SplitWork {
    fn busy_seconds(&self) -> f64 {
        self.count_blocks_seconds
            + self.grid_seconds
            + self.merge_seconds
            + self.leaf_bounds_seconds
            + self.leaf_portals_seconds
            + self.leaf_objects_seconds
            + self.camera_cells_seconds
            + self.camera_tree_seconds
    }
}

fn add_elapsed(nanos: &AtomicU64, started: Instant) {
    nanos.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

/// Seconds a phase's worker threads spent on it. A thread waiting for its
/// parallel jobs runs other clusters' jobs meanwhile, so wall time around
/// `par_iter` or `join` would count those too.
#[derive(Debug, Default, Serialize)]
pub struct SolveTiming {
    pub split_seconds: f64,
    pub assign_seconds: f64,
    pub portals_seconds: f64,
    pub collapse_seconds: f64,
    pub finish_seconds: f64,
    pub objects: usize,
    pub occupied_blocks: usize,
    pub tiles: usize,
    pub cells_before_collapse: usize,
    pub cells_after_collapse: usize,
    pub split_work: SplitWork,
}

impl Split<'_> {
    fn leaf(&self, leaf: Leaf) -> (KdNode, Vec<Leaf>) {
        (KdNode::Leaf { cell: Some(0) }, vec![leaf])
    }

    fn block_edge(&self) -> f32 {
        self.params.block_size
    }
}

fn empty_leaf(bounds: Aabb, objects: &[Object], params: &SolveParams) -> Leaf {
    Leaf {
        tile: Tile {
            bounds,
            tree: KdNode::Leaf { cell: Some(0) },
            cells: vec![Cell { bounds, portals: Vec::new(), gates: Vec::new(), objects: Vec::new() }],
        },
        faces: None,
        objects: objects
            .iter()
            .enumerate()
            .filter(|(_, o)| {
                bounds.overlaps(&o.bounds.grown(params.list_margin))
                    && o.surface.as_deref().is_none_or(|surface| surface_reaches(surface, &bounds, params.voxel_size))
            })
            .map(|(i, _)| (i as u32, vec![0]))
            .collect(),
    }
}

fn voxel_leaf(bounds: Aabb, volume: &Aabb, grid: Grid, count: u32, objects: &[Object], params: &SolveParams, gpu_enabled: bool, work: &mut SplitWork) -> Leaf {
    let started = Instant::now();
    let grid = &grid;
    let mut cells: Vec<Cell> = cell_bounds(grid, count, &bounds)
        .into_iter()
        .map(|bounds| Cell { bounds, portals: Vec::new(), gates: Vec::new(), objects: Vec::new() })
        .collect();
    work.leaf_bounds_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    for (cell, gate) in gate_portals(grid, &bounds) {
        cells[cell as usize].gates.push(gate);
    }
    let gate_voxels: rustc_hash::FxHashSet<[usize; 3]> = grid.gate_voxels.iter().map(|&(at, _)| at).collect();
    for (axis, plane, low, high, quad) in block_portals(grid, &bounds) {
        let extent = [[quad[0], quad[1]], [quad[2], quad[3]]];
        cells[low as usize].portals.push(Portal {
            face: (axis * 2 + 1) as u8,
            plane,
            extent,
            target: PortalTarget::Tile { tile: THIS_TILE, cell: high },
        });
        cells[high as usize].portals.push(Portal {
            face: (axis * 2) as u8,
            plane,
            extent,
            target: PortalTarget::Tile { tile: THIS_TILE, cell: low },
        });
    }
    let faces = Faces {
        origin: grid.origin,
        dims: grid.dims,
        voxel: grid.voxel,
        cells: std::array::from_fn(|face| {
            let (axis, side) = (face / 2, face % 2);
            let [ua, va] = other_axes(axis);
            let layer = if side == 1 { grid.dims[axis] - 1 } else { 0 };
            let inward = if side == 1 { layer.checked_sub(1) } else { Some(1).filter(|&l| l < grid.dims[axis]) };
            let mut out = Vec::with_capacity(grid.dims[ua] * grid.dims[va]);
            for v in 0..grid.dims[va] {
                for u in 0..grid.dims[ua] {
                    let [x, y, z] = face_voxel(axis, layer, u, v);
                    let mut cell = grid.cell_at(x, y, z);
                    // Gate portals only join cells of one tile, so a door on the
                    // tile face would close its doorway for good: leave it open.
                    if let Some(inward) = inward.filter(|_| cell == NO_CELL && gate_voxels.contains(&[x, y, z])) {
                        let [x, y, z] = face_voxel(axis, inward, u, v);
                        cell = grid.cell_at(x, y, z);
                    }
                    out.push(cell);
                }
            }
            out
        }),
    };
    work.leaf_portals_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    let touched = object_cells(grid, count, &bounds, objects, params);
    work.leaf_objects_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    // The tome's matching trees are this tree sliced on its faces, and neighbouring tomes join cells through
    // them: a voxel there with no cell must not lend its face area to the cell beside it. Doorways keep the
    // inward cell, as the outside portals do.
    let outer: [bool; 6] = std::array::from_fn(|face| {
        let axis = face / 2;
        if face % 2 == 1 { bounds.max[axis] >= volume.max[axis] - EPSILON } else { bounds.min[axis] <= volume.min[axis] + EPSILON }
    });
    let on_outer_face = |at: [usize; 3]| {
        (0..3).any(|a| (outer[a * 2] && at[a] == 0) || (outer[a * 2 + 1] && at[a] + 1 == grid.dims[a])) && !gate_voxels.contains(&at)
    };
    let mut camera_cells = CameraCells::for_leaf(grid, count, gpu_enabled, work, gpu::camera::ticket, &gpu::DISTRUSTED);
    camera_cells.clear_no_cell(grid, outer, on_outer_face);
    work.camera_cells_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    let tree = build_tree(&camera_cells, bounds.min, bounds.max, params.min_tree_leaf);
    work.camera_tree_seconds = started.elapsed().as_secs_f64();
    Leaf {
        tile: Tile { bounds, tree, cells },
        faces: Some(faces),
        objects: touched,
    }
}

fn surface_reaches(surface: &[[i32; 3]], bounds: &Aabb, voxel: f32) -> bool {
    let lo: [i32; 3] = std::array::from_fn(|a| (bounds.min[a] / voxel).floor() as i32 - 1);
    let hi: [i32; 3] = std::array::from_fn(|a| (bounds.max[a] / voxel).ceil() as i32);
    surface_within(surface, lo, hi).next().is_some()
}

/// The voxels of a sorted `surface` in the box `lo..=hi`. A large object's surface reaches over many tiles, and
/// each wants only its own part.
fn surface_within(surface: &[[i32; 3]], lo: [i32; 3], hi: [i32; 3]) -> impl Iterator<Item = &[i32; 3]> {
    let first = surface.partition_point(|v| v[0] < lo[0]);
    let mut rest = &surface[first..];
    std::iter::from_fn(move || {
        loop {
            let v = rest.first().filter(|v| v[0] <= hi[0])?;
            let next = if v[1] < lo[1] || v[1] == lo[1] && v[2] < lo[2] {
                [v[0], lo[1], lo[2]]
            } else if v[1] > hi[1] {
                [v[0] + 1, lo[1], lo[2]]
            } else if v[2] < lo[2] {
                [v[0], v[1], lo[2]]
            } else if v[2] > hi[2] {
                [v[0], v[1] + 1, lo[2]]
            } else {
                rest = &rest[1..];
                return Some(v);
            };
            rest = &rest[rest.partition_point(|v| *v < next)..];
        }
    })
}

/// The cells each object is listed in, `(object index, cells)` in object
/// order: those of its surface voxels and the voxels next to them, or for a
/// box-only target those with a voxel within `list_margin` of its bounds.
fn object_cells(grid: &Grid, count: u32, bounds: &Aabb, objects: &[Object], params: &SolveParams) -> Vec<(u32, Vec<u32>)> {
    let mut touched = Vec::new();
    let mut seen = vec![false; count as usize];
    let mut hit = Vec::new();
    let base: [i32; 3] = std::array::from_fn(|a| (grid.origin[a] / grid.voxel).round() as i32);
    debug_assert!((0..3).all(|a| base[a] as f32 * grid.voxel == grid.origin[a]), "the grid is off the voxel lattice");
    for (index, object) in objects.iter().enumerate() {
        let reach = object.bounds.grown(params.list_margin);
        let Some((lo, hi)) = bounds.overlaps(&reach).then(|| grid.range(&reach)).flatten() else { continue };
        let mut visit = |cell: u32, hit: &mut Vec<u32>| {
            if cell != NO_CELL && !std::mem::replace(&mut seen[cell as usize], true) {
                hit.push(cell);
            }
        };
        match object.surface.as_deref() {
            Some(surface) => {
                let past: [i32; 3] = std::array::from_fn(|a| base[a] + grid.dims[a] as i32);
                for at in surface_within(surface, base.map(|b| b - 1), past) {
                    if hit.len() == count as usize {
                        break;
                    }
                    let local: [i32; 3] = std::array::from_fn(|a| at[a] - base[a]);
                    for d in 0..27 {
                        let n = [local[0] + d % 3 - 1, local[1] + d / 3 % 3 - 1, local[2] + d / 9 - 1];
                        if (0..3).all(|a| n[a] >= 0 && (n[a] as usize) < grid.dims[a]) {
                            visit(grid.cell_at(n[0] as usize, n[1] as usize, n[2] as usize), &mut hit);
                        }
                    }
                }
            }
            None => grid.scan(lo, hi, |cell, _| {
                visit(cell, &mut hit);
                true
            }),
        }
        for &cell in &hit {
            seen[cell as usize] = false;
        }
        if !hit.is_empty() {
            hit.sort_unstable();
            touched.push((index as u32, std::mem::take(&mut hit)));
        }
    }
    touched
}

/// Gate portals between the cells at both ends of a straight run of one door's voxels. Each portal's box holds
/// the runs joining its two cells (clipped to the tile). Returned as `(from, portal)`, in both directions.
fn gate_portals(grid: &Grid, tile: &Aabb) -> Vec<(u32, GatePortal)> {
    let mut gate_of: FxHashMap<[usize; 3], u32> = FxHashMap::default();
    for &(at, gate) in &grid.gate_voxels {
        gate_of.entry(at).or_insert(gate);
    }
    let mut runs = std::collections::BTreeMap::new();
    for &(start, gate) in &grid.gate_voxels {
        if gate_of[&start] != gate {
            continue;
        }
        for axis in 0..3 {
            let offset = |at: [usize; 3], by: isize| {
                let q = at[axis].checked_add_signed(by).filter(|&q| q < grid.dims[axis])?;
                let mut n = at;
                n[axis] = q;
                Some(n)
            };
            let before = offset(start, -1);
            if before.is_some_and(|b| gate_of.get(&b) == Some(&gate)) {
                continue;
            }
            let mut end = start;
            while let Some(next) = offset(end, 1).filter(|n| gate_of.get(n) == Some(&gate)) {
                end = next;
            }
            let (Some(before), Some(after)) = (before, offset(end, 1)) else { continue };
            let (a, b) = (grid.cell_at(before[0], before[1], before[2]), grid.cell_at(after[0], after[1], after[2]));
            if a == NO_CELL || b == NO_CELL || a == b {
                continue;
            }
            let hi = end.map(|v| v + 1);
            let (lo, top) = runs.entry((gate, a.min(b), a.max(b))).or_insert((start, hi));
            for k in 0..3 {
                lo[k] = lo[k].min(start[k]);
                top[k] = top[k].max(hi[k]);
            }
        }
    }
    let mut out = Vec::with_capacity(runs.len() * 2);
    for ((gate, a, b), (lo, hi)) in runs {
        let bounds = Aabb {
            min: std::array::from_fn(|k| grid.origin[k] + lo[k] as f32 * grid.voxel),
            max: std::array::from_fn(|k| (grid.origin[k] + hi[k] as f32 * grid.voxel).min(tile.max[k])),
        };
        out.push((a, GatePortal { gate, cell: b, bounds }));
        out.push((b, GatePortal { gate, cell: a, bounds }));
    }
    out
}

fn block_at(corner: &Vec3, edge: f32) -> [i32; 3] {
    corner.map(|v| (v / edge).round() as i32)
}

/// Splits `bounds` at tile-grid lines until each box holds no solid voxel or is small enough for [`region`]
/// (or is one tile wide). Every split plane is a block plane, so each touched block goes to exactly one side.
fn split_tiles(bounds: Aabb, blocks: Vec<[i32; 3]>, depth: u32, split: &Split) -> (KdNode, Vec<Leaf>) {
    let params = split.params;
    if blocks.is_empty() {
        return split.leaf(empty_leaf(bounds, &split.occupancy.objects, params));
    }
    let extent = |a: usize| bounds.max[a] - bounds.min[a];
    let longest = (0..3).max_by(|&a, &b| extent(a).total_cmp(&extent(b))).unwrap();
    let splittable = extent(longest) > params.tile_size + EPSILON;
    // Cutting a margin off need not lower the levels its rest takes, so far-spread geometry in a huge box could nest
    // margins past the slot path's depth.
    let margin = (splittable && depth + 1 + split_levels(&bounds, params.tile_size) <= MAX_TILE_DEPTH)
        .then(|| empty_margin(&bounds, &blocks, split))
        .flatten();
    if margin.is_none() && (!splittable || extent(longest) <= params.max_voxel_tile + EPSILON) {
        return region(bounds, &blocks, split);
    }
    let (axis, plane) = margin.unwrap_or_else(|| (longest, split_plane(&bounds, longest, params.tile_size)));
    let (mut low, mut high) = (bounds, bounds);
    low.max[axis] = plane;
    high.min[axis] = plane;
    let cut = (plane / split.block_edge()).round() as i32;
    let (low_blocks, high_blocks): (Vec<[i32; 3]>, Vec<[i32; 3]>) = blocks.into_iter().partition(|b| b[axis] < cut);
    let ((low_tree, mut leaves), (mut high_tree, high)) =
        rayon::join(|| split_tiles(low, low_blocks, depth + 1, split), || split_tiles(high, high_blocks, depth + 1, split));
    offset_leaves(&mut high_tree, leaves.len() as u32);
    leaves.extend(high);
    let tree = KdNode::Split { axis: axis as u8, value: plane, low: Box::new(low_tree), high: Box::new(high_tree) };
    (tree, leaves)
}

/// The tile-grid plane that cuts the largest slab without a solid voxel off `bounds`, so empty air (mostly
/// above terrain) becomes one empty tile.
fn empty_margin(bounds: &Aabb, blocks: &[[i32; 3]], split: &Split) -> Option<(usize, f32)> {
    let edge = split.block_edge();
    let mut used = Aabb { min: bounds.max, max: bounds.min };
    for block in blocks {
        for a in 0..3 {
            used.min[a] = used.min[a].min(block[a] as f32 * edge);
            used.max[a] = used.max[a].max((block[a] + 1) as f32 * edge);
        }
    }
    let (volume, size) = (&split.volume, split.params.tile_size);
    let mut best: Option<(f32, usize, f32)> = None;
    for a in 0..3 {
        let low = volume.min[a] + ((used.min[a] - volume.min[a]) / size).floor() * size;
        let high = volume.min[a] + ((used.max[a] - volume.min[a]) / size).ceil() * size;
        for (plane, removed) in [(low, low - bounds.min[a]), (high, bounds.max[a] - high)] {
            let inside = plane > bounds.min[a] + EPSILON && plane < bounds.max[a] - EPSILON;
            if inside && removed > EPSILON && best.is_none_or(|(most, _, _)| removed > most) {
                best = Some((removed, a, plane));
            }
        }
    }
    best.map(|(_, axis, plane)| (axis, plane))
}

/// The tile-grid plane on `axis` that leaves a power-of-two number of tiles below it: half of them when the
/// count already is one, else the largest power of two under it. A tile tree splits only at box midpoints, so
/// a cell wall lands on its voxel plane only in a tile spanning a power of two of voxels; elsewhere the tree
/// places it up to half a leaf off and the runtime starts its portal walk from the wrong cell.
fn split_plane(bounds: &Aabb, axis: usize, size: f32) -> f32 {
    let tiles = ((bounds.max[axis] - bounds.min[axis]) / size - EPSILON).ceil() as u32;
    let below = if tiles.is_power_of_two() { tiles / 2 } else { 1 << tiles.ilog2() };
    bounds.min[axis] + below as f32 * size
}

/// The most levels [`split_plane`] takes to cut `bounds` down to single tiles.
fn split_levels(bounds: &Aabb, size: f32) -> u32 {
    (0..3)
        .map(|a| (((bounds.max[a] - bounds.min[a]) / size - EPSILON).ceil() as u32).next_power_of_two().ilog2())
        .sum()
}

fn spans_power_of_two_voxels(extent: f32, voxel: f32) -> bool {
    ((extent / voxel).round() as u32).is_power_of_two()
}

struct Region {
    dims: [usize; 3],
    count: Vec<u32>,
    solid: Vec<bool>,
    labels: Option<RegionLabels>,
}

const MAX_RETAINED_LABEL_BYTES: usize = 1024 * 1024 * 1024;
static RETAINED_LABEL_BYTES: AtomicUsize = AtomicUsize::new(0);

struct RegionFaces {
    index: Vec<u32>,
    words: Vec<gpu::FaceWords>,
}

impl RegionFaces {
    fn bytes(volume: usize, touched: usize) -> usize {
        volume * std::mem::size_of::<u32>() + touched * std::mem::size_of::<gpu::FaceWords>()
    }
}

struct RegionLabels {
    faces: Option<RegionFaces>,
    blocks: Vec<Option<Block>>,
    bytes: usize,
    budget: &'static AtomicUsize,
}

impl RegionLabels {
    fn new(volume: usize, touched: usize, block: usize, faces: bool) -> Option<Self> {
        if faces && let Some(labels) = Self::reserve(volume, touched, block, true, &RETAINED_LABEL_BYTES, MAX_RETAINED_LABEL_BYTES) {
            return Some(labels);
        }
        Self::reserve(volume, touched, block, false, &RETAINED_LABEL_BYTES, MAX_RETAINED_LABEL_BYTES)
    }

    fn reserve(volume: usize, touched: usize, block: usize, faces: bool, budget: &'static AtomicUsize, limit: usize) -> Option<Self> {
        let label_bytes = volume * std::mem::size_of::<Option<Block>>()
            + touched * block.pow(3) * (std::mem::size_of::<bool>() + std::mem::size_of::<u32>());
        let bytes = label_bytes + if faces { RegionFaces::bytes(volume, touched) } else { 0 };
        // Nested Rayon work can suspend more regions than there are workers.
        budget.try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(bytes).filter(|&sum| sum <= limit)
        }).ok()?;
        let faces = faces.then(|| RegionFaces { index: vec![0; volume], words: Vec::with_capacity(touched) });
        Some(Self { faces, blocks: vec![None; volume], bytes, budget })
    }
}

impl Drop for RegionLabels {
    fn drop(&mut self) {
        drop(self.faces.take());
        drop(std::mem::take(&mut self.blocks));
        self.budget.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

fn region(bounds: Aabb, blocks: &[[i32; 3]], split: &Split) -> (KdNode, Vec<Leaf>) {
    let started = Instant::now();
    let edge = split.block_edge();
    let origin = block_at(&bounds.min, edge);
    let dims: [usize; 3] = std::array::from_fn(|a| ((bounds.max[a] - bounds.min[a]) / edge).round() as usize);
    let index = |b: &[i32; 3]| {
        let at: [usize; 3] = std::array::from_fn(|a| (b[a] - origin[a]) as usize);
        (at[2] * dims[1] + at[1]) * dims[0] + at[0]
    };
    let volume = dims[0] * dims[1] * dims[2];
    let mut labels = RegionLabels::new(volume, blocks.len(), split.occupancy.block, split.occupancy.gpu.is_some() && split.occupancy.block == 8);
    let retain = labels.is_some();
    let busy_nanos = AtomicU64::new(0);
    let labelling = Instant::now();
    let faces = labels.as_mut().and_then(|l| l.faces.as_mut()).map(|f| &mut f.words);
    let counted: Vec<(usize, u32, Option<Block>)> = split
        .occupancy
        .blocks_cells(blocks, split.params.min_cell_voxels, faces, &busy_nanos)
        .into_iter()
        .zip(blocks)
        .map(|((block, count), b)| (index(b), count, retain.then_some(block)))
        .collect();
    let labelling_seconds = labelling.elapsed().as_secs_f64();
    let mut region = Region { dims, count: vec![1; volume], solid: vec![false; volume], labels: None };
    if let Some(labels) = &mut labels && labels.faces.as_ref().is_some_and(|f| f.words.is_empty()) {
        labels.faces = None;
        let released = RegionFaces::bytes(volume, blocks.len());
        labels.bytes -= released;
        labels.budget.fetch_sub(released, Ordering::Relaxed);
    }
    for (index, (at, count, block)) in counted.into_iter().enumerate() {
        region.count[at] = count;
        region.solid[at] = true;
        if let Some(labels) = &mut labels {
            labels.blocks[at] = block;
            if let Some(faces) = &mut labels.faces { faces.index[at] = index as u32; }
        }
    }
    region.labels = labels;
    {
        let mut work = split.work.lock().unwrap();
        work.count_blocks_seconds += started.elapsed().as_secs_f64() - labelling_seconds + busy_nanos.load(Ordering::Relaxed) as f64 / 1e9;
        work.counted_blocks += blocks.len();
    }
    close(split_region(&region, [0; 3], dims, bounds, split), split)
}

struct Pending {
    bounds: Aabb,
    grid: Grid,
    count: u32,
    graph: Vec<Node>,
}

enum Part {
    Open(Pending),
    Closed(KdNode, Vec<Leaf>),
}

/// Splits the block range `[lo, hi)` of a region (world box `bounds`) down
/// to 512 input tiles and joins them back bottom-up, as CK's collapse does
/// (HOW_PREVIS_WORKS.md, 10.1): two sibling tiles join while their cells
/// total fewer than the budget, then pair cells across the seam.
fn split_region(region: &Region, lo: [usize; 3], hi: [usize; 3], bounds: Aabb, split: &Split) -> Part {
    let params = split.params;
    let extent = |a: usize| bounds.max[a] - bounds.min[a];
    let longest = (0..3).max_by(|&a, &b| extent(a).total_cmp(&extent(b))).unwrap();
    let solid = (lo[2]..hi[2]).any(|z| {
        (lo[1]..hi[1]).any(|y| (lo[0]..hi[0]).any(|x| region.solid[(z * region.dims[1] + y) * region.dims[0] + x]))
    });
    if !solid {
        return Part::Open(empty_tile(bounds, params));
    }
    if extent(longest) <= params.tile_size + EPSILON {
        return Part::Open(input_tile(region, lo, bounds, split));
    }
    // A voxel tile must span a power of two of voxels on every axis.
    let uneven = (0..3)
        .filter(|&a| extent(a) > params.tile_size + EPSILON && !spans_power_of_two_voxels(extent(a), params.voxel_size))
        .max_by(|&a, &b| extent(a).total_cmp(&extent(b)));
    let axis = uneven.unwrap_or(longest);
    let plane = split_plane(&bounds, axis, params.tile_size);
    let cut = lo[axis] + ((plane - bounds.min[axis]) / split.block_edge()).round() as usize;
    let (mut low, mut high) = (bounds, bounds);
    low.max[axis] = plane;
    high.min[axis] = plane;
    let (mut low_hi, mut high_lo) = (hi, lo);
    low_hi[axis] = cut;
    high_lo[axis] = cut;
    let parts = rayon::join(|| split_region(region, lo, low_hi, low, split), || split_region(region, high_lo, hi, high, split));
    match parts {
        (Part::Open(a), Part::Open(b)) if uneven.is_none() && a.count + b.count < params.max_tile_cells => {
            Part::Open(join(a, b, axis, split))
        }
        (low_part, high_part) => {
            let (low_tree, mut tiles) = close(low_part, split);
            let (mut high_tree, high_tiles) = close(high_part, split);
            offset_leaves(&mut high_tree, tiles.len() as u32);
            tiles.extend(high_tiles);
            Part::Closed(KdNode::Split { axis: axis as u8, value: plane, low: Box::new(low_tree), high: Box::new(high_tree) }, tiles)
        }
    }
}

fn close(part: Part, split: &Split) -> (KdNode, Vec<Leaf>) {
    let tile = match part {
        Part::Closed(tree, leaves) => return (tree, leaves),
        Part::Open(tile) => tile,
    };
    let objects = &split.occupancy.objects;
    if tile.count == 1 && tile.grid.blocks.iter().all(Option::is_none) {
        return split.leaf(empty_leaf(tile.bounds, objects, split.params));
    }
    let started = Instant::now();
    let mut grid = tile.grid;
    grid.resolve();
    let resolve_seconds = started.elapsed().as_secs_f64();
    let mut work = SplitWork::default();
    let leaf = voxel_leaf(tile.bounds, &split.volume, grid, tile.count, objects, split.params, split.occupancy.gpu.is_some(), &mut work);
    let mut total = split.work.lock().unwrap();
    total.merge_seconds += resolve_seconds;
    total.resolve_seconds += resolve_seconds;
    total.leaf_bounds_seconds += work.leaf_bounds_seconds;
    total.leaf_portals_seconds += work.leaf_portals_seconds;
    total.leaf_objects_seconds += work.leaf_objects_seconds;
    total.camera_cells_seconds += work.camera_cells_seconds;
    total.gpu_camera_leaves += work.gpu_camera_leaves;
    total.gpu_camera_blocks += work.gpu_camera_blocks;
    total.gpu_camera_busy_leaves += work.gpu_camera_busy_leaves;
    total.gpu_camera_failures += work.gpu_camera_failures;
    total.camera_tree_seconds += work.camera_tree_seconds;
    drop(total);
    split.leaf(leaf)
}

fn empty_tile(bounds: Aabb, params: &SolveParams) -> Pending {
    let dims: [usize; 3] = std::array::from_fn(|a| ((bounds.max[a] - bounds.min[a]) / params.voxel_size).round() as usize);
    let mut grid = Grid::new(bounds.min, dims, params.voxel_size, params.block_voxels());
    grid.air.fill(0);
    let footprints = (0..6)
        .map(|face| {
            let (axis, side) = (face / 2, face % 2);
            let [ua, va] = other_axes(axis);
            let plane = if side == 1 { bounds.max[axis] } else { bounds.min[axis] };
            face_rect(axis, side, plane, [bounds.min[ua], bounds.max[ua], bounds.min[va], bounds.max[va]])
        })
        .collect();
    Pending { bounds, grid, count: 1, graph: vec![Node { footprints, portals: Vec::new() }] }
}

/// One 512 input tile, its block cells merged by CK's optimizer at the
/// smallest occluder (`ComputeTile`, HOW_PREVIS_WORKS.md, 9.1).
fn input_tile(region: &Region, lo: [usize; 3], bounds: Aabb, split: &Split) -> Pending {
    let started = Instant::now();
    let (mut grid, count, faces) = leaf_grid_with_faces(split.occupancy, bounds, split.params, Some((region, lo)));
    let grid_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    let block_cells = count as usize;
    let mut face_work = TileFaceWork::default();
    let blocks = tile_graph(&grid, count, &bounds, &faces, &mut face_work);
    let graphed = started.elapsed().as_secs_f64();
    let (labels, count, graph) = umbra_cells::optimize_tile(blocks, split.params.block_size);
    let optimized = started.elapsed().as_secs_f64();
    grid.relabel(&labels);
    let merged = started.elapsed().as_secs_f64();
    let mut work = split.work.lock().unwrap();
    work.grid_seconds += grid_seconds;
    work.merge_seconds += merged;
    work.tile_graph_seconds += graphed;
    work.tile_optimize_seconds += optimized - graphed;
    work.relabel_seconds += merged - optimized;
    work.input_tiles += 1;
    work.gpu_tile_faces.tiles += face_work.tiles;
    work.gpu_tile_faces.footprints += face_work.footprints;
    work.gpu_tile_faces.adjacencies += face_work.adjacencies;
    work.gpu_tile_faces.scanned_windows += face_work.scanned_windows;
    work.block_cells += block_cells;
    work.input_cells += count as usize;
    Pending { bounds, grid, count, graph }
}

/// A rect on face `axis * 2 + side` from a quad `[u0, u1, v0, v1]` on the
/// other two axes in increasing order.
fn face_rect(axis: usize, side: usize, plane: f32, quad: [f32; 4]) -> Rect {
    let (u, v) = ([quad[0], quad[1]], [quad[2], quad[3]]);
    // CK spans axes (axis + 1) % 3 and (axis + 2) % 3: z then x on a y face.
    let (u, v) = if axis == 1 { (v, u) } else { (u, v) };
    Rect { face: (axis * 2 + side) as u8, plane, u, v }
}

fn span_quad(grid: &Grid, bounds: &Aabb, axis: usize, span: [usize; 4]) -> [f32; 4] {
    let [ua, va] = other_axes(axis);
    let at = |a: usize, i: usize| (grid.origin[a] + i as f32 * grid.voxel).min(bounds.max[a]);
    [at(ua, span[0]), at(ua, span[1]), at(va, span[2]), at(va, span[3])]
}

fn grow_span(span: &mut Option<[usize; 4]>, u: usize, v: usize) {
    let s = span.get_or_insert([u, u + 1, v, v + 1]);
    *s = [s[0].min(u), s[1].max(u + 1), s[2].min(v), s[3].max(v + 1)];
}

type TileFaceBlock<'a> = Option<(&'a gpu::FaceWords, u32)>;

#[derive(Debug, Default, Serialize)]
pub struct TileFaceWork {
    pub tiles: usize,
    pub footprints: usize,
    pub adjacencies: usize,
    pub scanned_windows: usize,
}

fn window_mask(width: usize, height: usize) -> u64 {
    let columns = ((1u64 << width) - 1) * 0x0101_0101_0101_0101;
    columns & (u64::MAX >> (8 * (8 - height)))
}

fn mask_span(mask: u64, u: usize, v: usize) -> [usize; 4] {
    let folded = mask | (mask >> 32);
    let folded = folded | (folded >> 16);
    let columns = (folded | (folded >> 8)) as u8;
    [u + columns.trailing_zeros() as usize, u + 8 - columns.leading_zeros() as usize,
     v + mask.trailing_zeros() as usize / 8, v + 8 - mask.leading_zeros() as usize / 8]
}

fn labelled_face(grid: &Grid, blocks: &[TileFaceBlock<'_>], index: usize, face: usize) -> Option<(u32, u64)> {
    let Some((words, base)) = blocks[index] else { return Some((grid.air[index], u64::MAX)) };
    let [low, high, rank] = words[face];
    match rank {
        0xfffe => None,
        0xffff => Some((NO_CELL, 0)),
        _ => Some((rank + base, low as u64 | ((high as u64) << 32))),
    }
}

fn tile_face_spans(grid: &Grid, blocks: &[TileFaceBlock<'_>], face: usize, spans: &mut [Option<[usize; 4]>], work: &mut TileFaceWork) {
    let axis = face / 2;
    let [ua, va] = other_axes(axis);
    let layer = if face % 2 == 1 { grid.dims[axis] - 1 } else { 0 };
    for v in (0..grid.dims[va]).step_by(8) {
        for u in (0..grid.dims[ua]).step_by(8) {
            let [x, y, z] = face_voxel(axis, layer, u, v);
            let index = grid.block_index(x / 8, y / 8, z / 8);
            let w = (grid.dims[ua] - u).min(8);
            let h = (grid.dims[va] - v).min(8);
            if (layer % 8 == (face % 2) * 7 || grid.blocks[index].is_none())
                && let Some((cell, mask)) = labelled_face(grid, blocks, index, face)
            {
                work.footprints += usize::from(grid.blocks[index].is_some());
                let mask = mask & window_mask(w, h);
                if mask != 0 {
                    let span = mask_span(mask, u, v);
                    let into = spans[cell as usize].get_or_insert(span);
                    grow_voxel_span(into, &span);
                }
            } else {
                work.scanned_windows += 1;
                for vv in v..v + h {
                    for uu in u..u + w {
                        let [x, y, z] = face_voxel(axis, layer, uu, vv);
                        let cell = grid.cell_at(x, y, z);
                        if cell != NO_CELL {
                            grow_span(&mut spans[cell as usize], uu, vv);
                        }
                    }
                }
            }
        }
    }
}

/// The block cells of a tile as CK's optimizer sees them: each one's bounding
/// rect of open voxels on each tile face, and its portals across block planes.
fn tile_graph(grid: &Grid, count: u32, bounds: &Aabb, faces: &[TileFaceBlock<'_>], work: &mut TileFaceWork) -> Vec<Node> {
    let masked = !faces.is_empty();
    work.tiles += usize::from(masked);
    let mut graph = vec![Node::default(); count as usize];
    let mut spans: Vec<Option<[usize; 4]>> = vec![None; count as usize];
    for face in 0..6 {
        let (axis, side) = (face / 2, face % 2);
        let [ua, va] = other_axes(axis);
        let layer = if side == 1 { grid.dims[axis] - 1 } else { 0 };
        if masked {
            tile_face_spans(grid, faces, face, &mut spans, work);
        } else {
            for v in 0..grid.dims[va] {
                for u in 0..grid.dims[ua] {
                    let [x, y, z] = face_voxel(axis, layer, u, v);
                    let cell = grid.cell_at(x, y, z);
                    if cell != NO_CELL {
                        grow_span(&mut spans[cell as usize], u, v);
                    }
                }
            }
        }
        let plane = if side == 1 { bounds.max[axis] } else { bounds.min[axis] };
        for (node, span) in graph.iter_mut().zip(&mut spans) {
            if let Some(span) = span.take() {
                node.footprints.push(face_rect(axis, side, plane, span_quad(grid, bounds, axis, span)));
            }
        }
    }
    for (axis, plane, low, high, quad) in block_portals_with_masks(grid, bounds, masked.then_some((faces, work))) {
        graph[low as usize].portals.push((face_rect(axis, 1, plane, quad), high));
        graph[high as usize].portals.push((face_rect(axis, 0, plane, quad), low));
    }
    graph
}

fn add_pair_span(spans: &mut Vec<((u32, u32), [usize; 4])>, key: (u32, u32), span: [usize; 4]) {
    match spans.last_mut() {
        Some((last, into)) if *last == key => grow_voxel_span(into, &span),
        _ => spans.push((key, span)),
    }
}

fn grow_voxel_span(into: &mut [usize; 4], other: &[usize; 4]) {
    *into = [into[0].min(other[0]), into[1].max(other[1]), into[2].min(other[2]), into[3].max(other[3])];
}

fn sorted_pair_spans(mut spans: Vec<((u32, u32), [usize; 4])>) -> Vec<((u32, u32), [usize; 4])> {
    spans.sort_unstable_by_key(|(key, _)| *key);
    spans.dedup_by(|(key, span), (kept, into)| {
        let same = key == kept;
        if same {
            grow_voxel_span(into, span);
        }
        same
    });
    spans
}

/// Joins sibling tiles across their seam: `high`'s graph is appended to
/// `low`'s, their seam footprints become portals, and CK pairs cells across
/// the seam (mode 2 at half the smallest occluder).
fn join(low: Pending, high: Pending, axis: usize, split: &Split) -> Pending {
    let started = Instant::now();
    let (offset, plane) = (low.count, low.bounds.max[axis]);
    let mut graph = low.graph;
    for node in &mut graph {
        node.footprints.retain(|r| r.face as usize != axis * 2 + 1);
    }
    graph.extend(high.graph.into_iter().map(|mut node| {
        node.footprints.retain(|r| r.face as usize != axis * 2);
        node.portals.iter_mut().for_each(|(_, target)| *target += offset);
        node
    }));
    let [ua, va] = other_axes(axis);
    let top = low.grid.dims[axis] - 1;
    let mut spans: Vec<((u32, u32), [usize; 4])> = Vec::new();
    for v in 0..low.grid.dims[va] {
        for u in 0..low.grid.dims[ua] {
            let [x, y, z] = face_voxel(axis, top, u, v);
            let a = low.grid.pending_cell_at(x, y, z);
            let [x, y, z] = face_voxel(axis, 0, u, v);
            let b = high.grid.pending_cell_at(x, y, z);
            if a != NO_CELL && b != NO_CELL {
                add_pair_span(&mut spans, (a, b), [u, u + 1, v, v + 1]);
            }
        }
    }
    for ((a, b), span) in sorted_pair_spans(spans) {
        let quad = span_quad(&low.grid, &low.bounds, axis, span);
        graph[a as usize].portals.push((face_rect(axis, 1, plane, quad), b + offset));
        graph[(b + offset) as usize].portals.push((face_rect(axis, 0, plane, quad), a));
    }
    let joined = graph.len();
    let graphed = started.elapsed().as_secs_f64();
    let (labels, count, graph) = umbra_cells::merge_seam(graph, split.params.block_size * 0.5, axis, plane);
    let paired = started.elapsed().as_secs_f64();
    let mut bounds = low.bounds;
    bounds.max[axis] = high.bounds.max[axis];
    let mut grid = join_grids((low.grid, low.count), (high.grid, high.count), axis);
    let moved = started.elapsed().as_secs_f64();
    grid.relabel(&labels);
    let merged = started.elapsed().as_secs_f64();
    let mut work = split.work.lock().unwrap();
    work.merge_seconds += merged;
    work.seam_graph_seconds += graphed;
    work.seam_pairing_seconds += paired - graphed;
    work.join_grids_seconds += moved - paired;
    work.relabel_seconds += merged - moved;
    work.seams += 1;
    work.seam_merged += joined - count as usize;
    Pending { bounds, grid, count, graph }
}

/// Joins two grids, `high` above `low` on `axis`, numbering `high`'s cells after `low`'s. Moves blocks without
/// touching their voxels.
fn join_grids((mut low, low_count): (Grid, u32), (mut high, high_count): (Grid, u32), axis: usize) -> Grid {
    for (part, count) in [(&mut low, low_count), (&mut high, high_count)] {
        if part.labels.is_empty() {
            part.labels = (0..count).collect();
        }
    }
    let mut dims = low.dims;
    dims[axis] += high.dims[axis];
    let mut grid = Grid::new(low.origin, dims, low.voxel, low.block);
    let (shift, voxel_shift, label_shift) = (low.block_dims[axis], low.dims[axis], low.labels.len() as u32);
    grid.labels = std::mem::take(&mut low.labels);
    grid.labels.extend(high.labels.iter().map(|&cell| cell + low_count));
    for (mut part, shift, voxel_shift, offset) in [(low, 0, 0, 0), (high, shift, voxel_shift, label_shift)] {
        for bz in 0..part.block_dims[2] {
            for by in 0..part.block_dims[1] {
                for bx in 0..part.block_dims[0] {
                    let from = part.block_index(bx, by, bz);
                    let mut at = [bx, by, bz];
                    at[axis] += shift;
                    let to = grid.block_index(at[0], at[1], at[2]);
                    grid.air[to] = part.air[from].checked_add(offset).unwrap_or(NO_CELL);
                    grid.offset[to] = part.offset[from] + offset;
                    grid.blocks[to] = part.blocks[from].take();
                }
            }
        }
        grid.gate_voxels.extend(part.gate_voxels.into_iter().map(|(mut at, gate)| {
            at[axis] += voxel_shift;
            (at, gate)
        }));
    }
    grid.gate_voxels.sort_unstable();
    grid
}

#[cfg(test)]
fn leaf_grid(occupancy: &Occupancy, bounds: Aabb, params: &SolveParams, labelled: Option<(&Region, [usize; 3])>) -> (Grid, u32) {
    let (grid, count, _) = leaf_grid_with_faces(occupancy, bounds, params, labelled);
    (grid, count)
}

/// The labelled voxel grid of one leaf tile (a block-aligned box), with its
/// cell count: cells are numbered in block order.
fn leaf_grid_with_faces<'a>(occupancy: &Occupancy, bounds: Aabb, params: &SolveParams, labelled: Option<(&'a Region, [usize; 3])>) -> (Grid, u32, Vec<TileFaceBlock<'a>>) {
    let labelled = labelled.filter(|(region, _)| region.labels.is_some());
    let (voxel, block) = (params.voxel_size, params.block_voxels());
    let dims: [usize; 3] = std::array::from_fn(|a| ((bounds.max[a] - bounds.min[a]) / voxel).round() as usize);
    let mut grid = Grid::new(bounds.min, dims, voxel, block);
    let masks = labelled.and_then(|(r, _)| r.labels.as_ref()?.faces.as_ref());
    let mut faces = if masks.is_some() { vec![None; grid.blocks.len()] } else { Vec::new() };
    let origin = block_at(&bounds.min, params.block_size);
    let mut count = 0;
    for bz in 0..grid.block_dims[2] {
        for by in 0..grid.block_dims[1] {
            for bx in 0..grid.block_dims[0] {
                let index = grid.block_index(bx, by, bz);
                if let Some((region, lo)) = labelled {
                    let at = ((lo[2] + bz) * region.dims[1] + lo[1] + by) * region.dims[0] + lo[0] + bx;
                    if let Some(block) = &region.labels.as_ref().unwrap().blocks[at] {
                        let mut block = block.clone();
                        if let Some(masks) = masks {
                            faces[index] = Some((&masks.words[masks.index[at] as usize], count));
                        }
                        for cell in &mut block.cell {
                            if *cell != NO_CELL {
                                *cell += count;
                            }
                        }
                        grid.blocks[index] = Some(block);
                    } else {
                        grid.air[index] = count;
                    }
                    count += region.count[at];
                } else {
                    let world = [origin[0] + bx as i32, origin[1] + by as i32, origin[2] + bz as i32];
                    if let Some(bits) = occupancy.block_bits(world) {
                        grid.blocks[index] = Some(Block::from_bits(bits, block));
                    }
                }
            }
        }
    }
    let first: [i32; 3] = std::array::from_fn(|a| origin[a] * block as i32);
    let inside = |at: &[i32; 3]| (0..3).all(|a| first[a] <= at[a] && ((at[a] - first[a]) as usize) < dims[a]);
    let start = occupancy.gate_voxels.partition_point(|(at, _)| at[0] < first[0]);
    grid.gate_voxels = occupancy.gate_voxels[start..]
        .iter()
        .take_while(|(at, _)| ((at[0] - first[0]) as usize) < dims[0])
        .filter(|(at, _)| inside(at))
        .map(|&(at, gate)| (std::array::from_fn(|a| (at[a] - first[a]) as usize), gate))
        .collect();
    if labelled.is_none() {
        count = label_cells(&mut grid, params.min_cell_voxels);
    }
    (grid, count, faces)
}

fn offset_leaves(node: &mut KdNode, by: u32) {
    match node {
        KdNode::Leaf { cell } => *cell = cell.map(|c| c + by),
        KdNode::Split { low, high, .. } => {
            offset_leaves(low, by);
            offset_leaves(high, by);
        }
    }
}

/// Calls `visit(axis, layer, low cell, high cell, u, v)` for the open faces between different cells across the
/// grid's internal block planes (`u`, `v`: voxel ranges on the other two axes): once per face between two air
/// blocks, else once per row run with the same cell pair.
fn block_faces(grid: &Grid, mut masks: Option<(&[TileFaceBlock<'_>], &mut TileFaceWork)>, mut visit: impl FnMut(usize, usize, u32, u32, [usize; 2], [usize; 2])) {
    let b = grid.block;
    for axis in 0..3 {
        let [ua, va] = other_axes(axis);
        for layer in (b..grid.dims[axis]).step_by(b) {
            for bv in 0..grid.block_dims[va] {
                for bu in 0..grid.block_dims[ua] {
                    let block_at = |layer_block: usize| {
                        let mut at = [0; 3];
                        at[axis] = layer_block;
                        at[ua] = bu;
                        at[va] = bv;
                        grid.block_index(at[0], at[1], at[2])
                    };
                    let (low_block, high_block) = (block_at(layer / b - 1), block_at(layer / b));
                    let u = [bu * b, ((bu + 1) * b).min(grid.dims[ua])];
                    let v = [bv * b, ((bv + 1) * b).min(grid.dims[va])];
                    if grid.blocks[low_block].is_none() && grid.blocks[high_block].is_none() {
                        let (low, high) = (grid.air[low_block], grid.air[high_block]);
                        if low != high {
                            visit(axis, layer, low, high, u, v);
                        }
                        continue;
                    }
                    if let Some((faces, work)) = &mut masks {
                        if let (Some((low, lm)), Some((high, hm))) = (
                            labelled_face(grid, faces, low_block, axis * 2 + 1),
                            labelled_face(grid, faces, high_block, axis * 2),
                        ) {
                            work.adjacencies += 1;
                            let mask = lm & hm & window_mask(u[1] - u[0], v[1] - v[0]);
                            if low != high && mask != 0 {
                                let [u0, u1, v0, v1] = mask_span(mask, u[0], v[0]);
                                visit(axis, layer, low, high, [u0, u1], [v0, v1]);
                            }
                            continue;
                        }
                        work.scanned_windows += 1;
                    }
                    let strides = [1, b, b * b];
                    let low_start = (b - 1) * strides[axis];
                    for vv in v[0]..v[1] {
                        let row = (vv - v[0]) * strides[va];
                        let mut run = None;
                        for uu in u[0]..u[1] {
                            let local = row + (uu - u[0]) * strides[ua];
                            let low = grid.blocks[low_block].as_ref()
                                .map_or(grid.air[low_block], |block| grid.block_cell(block, low_start + local));
                            let high = grid.blocks[high_block].as_ref()
                                .map_or(grid.air[high_block], |block| grid.block_cell(block, local));
                            let pair = (low != NO_CELL && high != NO_CELL && low != high).then_some((low, high));
                            if run.as_ref().map(|&(_, low, high)| (low, high)) != pair {
                                if let Some((start, low, high)) = run.take() {
                                    visit(axis, layer, low, high, [start, uu], [vv, vv + 1]);
                                }
                                run = pair.map(|(low, high)| (uu, low, high));
                            }
                        }
                        if let Some((start, low, high)) = run {
                            visit(axis, layer, low, high, [start, u[1]], [vv, vv + 1]);
                        }
                    }
                }
            }
        }
    }
}

/// Portal quads between cells of one grid across its internal block planes,
/// as `(axis, plane, low cell, high cell, [u0, u1, v0, v1])`.
fn block_portals(grid: &Grid, bounds: &Aabb) -> Vec<(usize, f32, u32, u32, [f32; 4])> {
    block_portals_with_masks(grid, bounds, None)
}

fn block_portals_with_masks(grid: &Grid, bounds: &Aabb, masks: Option<(&[TileFaceBlock<'_>], &mut TileFaceWork)>) -> Vec<(usize, f32, u32, u32, [f32; 4])> {
    let mut quads: Vec<((usize, usize, u32, u32), [f32; 4])> = Vec::new();
    block_faces(grid, masks, |axis, layer, low, high, u, v| {
        let [ua, va] = other_axes(axis);
        let quad = [
            grid.origin[ua] + u[0] as f32 * grid.voxel,
            (grid.origin[ua] + u[1] as f32 * grid.voxel).min(bounds.max[ua]),
            grid.origin[va] + v[0] as f32 * grid.voxel,
            (grid.origin[va] + v[1] as f32 * grid.voxel).min(bounds.max[va]),
        ];
        let key = (axis, layer, low, high);
        match quads.last_mut() {
            Some((last, into)) if *last == key => grow(into, &quad),
            _ => quads.push((key, quad)),
        }
    });
    quads.sort_unstable_by_key(|(key, _)| *key);
    quads.dedup_by(|(key, quad), (kept, into)| {
        let same = key == kept;
        if same {
            grow(into, quad);
        }
        same
    });
    quads
        .into_iter()
        .map(|((axis, layer, low, high), quad)| (axis, grid.origin[axis] + layer as f32 * grid.voxel, low, high, quad))
        .collect()
}

/// Open face footprint of each cell of a tile on one face, clipped to `rect`
/// (`[u0, u1, v0, v1]` in world units on the face's other two axes).
fn face_footprint(faces: Option<&Faces>, bounds: &Aabb, axis: usize, side: usize, rect: [f32; 4]) -> FaceCells {
    let Some(faces) = faces else { return FaceCells::Whole };
    let [ua, va] = other_axes(axis);
    let layer = &faces.cells[axis * 2 + side];
    let lower = |a: usize, value: f32| (((value - faces.origin[a]) / faces.voxel).round() as isize).max(0);
    let upper = |a: usize, value: f32| (((value - faces.origin[a]) / faces.voxel).ceil() as isize).min(faces.dims[a] as isize);
    let (u0, u1) = (lower(ua, rect[0]), upper(ua, rect[1]));
    let (v0, v1) = (lower(va, rect[2]), upper(va, rect[3]));
    let mut voxels = Vec::new();
    for v in v0..v1 {
        for u in u0..u1 {
            let cell = layer[v as usize * faces.dims[ua] + u as usize];
            if cell == NO_CELL {
                continue;
            }
            let start_u = faces.origin[ua] + u as f32 * faces.voxel;
            let start_v = faces.origin[va] + v as f32 * faces.voxel;
            let quad = [
                start_u.max(rect[0]),
                (start_u + faces.voxel).min(bounds.max[ua]).min(rect[1]),
                start_v.max(rect[2]),
                (start_v + faces.voxel).min(bounds.max[va]).min(rect[3]),
            ];
            voxels.push((cell, quad));
        }
    }
    FaceCells::Voxels(voxels)
}

enum FaceCells {
    Whole,
    Voxels(Vec<(u32, [f32; 4])>),
}

fn grow(quad: &mut [f32; 4], other: &[f32; 4]) {
    quad[0] = quad[0].min(other[0]);
    quad[1] = quad[1].max(other[1]);
    quad[2] = quad[2].min(other[2]);
    quad[3] = quad[3].max(other[3]);
}

fn pair_quads(low: &FaceCells, high: &FaceCells, rect: [f32; 4]) -> Vec<((u32, u32), [f32; 4])> {
    let mut quads: FxHashMap<(u32, u32), [f32; 4]> = FxHashMap::default();
    let mut add = |key: (u32, u32), quad: &[f32; 4]| {
        quads.entry(key).and_modify(|q| grow(q, quad)).or_insert(*quad);
    };
    match (low, high) {
        (FaceCells::Whole, FaceCells::Whole) => add((0, 0), &rect),
        (FaceCells::Voxels(cells), FaceCells::Whole) => cells.iter().for_each(|(c, q)| add((*c, 0), q)),
        (FaceCells::Whole, FaceCells::Voxels(cells)) => cells.iter().for_each(|(c, q)| add((0, *c), q)),
        (FaceCells::Voxels(a), FaceCells::Voxels(b)) => {
            // Both grids share the global voxel lattice, so equal quad corners are the same voxel.
            let corner = |q: &[f32; 4]| [(q[0] * 16.0).round() as i64, (q[2] * 16.0).round() as i64];
            let by_position: FxHashMap<[i64; 2], u32> = b.iter().map(|(c, q)| (corner(q), *c)).collect();
            for (cell, quad) in a {
                if let Some(&other) = by_position.get(&corner(quad)) {
                    add((*cell, other), quad);
                }
            }
        }
    }
    let mut quads: Vec<_> = quads.into_iter().collect();
    quads.sort_by_key(|(key, _)| *key);
    quads
}


pub enum Solved {
    Model(VisModel),
    NoViewVolume,
}

/// Where a camera can be. Cells no camera reaches from these through portals and gates are sealed off (under
/// terrain, inside closed shells); each tile's sealed cells collapse into one cell that sees what they saw
/// together. With neither, nothing collapses.
#[derive(Clone, Debug, Default)]
pub struct Reach {
    /// The open sky over the volume.
    pub sky: bool,
    /// Eye points. Under the open sky, what only they reach (a tunnel) stays as one cell per tile: in full, a single
    /// point that strays under a slope would keep all the ground below the terrain and double the tome's size.
    pub points: Vec<Vec3>,
}

fn locate(node: &KdNode, point: &Vec3) -> Option<u32> {
    match node {
        KdNode::Leaf { cell } => *cell,
        KdNode::Split { axis, value, low, high } => locate(if point[*axis as usize] < *value { low } else { high }, point),
    }
}

fn remap_tree(node: &mut KdNode, map: &[u32]) {
    match node {
        KdNode::Leaf { cell } => *cell = cell.map(|c| map[c as usize]),
        KdNode::Split { low, high, .. } => {
            remap_tree(low, map);
            remap_tree(high, map);
            if let (KdNode::Leaf { cell: a }, KdNode::Leaf { cell: b }) = (&**low, &**high)
                && a == b
            {
                *node = KdNode::Leaf { cell: *a };
            }
        }
    }
}

/// How [`collapse_sealed`] keeps a cell a camera can be in: as it is, or merged with its tile's others of its kind.
#[derive(Clone, Copy, PartialEq)]
enum Kept {
    Whole,
    Merged,
}

/// Collapses each tile's cells that no camera in `reach` gets to into one, and under the open sky those that only its
/// points get to into another.
/// Returns the seconds spent working on it, summed over the tiles.
fn collapse_sealed(tiles: &mut [Tile], top: &KdNode, bounds: &Aabb, reach: &Reach) -> f64 {
    let started = Instant::now();
    let (mut sky, mut points): (Vec<(usize, u32)>, Vec<(usize, u32)>) = (Vec::new(), Vec::new());
    if reach.sky {
        for (t, tile) in tiles.iter().enumerate() {
            for (c, cell) in tile.cells.iter().enumerate() {
                if cell.portals.iter().any(|p| p.face == 5 && p.target == PortalTarget::Outside) {
                    sky.push((t, c as u32));
                }
            }
        }
    }
    for point in &reach.points {
        let inside = (0..3).all(|a| bounds.min[a] <= point[a] && point[a] < bounds.max[a]);
        let Some(tile) = locate(top, point).filter(|_| inside) else { continue };
        if let Some(cell) = locate(&tiles[tile as usize].tree, point) {
            points.push((tile as usize, cell));
        }
    }
    if sky.is_empty() && points.is_empty() {
        return started.elapsed().as_secs_f64();
    }
    let mut kept: Vec<Vec<Option<Kept>>> = tiles.iter().map(|t| vec![None; t.cells.len()]).collect();
    let flood = |kept: &mut Vec<Vec<Option<Kept>>>, mut stack: Vec<(usize, u32)>, how: Kept| {
        while let Some((t, c)) = stack.pop() {
            if kept[t][c as usize].is_some() {
                continue;
            }
            kept[t][c as usize] = Some(how);
            let cell = &tiles[t].cells[c as usize];
            stack.extend(cell.portals.iter().filter_map(|p| match p.target {
                PortalTarget::Tile { tile, cell } => Some((tile as usize, cell)),
                PortalTarget::Outside => None,
            }));
            stack.extend(cell.gates.iter().map(|g| (t, g.cell)));
        }
    };
    flood(&mut kept, sky, Kept::Whole);
    flood(&mut kept, points, if reach.sky { Kept::Merged } else { Kept::Whole });
    let how_many = |tile: &[Option<Kept>], how: Kept| tile.iter().filter(|&&k| k == Some(how)).count();
    let remap: Vec<Vec<u32>> = kept
        .iter()
        .map(|tile| {
            let merged = how_many(tile, Kept::Whole) as u32;
            let sealed = merged + u32::from(tile.contains(&Some(Kept::Merged)));
            let mut next = 0;
            tile.iter()
                .map(|kept| match kept {
                    None => sealed,
                    Some(Kept::Merged) => merged,
                    Some(Kept::Whole) => {
                        next += 1;
                        next - 1
                    }
                })
                .collect()
        })
        .collect();
    let serial_seconds = started.elapsed().as_secs_f64();
    let busy_nanos = AtomicU64::new(0);
    tiles.par_iter_mut().enumerate().for_each(|(t, tile)| {
        let started = Instant::now();
        let map = &remap[t];
        let count = map.iter().max().map_or(0, |m| *m as usize + 1);
        let mut cells: Vec<Option<Cell>> = (0..count).map(|_| None).collect();
        for (index, mut cell) in std::mem::take(&mut tile.cells).into_iter().enumerate() {
            for portal in &mut cell.portals {
                if let PortalTarget::Tile { tile, cell } = &mut portal.target {
                    *cell = remap[*tile as usize][*cell as usize];
                }
            }
            for gate in &mut cell.gates {
                gate.cell = map[gate.cell as usize];
            }
            match &mut cells[map[index] as usize] {
                slot @ None => *slot = Some(cell),
                Some(into) => {
                    for a in 0..3 {
                        into.bounds.min[a] = into.bounds.min[a].min(cell.bounds.min[a]);
                        into.bounds.max[a] = into.bounds.max[a].max(cell.bounds.max[a]);
                    }
                    into.portals.extend(cell.portals);
                    into.gates.extend(cell.gates);
                    into.objects.extend(cell.objects);
                }
            }
        }
        tile.cells = cells.into_iter().map(Option::unwrap).collect();
        let whole = how_many(&kept[t], Kept::Whole);
        let sealed = whole + usize::from(kept[t].contains(&Some(Kept::Merged)));
        for (index, cell) in tile.cells.iter_mut().enumerate().skip(whole) {
            // Its parts' portals to each other are gone; the rest keep one quad per face and target, covering all of
            // theirs. A sealed cell's lead nowhere outside: like the space CK drops, it joins no neighbouring tome, and
            // its tree leaves go to the cells beside it.
            let own = PortalTarget::Tile { tile: t as u32, cell: index as u32 };
            let mut quads: std::collections::BTreeMap<(u8, PortalTarget), Portal> = std::collections::BTreeMap::new();
            let (outside, inside): (Vec<Portal>, Vec<Portal>) =
                cell.portals.drain(..).filter(|p| p.target != own).partition(|p| p.target == PortalTarget::Outside);
            for portal in inside {
                quads
                    .entry((portal.face, portal.target))
                    .and_modify(|q| {
                        for a in 0..2 {
                            q.extent[a][0] = q.extent[a][0].min(portal.extent[a][0]);
                            q.extent[a][1] = q.extent[a][1].max(portal.extent[a][1]);
                        }
                    })
                    .or_insert(portal);
            }
            cell.portals = quads.into_values().chain(outside.into_iter().filter(|_| index < sealed)).collect();
            cell.gates.retain(|g| g.cell != index as u32);
            cell.objects.sort_unstable();
            cell.objects.dedup();
        }
        remap_tree(&mut tile.tree, map);
        if sealed > 0 && sealed < tile.cells.len() {
            open_sealed_leaves(tile, sealed as u32);
        }
        add_elapsed(&busy_nanos, started);
    });
    serial_seconds + busy_nanos.load(Ordering::Relaxed) as f64 / 1e9
}

/// A tree flattened in depth-first order, a split followed by its low side. Each node keeps its parent and the
/// region of points the root's descent sends to it, so a point just outside a leaf is found by climbing from
/// that leaf.
struct FlatNode {
    region: Aabb,
    parent: u32,
    kind: FlatKind,
}

enum FlatKind {
    Leaf(u32),
    Split { axis: u8, value: f32, high: u32 },
}

/// A leaf of a flattened tree: its node, its box inside the tree's bounds
/// (as [`collapse_sealed`]'s probes measure it) and its cell.
struct FlatLeaf {
    node: u32,
    bounds: Aabb,
    cell: Option<u32>,
}

fn flatten_tree(node: &KdNode, bounds: Aabb, region: Aabb, parent: u32, nodes: &mut Vec<FlatNode>, leaves: &mut Vec<FlatLeaf>) {
    let at = nodes.len() as u32;
    match node {
        KdNode::Leaf { cell } => {
            nodes.push(FlatNode { region, parent, kind: FlatKind::Leaf(leaves.len() as u32) });
            leaves.push(FlatLeaf { node: at, bounds, cell: *cell });
        }
        KdNode::Split { axis, value, low, high } => {
            let a = *axis as usize;
            nodes.push(FlatNode { region, parent, kind: FlatKind::Split { axis: *axis, value: *value, high: 0 } });
            let (mut below, mut above) = (bounds, bounds);
            below.max[a] = *value;
            above.min[a] = *value;
            let (mut region_below, mut region_above) = (region, region);
            region_below.max[a] = region.max[a].min(*value);
            region_above.min[a] = region.min[a].max(*value);
            flatten_tree(low, below, region_below, at, nodes, leaves);
            let start = nodes.len() as u32;
            if let FlatKind::Split { high, .. } = &mut nodes[at as usize].kind {
                *high = start;
            }
            flatten_tree(high, above, region_above, at, nodes, leaves);
        }
    }
}

/// The depth-first index of the leaf containing `point`, as [`locate`] finds it from the root: climbs from node
/// `from` to the first node whose region holds the point, then descends.
fn locate_leaf(nodes: &[FlatNode], from: usize, point: &Vec3) -> usize {
    let mut at = from;
    while at != 0 && !(0..3).all(|a| nodes[at].region.min[a] <= point[a] && point[a] < nodes[at].region.max[a]) {
        at = nodes[at].parent as usize;
    }
    loop {
        match nodes[at].kind {
            FlatKind::Leaf(leaf) => return leaf as usize,
            FlatKind::Split { axis, value, high } => at = if point[axis as usize] < value { at + 1 } else { high as usize },
        }
    }
}

fn set_leaves(node: &mut KdNode, next: &mut usize, cells: &[Option<u32>]) {
    match node {
        KdNode::Leaf { cell } => {
            *cell = cells[*next];
            *next += 1;
        }
        KdNode::Split { low, high, .. } => {
            set_leaves(low, next, cells);
            set_leaves(high, next, cells);
            if let (KdNode::Leaf { cell: a }, KdNode::Leaf { cell: b }) = (&**low, &**high)
                && a == b
            {
                *node = KdNode::Leaf { cell: *a };
            }
        }
    }
}

/// Hands the tree leaves of a tile's `sealed` cell to the cells beside them, a layer of leaves per pass from
/// reached space inward. CK drops unreachable space, so a camera in a closed rock or trunk starts in the open
/// space around it; the sealed cell's portals lead nowhere it could see.
///
/// Each sealed leaf's probes land in the same leaves every pass and are located once; after the first pass only
/// leaves probing into the last pass's openings are revisited.
fn open_sealed_leaves(tile: &mut Tile, sealed: u32) {
    const STEP: f32 = 0.25;
    const PROBES: [(f32, f32); 5] = [(0.5, 0.5), (0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)];
    let (mut nodes, mut leaves) = (Vec::new(), Vec::new());
    flatten_tree(&tile.tree, tile.bounds, tile.bounds, 0, &mut nodes, &mut leaves);
    let mut cells: Vec<Option<u32>> = leaves.iter().map(|leaf| leaf.cell).collect();
    // Sealed leaf `k` is leaf `pending[k]`; its probes land in leaves
    // `landed[starts[k]..starts[k + 1]]`.
    let pending: Vec<usize> = (0..cells.len()).filter(|&leaf| cells[leaf] == Some(sealed)).collect();
    let mut starts = Vec::with_capacity(pending.len() + 1);
    let mut landed: Vec<u32> = Vec::new();
    for &leaf in &pending {
        starts.push(landed.len());
        let FlatLeaf { node, bounds, .. } = &leaves[leaf];
        for axis in 0..3 {
            let [ua, va] = other_axes(axis);
            for at in [bounds.min[axis] - STEP, bounds.max[axis] + STEP] {
                if at < tile.bounds.min[axis] || at >= tile.bounds.max[axis] {
                    continue;
                }
                let probe = |(u, v): (f32, f32)| {
                    let mut p = [0.0; 3];
                    p[axis] = at;
                    p[ua] = bounds.min[ua] + u * (bounds.max[ua] - bounds.min[ua]);
                    p[va] = bounds.min[va] + v * (bounds.max[va] - bounds.min[va]);
                    p
                };
                // A face's probes mostly land in one leaf: when the leaf the
                // centre probe finds holds the probes' corners, it holds them
                // all (the probes lie between them on each axis).
                let found = locate_leaf(&nodes, *node as usize, &probe(PROBES[0]));
                let region = &nodes[leaves[found].node as usize].region;
                let holds = |p: Vec3| (0..3).all(|a| region.min[a] <= p[a] && p[a] < region.max[a]);
                if holds(probe((0.25, 0.25))) && holds(probe((0.75, 0.75))) {
                    landed.extend([found as u32; PROBES.len()]);
                    continue;
                }
                landed.push(found as u32);
                let mut near = leaves[found].node as usize;
                for uv in &PROBES[1..] {
                    let found = locate_leaf(&nodes, near, &probe(*uv));
                    near = leaves[found].node as usize;
                    landed.push(found as u32);
                }
            }
        }
    }
    starts.push(landed.len());
    drop((nodes, leaves));
    let mut slots = vec![u32::MAX; cells.len()];
    for (k, &leaf) in pending.iter().enumerate() {
        slots[leaf] = k as u32;
    }
    let sealed_index = |leaf: u32| (slots[leaf as usize] != u32::MAX).then(|| slots[leaf as usize] as usize);
    let mut probing_starts = vec![0usize; pending.len() + 1];
    for &leaf in &landed {
        if let Some(k) = sealed_index(leaf) {
            probing_starts[k + 1] += 1;
        }
    }
    for k in 0..pending.len() {
        probing_starts[k + 1] += probing_starts[k];
    }
    let mut probing = vec![0u32; probing_starts[pending.len()]];
    let mut filled = probing_starts.clone();
    for k in 0..pending.len() {
        for &leaf in &landed[starts[k]..starts[k + 1]] {
            if let Some(into) = sealed_index(leaf) {
                probing[filled[into]] = k as u32;
                filled[into] += 1;
            }
        }
    }
    drop(filled);

    let mut visit: Vec<u32> = (0..pending.len() as u32).collect();
    let mut queued = vec![false; pending.len()];
    let mut opened: Vec<(u32, u32)> = Vec::new();
    let mut votes: Vec<(u32, usize)> = Vec::new();
    let mut changed = false;
    while !visit.is_empty() {
        opened.clear();
        for &k in &visit {
            votes.clear();
            for &leaf in &landed[starts[k as usize]..starts[k as usize + 1]] {
                let Some(cell) = cells[leaf as usize].filter(|&c| c != sealed) else { continue };
                match votes.iter_mut().find(|(c, _)| *c == cell) {
                    Some((_, n)) => *n += 1,
                    None => votes.push((cell, 1)),
                }
            }
            if let Some(&(best, _)) = votes.iter().max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0))) {
                opened.push((k, best));
            }
        }
        changed |= !opened.is_empty();
        for &(k, best) in &opened {
            cells[pending[k as usize]] = Some(best);
        }
        visit.clear();
        for &(k, _) in &opened {
            for &next in &probing[probing_starts[k as usize]..probing_starts[k as usize + 1]] {
                if cells[pending[next as usize]] == Some(sealed) && !std::mem::replace(&mut queued[next as usize], true) {
                    visit.push(next);
                }
            }
        }
        visit.sort_unstable();
        for &k in &visit {
            queued[k as usize] = false;
        }
    }
    if changed {
        set_leaves(&mut tile.tree, &mut 0, &cells);
    }
}

pub fn solve(scene: &Scene, params: &SolveParams) -> Option<VisModel> {
    match solve_bounded(scene, params) {
        Solved::Model(model) => Some(model),
        Solved::NoViewVolume => None,
    }
}

pub fn solve_bounded(scene: &Scene, params: &SolveParams) -> Solved {
    match scene_volume(&scene.volumes) {
        Some(volume) => solve_occupancy(Occupancy::from_scene(scene, params), volume, params, &Reach::default()),
        None => Solved::NoViewVolume,
    }
}

/// The tome's bounds: the planner's view volume grown on Z to cover the
/// occupancy's occluders and targets and snapped to the tile grid; `None`
/// when it is empty.
pub fn tome_bounds(occupancy: &Occupancy, volume: Aabb, params: &SolveParams) -> Option<Aabb> {
    let z_range = occupancy.objects.iter().fold(occupancy.z_range, |[low, high], o| [low.min(o.bounds.min[2]), high.max(o.bounds.max[2])]);
    let volume = covering_volume(volume, z_range);
    (0..3).all(|a| volume.min[a] < volume.max[a]).then(|| tile_aligned(volume, params.tile_size))
}

/// Solves an occupancy inside the planner's view volume (see [`tome_bounds`]),
/// collapsing the cells sealed off from `reach`.
pub fn solve_occupancy(occupancy: Occupancy, volume: Aabb, params: &SolveParams, reach: &Reach) -> Solved {
    solve_occupancy_profiled(occupancy, volume, params, reach).0
}

pub fn solve_occupancy_profiled(mut occupancy: Occupancy, volume: Aabb, params: &SolveParams, reach: &Reach) -> (Solved, SolveTiming) {
    occupancy.flush_gpu();
    let mut timing = SolveTiming {
        objects: occupancy.objects.len(),
        occupied_blocks: occupancy.slots.len(),
        ..SolveTiming::default()
    };
    assert!(
        occupancy.voxel == params.voxel_size && occupancy.block == params.block_voxels(),
        "the occupancy was built on another lattice"
    );
    let Some(volume) = tome_bounds(&occupancy, volume, params) else {
        return (Solved::NoViewVolume, timing);
    };
    let blocks = occupancy.blocks_within(&volume);
    let split = Split { occupancy: &occupancy, volume, params, work: Mutex::default() };
    let (top, leaves) = split_tiles(volume, blocks, 0, &split);
    timing.tiles = leaves.len();
    let started = Instant::now();
    let mut tiles = Vec::with_capacity(leaves.len());
    let mut faces = Vec::with_capacity(leaves.len());
    let mut listed = vec![false; occupancy.objects.len()];
    for (index, leaf) in leaves.into_iter().enumerate() {
        let mut tile = leaf.tile;
        for cell in &mut tile.cells {
            for portal in &mut cell.portals {
                if let PortalTarget::Tile { tile, .. } = &mut portal.target
                    && *tile == THIS_TILE
                {
                    *tile = index as u32;
                }
            }
        }
        for (object, cells) in leaf.objects {
            for cell in cells {
                tile.cells[cell as usize].objects.push(object);
                listed[object as usize] = true;
            }
        }
        tiles.push(tile);
        faces.push(leaf.faces);
    }

    timing.assign_seconds = started.elapsed().as_secs_f64();
    let started = Instant::now();
    let portal_nanos = AtomicU64::new(0);
    let key = |v: f32| (v * 16.0).round() as i64;
    let bounds: Vec<Aabb> = tiles.iter().map(|t| t.bounds).collect();
    let mut by_min_plane: FxHashMap<(usize, i64), Vec<usize>> = FxHashMap::default();
    for (index, b) in bounds.iter().enumerate() {
        for axis in 0..3 {
            by_min_plane.entry((axis, key(b.min[axis]))).or_default().push(index);
        }
    }
    // Each tile emits its outside portals and both sides of the links to its
    // max-side neighbours, so every pair is visited exactly once.
    let portal_setup_seconds = started.elapsed().as_secs_f64();
    let links: Vec<Vec<(usize, u32, Portal)>> = (0..bounds.len())
        .into_par_iter()
        .map(|index| {
            let started = Instant::now();
            let mut out = Vec::new();
            let tile_bounds = bounds[index];
            for axis in 0..3 {
                let [ua, va] = other_axes(axis);
                let whole = [tile_bounds.min[ua], tile_bounds.max[ua], tile_bounds.min[va], tile_bounds.max[va]];
                for side in 0..2 {
                    let on_boundary = if side == 1 {
                        tile_bounds.max[axis] >= volume.max[axis] - EPSILON
                    } else {
                        tile_bounds.min[axis] <= volume.min[axis] + EPSILON
                    };
                    if !on_boundary {
                        continue;
                    }
                    let plane = if side == 1 { tile_bounds.max[axis] } else { tile_bounds.min[axis] };
                    let footprint = face_footprint(faces[index].as_ref(), &tile_bounds, axis, side, whole);
                    for ((cell, _), quad) in pair_quads(&footprint, &FaceCells::Whole, whole) {
                        out.push((index, cell, Portal {
                            face: (axis * 2 + side) as u8,
                            plane,
                            extent: [[quad[0], quad[1]], [quad[2], quad[3]]],
                            target: PortalTarget::Outside,
                        }));
                    }
                }
                let Some(neighbours) = by_min_plane.get(&(axis, key(tile_bounds.max[axis]))) else { continue };
                for &other in neighbours {
                    let other_bounds = bounds[other];
                    let rect = [
                        tile_bounds.min[ua].max(other_bounds.min[ua]),
                        tile_bounds.max[ua].min(other_bounds.max[ua]),
                        tile_bounds.min[va].max(other_bounds.min[va]),
                        tile_bounds.max[va].min(other_bounds.max[va]),
                    ];
                    if rect[1] - rect[0] <= EPSILON || rect[3] - rect[2] <= EPSILON {
                        continue;
                    }
                    let low = face_footprint(faces[index].as_ref(), &tile_bounds, axis, 1, rect);
                    let high = face_footprint(faces[other].as_ref(), &other_bounds, axis, 0, rect);
                    let plane = tile_bounds.max[axis];
                    for ((low_cell, high_cell), quad) in pair_quads(&low, &high, rect) {
                        let extent = [[quad[0], quad[1]], [quad[2], quad[3]]];
                        out.push((index, low_cell, Portal {
                            face: (axis * 2 + 1) as u8,
                            plane,
                            extent,
                            target: PortalTarget::Tile { tile: other as u32, cell: high_cell },
                        }));
                        out.push((other, high_cell, Portal {
                            face: (axis * 2) as u8,
                            plane,
                            extent,
                            target: PortalTarget::Tile { tile: index as u32, cell: low_cell },
                        }));
                    }
                }
            }
            add_elapsed(&portal_nanos, started);
            out
        })
        .collect();
    let started = Instant::now();
    drop(faces);
    for (tile, cell, portal) in links.into_iter().flatten() {
        tiles[tile].cells[cell as usize].portals.push(portal);
    }
    timing.portals_seconds = portal_setup_seconds + portal_nanos.load(Ordering::Relaxed) as f64 / 1e9 + started.elapsed().as_secs_f64();
    timing.cells_before_collapse = tiles.iter().map(|tile| tile.cells.len()).sum();
    timing.collapse_seconds = collapse_sealed(&mut tiles, &top, &volume, reach);
    timing.cells_after_collapse = tiles.iter().map(|tile| tile.cells.len()).sum();
    let started = Instant::now();
    tiles.par_iter_mut().for_each(|tile| {
        for cell in &mut tile.cells {
            cell.portals.sort_by_key(|p| (p.face, p.target));
        }
    });
    let shadow_only = |object: usize| occupancy.objects[object].surface.as_deref().is_some_and(<[_]>::is_empty);
    for object in (0..listed.len()).filter(|&o| !listed[o] && !shadow_only(o)) {
        for tile in &mut tiles {
            for cell in &mut tile.cells {
                cell.objects.push(object as u32);
            }
        }
    }
    for tile in &mut tiles {
        for cell in &mut tile.cells {
            cell.objects.sort_unstable();
        }
    }
    timing.finish_seconds = started.elapsed().as_secs_f64();
    timing.split_work = split.work.into_inner().unwrap();
    timing.split_seconds = timing.split_work.busy_seconds();
    (Solved::Model(VisModel { bounds: volume, top, tiles, objects: occupancy.objects, gates: occupancy.gates }), timing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{Geometry, INSTANCE_GATE, INSTANCE_TARGET_OCCLUDER, Instance, MODEL_ID_BASE, SceneBuilder, TeeSink};

    #[test]
    fn gpu_camera_rows_match_cpu() {
        if !gpu::available() { return; }
        fn compare(dims: [usize; 3], sparse: bool, label: impl Fn(usize, usize, usize) -> u32) {
            let mut grid = Grid::new([-131072.0, 106496.0, -4096.0], dims, 16.0, 8);
            let mut touched = 0;
            for bz in 0..grid.block_dims[2] {
                for by in 0..grid.block_dims[1] {
                    for bx in 0..grid.block_dims[0] {
                        let i = grid.block_index(bx, by, bz);
                        if sparse && i % 5 == 1 { grid.air[i] = 7; continue; }
                        let cell = (0..512).map(|j| label(bx * 8 + (j & 7), by * 8 + ((j >> 3) & 7), bz * 8 + (j >> 6))).collect();
                        grid.blocks[i] = Some(Block { solid: vec![], cell });
                        touched += 1;
                    }
                }
            }
            let cpu = CameraCells::new(&grid);
            let ticket = Mutex::new(());
            let gpu = CameraCells::from_gpu(&grid, touched, ticket.lock().unwrap()).expect("GPU camera dispatch");
            assert_eq!(gpu.rows, cpu.rows);
            assert_eq!(gpu.choices, cpu.choices);
            assert!(gpu.runs.iter().map(|r| (r.start, r.end)).eq(cpu.runs.iter().map(|r| (r.start, r.end))));
        }
        compare([1, 1, 1], false, |_, _, _| NO_CELL);
        compare([1, 1, 1], false, |_, _, _| 254);
        compare([18, 3, 3], false, |x, y, z| match (y, z) {
            (1, 1) if x < 3 => 254,
            (0, 1) if x >= 6 => if x < 9 { 254 } else { 2 },
            (2, 1) if x >= 6 => if x < 9 { 2 } else { 254 },
            _ => NO_CELL,
        });
        compare([17, 9, 9], false, |x, y, z| match (x, y, z) {
            (4, 4, 4) => 17, (12, 4, 4) => 2, (8, 0, 4) => 9, (8, 4, 0) => 8,
            _ => NO_CELL,
        });
        compare([9, 5, 3], false, |x, y, z| match (x, y, z) {
            (6, 2, 1) => 19, (8, 2, 1) => 0, (7, 1, 1) => 254, (7, 3, 1) => 22, (7, 2, 0) => 29, (7, 2, 2) => 30,
            _ => NO_CELL,
        });
        compare([9, 5, 3], false, |x, y, z| match (x, y, z) {
            (6, 2, 1) | (7, 1, 1) | (7, 2, 2) => 42,
            (8, 2, 1) | (7, 3, 1) => 4, (7, 2, 0) => 0,
            _ => NO_CELL,
        });
        compare([65, 57, 23], true, |x, y, z| {
            let h = x * 347 + y * 733 + z * 439 + x * y * z;
            if h % 11 < 8 { NO_CELL } else { (h % 31) as u32 }
        });
    }

    #[test]
    fn gpu_camera_leaf_admission_and_fallback() {
        let mut grid = Grid::new([-131072.0, 106496.0, -4096.0], [65, 64, 8], 16.0, 8);
        for (i, block) in grid.blocks.iter_mut().enumerate().take(64) {
            *block = Some(Block { solid: vec![], cell: vec![(i % 2) as u32; 512] });
        }
        grid.air.fill(1);
        let mut work = SplitWork::default();
        let ticket = Mutex::new(());
        let distrusted = std::sync::atomic::AtomicBool::new(false);
        let mut compare = |grid: &Grid, count, gpu_enabled, busy| {
            let expected = CameraCells::new(grid);
            let actual = CameraCells::for_leaf(grid, count, gpu_enabled, &mut work, || gpu::camera::try_ticket(&ticket, busy), &distrusted);
            assert_eq!(actual.rows, expected.rows);
            assert_eq!(actual.choices, expected.choices);
            assert!(actual.runs.iter().map(|r| (r.start, r.end)).eq(expected.runs.iter().map(|r| (r.start, r.end))));
            (work.gpu_camera_leaves, work.gpu_camera_blocks, work.gpu_camera_failures, work.gpu_camera_busy_leaves)
        };
        assert_eq!(compare(&grid, 2, false, false), (0, 0, 0, 0));
        assert_eq!(compare(&grid, 256, true, false), (0, 0, 0, 0));
        if !gpu::available() { return; }
        assert_eq!(compare(&grid, 2, true, true), (0, 0, 0, 1));
        // A GPU result naming a cell past `count` falls back to the CPU, and later leaves stay there.
        assert_eq!(compare(&grid, 1, true, false), (0, 0, 1, 1));
        assert_eq!(compare(&grid, 2, true, false), (0, 0, 1, 1));
        distrusted.store(false, Ordering::Relaxed);
        {
            let _other = ticket.lock().unwrap();
            assert_eq!(compare(&grid, 2, true, false), (0, 0, 1, 2));
        }
        let _ = std::panic::catch_unwind(|| {
            let _guard = ticket.lock().unwrap();
            panic!("camera worker stopped");
        });
        assert_eq!(compare(&grid, 2, true, false), (1, 64, 1, 2));
        grid.air[64] = NO_CELL;
        assert_eq!(compare(&grid, 2, true, false), (1, 64, 2, 2));
        grid.air[64] = 1;
        grid.blocks[63] = None;
        assert_eq!(compare(&grid, 2, true, false), (1, 64, 2, 2));
    }

    const IDENTITY: [f32; 12] = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0];

    /// The separating-axis test in its original axis order, the reference
    /// the reordered one must agree with bit for bit.
    fn triangle_overlaps_box_reference(tri: &[Vec3; 3], centre: &Vec3, half: &Vec3) -> bool {
        let v = [sub(&tri[0], centre), sub(&tri[1], centre), sub(&tri[2], centre)];
        let edges = [sub(&v[1], &v[0]), sub(&v[2], &v[1]), sub(&v[0], &v[2])];
        let separated = |axis: &Vec3| {
            let p = [dot(&v[0], axis), dot(&v[1], axis), dot(&v[2], axis)];
            let radius = half[0] * axis[0].abs() + half[1] * axis[1].abs() + half[2] * axis[2].abs();
            p[0].min(p[1]).min(p[2]) > radius || p[0].max(p[1]).max(p[2]) < -radius
        };
        let units = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        for unit in &units {
            for edge in &edges {
                let axis = cross(unit, edge);
                if axis != [0.0; 3] && separated(&axis) {
                    return false;
                }
            }
        }
        if units.iter().any(separated) {
            return false;
        }
        let normal = cross(&edges[0], &edges[1]);
        normal == [0.0; 3] || !separated(&normal)
    }

    /// Byte identity of a real solve across solver changes. Set `UMBRA_SOLVE_SCENE` to a scene file and
    /// `UMBRA_SOLVE_EXPECT` to a `.uvd` that `examples/solve_cell` wrote from it before the change (missing: this
    /// run writes it).
    #[test]
    #[ignore = "set UMBRA_SOLVE_SCENE to a saved .scene and UMBRA_SOLVE_EXPECT to its .uvd"]
    fn saved_scene_solves_to_the_expected_tome() {
        let scene = crate::scene::Scene::decode(&source_vfs::read(std::env::var_os("UMBRA_SOLVE_SCENE").unwrap()).unwrap()).unwrap();
        let expect = std::path::PathBuf::from(std::env::var_os("UMBRA_SOLVE_EXPECT").unwrap());
        let params = SolveParams::default();
        let points = scene.volumes.iter().filter(|v| (0..3).all(|k| v[k] == v[k + 3])).map(|v| [v[0], v[1], v[2]]).collect();
        let reach = Reach { sky: false, points };
        let occupancy = Occupancy::from_scene_on(&scene, &params, false);
        let Solved::Model(model) = solve_occupancy(occupancy, scene_volume(&scene.volumes).unwrap(), &params, &reach) else { panic!("no model") };
        let bytes = crate::umbra_tome::write(&crate::umbra_build::build_from_model(&model).unwrap());
        match source_vfs::read(&expect) {
            Ok(expected) => assert!(bytes == expected, "tome differs from {}", expect.display()),
            Err(_) => std::fs::write(&expect, &bytes).unwrap(),
        }
    }

    #[test]
    fn reordered_box_test_matches_reference() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = |scale: f32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let r = (state >> 40) as f32 / (1u64 << 24) as f32 - 0.5;
            if state & 1 == 0 { (r * 8.0).round() * scale / 4.0 } else { r * scale * 2.0 }
        };
        let (half, mut hits) = ([8.0; 3], 0);
        for _ in 0..200_000 {
            let tri: [Vec3; 3] = std::array::from_fn(|_| std::array::from_fn(|_| next(24.0)));
            let centre = [8.0, -8.0, 24.0].map(|c: f32| c + next(16.0));
            let expected = triangle_overlaps_box_reference(&tri, &centre, &half);
            assert_eq!(triangle_overlaps_box(&tri, &centre, &half), expected, "{tri:?} {centre:?}");
            hits += expected as usize;
        }
        assert!(hits > 10_000, "too few overlaps exercised: {hits}");
    }

    /// The GPU rasterizer against the CPU on lattice-aligned, random, sliver,
    /// axis-aligned and tiny triangles, with and without a footprint.
    #[test]
    fn gpu_occupancy_matches_cpu() {
        if !gpu::available() {
            eprintln!("no GPU adapter: skipped");
            return;
        }
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut unit = move || (next() >> 40) as f32 / (1u64 << 24) as f32 - 0.5;
        let mut triangles = Vec::new();
        for i in 0..30_000 {
            let centre = [[-180_000.0, 95_000.0, 3_000.0], [52_000.0, -61_000.0, -1_500.0], [0.0, 0.0, 0.0]][i % 3];
            let base: Vec3 = std::array::from_fn(|a| centre[a] + (unit() * 12_000.0).round());
            let mut offset = |scale: f32| -> Vec3 { std::array::from_fn(|_| unit() * scale) };
            let mut corner = |scale: f32| -> Vec3 {
                let o = offset(scale);
                std::array::from_fn(|a| base[a] + o[a])
            };
            let tri: [Vec3; 3] = match i % 6 {
                0 => std::array::from_fn(|_| corner(512.0).map(|c| (c / 4.0).round() * 4.0)),
                1 => std::array::from_fn(|_| corner(64.0)),
                2 => {
                    let a = corner(300.0);
                    let b = a.map(|c| f32::from_bits(c.to_bits() + 1));
                    [a, b, corner(300.0)]
                }
                3 => {
                    let mut t: [Vec3; 3] = std::array::from_fn(|_| corner(200.0));
                    let axis = (i / 6) % 3;
                    (0..3).for_each(|k| t[k][axis] = (t[0][axis] / 16.0).round() * 16.0);
                    t
                }
                4 => [[0.0; 3]; 3],
                _ => std::array::from_fn(|_| corner(1500.0)),
            };
            let tri = if i % 6 == 4 { std::array::from_fn(|_| offset(1e-5)) } else { tri };
            triangles.push(tri);
        }
        let params = SolveParams::default();
        for footprint in [None, Some(Aabb { min: [-50_000.0, -80_000.0, f32::NEG_INFINITY], max: [120_000.0, 30_000.0, f32::INFINITY] })] {
            let mut cpu = Occupancy::new(&params, footprint);
            let mut gpu = Occupancy::new(&params, footprint);
            assert!(gpu.use_gpu());
            for tri in &triangles {
                cpu.add_triangle(tri, NO_GATE);
                gpu.add_triangle(tri, NO_GATE);
            }
            cpu.seal();
            gpu.seal();
            assert!(gpu.gpu_stats.triangles > 10_000 && !gpu.gpu_stats.failed, "{:?}", gpu.gpu_stats);
            let (expected, actual) = (cpu.voxels(), gpu.voxels());
            assert!(expected.0.len() > 200_000, "{}", expected.0.len());
            assert!(expected == actual, "GPU voxels differ: {} vs {}", expected.0.len(), actual.0.len());
        }
    }

    #[test]
    fn a_tile_finds_its_part_of_a_surface() {
        let surface: Vec<[i32; 3]> =
            (-6..6).flat_map(|x| (-6..6).flat_map(move |y| (-6..6).map(move |z| [x, y, z]))).filter(|v: &[i32; 3]| (v[0] * 5 + v[1] * 3 + v[2]).rem_euclid(4) != 1).collect();
        for (lo, hi) in [([-2, -3, 1], [3, 1, 4]), ([-9; 3], [9; 3]), ([2, 5, -6], [2, 5, -6]), ([6; 3], [8; 3]), ([-9, 0, 0], [-7, 1, 1])] {
            let expected: Vec<_> = surface.iter().filter(|v| (0..3).all(|a| (lo[a]..=hi[a]).contains(&v[a]))).collect();
            assert_eq!(surface_within(&surface, lo, hi).collect::<Vec<_>>(), expected, "{lo:?} {hi:?}");
        }
    }

    #[test]
    fn gpu_target_surfaces_match_cpu() {
        if !gpu::available() {
            eprintln!("no GPU adapter: skipped");
            return;
        }
        let mut state = 9u32;
        let mut unit = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as f32 / (1u32 << 24) as f32 - 0.5
        };
        let params = SolveParams::default();
        let (mut cpu, mut gpu) = (Occupancy::new(&params, None), Occupancy::new(&params, None));
        assert!(gpu.use_gpu());
        for k in 0..40u32 {
            let scale = [20.0, 300.0, 2000.0][k as usize % 3];
            let centre: Vec3 = std::array::from_fn(|_| unit() * 6000.0);
            let vertices = (0..600).map(|_| std::array::from_fn(|a| centre[a] + unit() * scale)).collect();
            // The last vertex is too close to zero for the GPU, so one triangle stays on the CPU.
            let geometry = Geometry { vertices, triangles: (0..200).map(|t| [t * 3, t * 3 + 1, t * 3 + 2]).collect() };
            let mut instance = instance(k, 0, [INSTANCE_TARGET, INSTANCE_TARGET_OCCLUDER][k as usize % 2]);
            instance.model_index = 0;
            for occupancy in [&mut cpu, &mut gpu] {
                if k % 10 == 9 {
                    let mut part = Occupancy::on(occupancy.voxel, occupancy.block);
                    if occupancy.gpu.is_some() {
                        part.use_gpu();
                    }
                    part.add_instance(&instance, &geometry);
                    occupancy.append(part);
                } else {
                    occupancy.add_instance(&instance, &geometry);
                }
            }
        }
        cpu.seal();
        gpu.seal();
        assert!(gpu.gpu_stats.triangles > 5_000 && !gpu.gpu_stats.failed, "{:?}", gpu.gpu_stats);
        assert!(cpu.objects.iter().all(|o| o.surface.is_some()));
        assert!(cpu.objects == gpu.objects, "surfaces differ");
        assert!(cpu.voxels() == gpu.voxels(), "solid voxels differ");
    }

    #[test]
    fn gpu_tile_face_masks_match_ordered_graph() {
        if !gpu::available() {
            eprintln!("no GPU adapter: skipped");
            return;
        }
        let params = SolveParams::default();
        let mut occupancy = Occupancy::new(&params, None);
        assert!(occupancy.use_gpu());
        let dims = [3, 2, 2];
        let mut coords = Vec::new();
        for bz in 0..2 {
            for by in 0..2 {
                for bx in 0..3 {
                    let b = [bx, by, bz];
                    for z in 0..8 {
                        for y in 0..8 {
                            for x in 0..8 {
                                let solid = match b {
                                    [0, 0, 0] => x == 3,
                                    [1, 1, 0] => true,
                                    [2, 0, 1] => false,
                                    _ => (x + 3 * y + 5 * z) % 7 == 0,
                                };
                                if solid {
                                    occupancy.set_solid([8 * bx + x, 8 * by + y, 8 * bz + z]);
                                }
                            }
                        }
                    }
                    if occupancy.block_bits(b).is_some() { coords.push(b); }
                }
            }
        }
        let mut region = Region {
            dims, count: vec![1; 12], solid: vec![false; 12],
            labels: Some(RegionLabels::new(12, coords.len(), 8, true).unwrap()),
        };
        let faces = region.labels.as_mut().unwrap().faces.as_mut().unwrap();
        let blocks = occupancy.blocks_cells(&coords, params.min_cell_voxels, Some(&mut faces.words), &AtomicU64::new(0));
        for (index, (b, (block, count))) in coords.into_iter().zip(blocks).enumerate() {
            let at = (b[2] * 6 + b[1] * 3 + b[0]) as usize;
            let (cpu, cpu_count) = occupancy.block_cells(b, params.min_cell_voxels);
            assert_eq!(block.cell, cpu.cell);
            assert_eq!(count, cpu_count);
            let faces = region.labels.as_mut().unwrap().faces.as_mut().unwrap();
            faces.index[at] = index as u32;
            let masks = &faces.words[index];
            for (face, &[low, high, rank]) in masks.iter().enumerate() {
                let mut expected_mask = 0u64;
                let mut expected_rank = 0xffff;
                for v in 0..8 {
                    for u in 0..8 {
                        let [x, y, z] = face_voxel(face / 2, face % 2 * 7, u, v);
                        let cell = cpu.cell[x + y * 8 + z * 64];
                        if cell != NO_CELL {
                            expected_mask |= 1 << (v * 8 + u);
                            if expected_rank == 0xffff { expected_rank = cell; }
                            if expected_rank != cell { expected_rank = 0xfffe; }
                        }
                    }
                }
                assert_eq!((low as u64 | ((high as u64) << 32), rank), (expected_mask, expected_rank));
            }
            region.count[at] = count;
            region.solid[at] = true;
            region.labels.as_mut().unwrap().blocks[at] = Some(block);
        }
        for voxels in [[24, 16, 16], [19, 11, 13]] {
            let bounds = Aabb { min: [0.0; 3], max: voxels.map(|n| n as f32 * params.voxel_size) };
            let (grid, count, faces) = leaf_grid_with_faces(&occupancy, bounds, &params, Some((&region, [0; 3])));
            let mut work = TileFaceWork::default();
            let accelerated = tile_graph(&grid, count, &bounds, &faces, &mut work);
            assert!(work.footprints > 0 && work.adjacencies > 0 && work.scanned_windows > 0);
            let expected = tile_graph(&grid, count, &bounds, &[], &mut TileFaceWork::default());
            assert_eq!(accelerated, expected);
        }
    }

    /// GPU block labels against `label_block` on random blocks from nearly
    /// empty to nearly solid, which make pockets of every size.
    #[test]
    fn gpu_block_labels_match_cpu() {
        if !gpu::available() {
            eprintln!("no GPU adapter: skipped");
            return;
        }
        let params = SolveParams::default();
        let mut occupancy = Occupancy::new(&params, None);
        assert!(occupancy.use_gpu());
        let mut state = 0x853C_49E6_748F_EA9Bu64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut blocks = Vec::new();
        for b in 0..40_000i32 {
            let block = [b % 200, b / 200, -3];
            let density = (b % 19) as u64 * 1000 / 19 + 25;
            for z in 0..8 {
                for y in 0..8 {
                    for x in 0..8 {
                        if next() % 1000 < density {
                            occupancy.set_solid([block[0] * 8 + x, block[1] * 8 + y, block[2] * 8 + z]);
                        }
                    }
                }
            }
            if occupancy.slots.contains_key(&block) {
                blocks.push(block);
            }
        }
        for min_cell_voxels in [params.min_cell_voxels, 1, 200] {
            let gpu = occupancy.blocks_cells(&blocks, min_cell_voxels, None, &AtomicU64::new(0));
            let mut cells = 0;
            for (b, (block, count)) in blocks.iter().zip(&gpu) {
                let (expected, expected_count) = occupancy.block_cells(*b, min_cell_voxels);
                assert_eq!((&block.cell, &block.solid, *count), (&expected.cell, &expected.solid, expected_count), "block {b:?}");
                cells += count;
            }
            assert!(cells > 40_000, "{cells}");
        }
    }

    /// A quotient outside the proof's range sends its triangle back to the CPU.
    #[test]
    fn gpu_occupancy_hands_unproven_triangles_to_the_cpu() {
        if !gpu::available() {
            eprintln!("no GPU adapter: skipped");
            return;
        }
        let params = SolveParams { voxel_size: 1024.0, block_size: 8192.0, ..SolveParams::default() };
        let far = 2f32.powi(30);
        let tri = [[0.0, 0.0, far], [5000.0, 0.0, far], [0.0, 5000.0, far - 3000.0]];
        let mut cpu = Occupancy::new(&params, None);
        let mut gpu = Occupancy::new(&params, None);
        assert!(gpu.use_gpu());
        cpu.add_triangle(&tri, NO_GATE);
        gpu.add_triangle(&tri, NO_GATE);
        cpu.seal();
        gpu.seal();
        assert_eq!((gpu.gpu_stats.triangles, gpu.gpu_stats.fallback), (1, 1));
        assert!(!cpu.voxels().0.is_empty());
        assert_eq!(cpu.voxels(), gpu.voxels());
    }

    fn volume(min: Vec3, max: Vec3) -> [f32; 12] {
        [min[0], min[1], min[2], max[0], max[1], max[2], -1.0, 1.0, 1.0, 1.0, -1.0, 0.0]
    }

    fn wall_x(x: f32, y: [f32; 2], z: [f32; 2]) -> Geometry {
        Geometry {
            vertices: vec![[x, y[0], z[0]], [x, y[1], z[0]], [x, y[1], z[1]], [x, y[0], z[1]]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        }
    }

    fn instance(object_id: u32, model_index: u32, flags: u32) -> Instance {
        Instance { object_id, model_index, transform: IDENTITY, flags, vector: [0.0; 3], bounds: [0.0; 6] }
    }

    fn cube(min: Vec3, size: f32) -> Geometry {
        let [x, y, z] = min;
        let s = size;
        Geometry {
            vertices: vec![
                [x, y, z], [x + s, y, z], [x + s, y + s, z], [x, y + s, z],
                [x, y, z + s], [x + s, y, z + s], [x + s, y + s, z + s], [x, y + s, z + s],
            ],
            triangles: vec![
                [0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7], [0, 1, 5], [0, 5, 4],
                [2, 3, 7], [2, 7, 6], [1, 2, 6], [1, 6, 5], [0, 3, 7], [0, 7, 4],
            ],
        }
    }

    fn cuboid(min: Vec3, max: Vec3) -> Geometry {
        let unit = cube([0.0; 3], 1.0);
        Geometry {
            vertices: unit.vertices.iter().map(|v| std::array::from_fn(|a| min[a] + v[a] * (max[a] - min[a]))).collect(),
            triangles: unit.triangles,
        }
    }

    /// A target filling each side of a wall at x = 256 in a 512 room, as
    /// geometries `first` and `first + 1`. Rooms listing the same objects
    /// join across a wall as thin as a quad.
    fn room_targets(first: u32) -> (Vec<Geometry>, Vec<Instance>) {
        (
            vec![cuboid([8.0; 3], [200.0, 504.0, 504.0]), cuboid([312.0, 8.0, 8.0], [504.0; 3])],
            vec![instance(0x10, first, INSTANCE_TARGET), instance(0x11, first + 1, INSTANCE_TARGET)],
        )
    }

    fn locate(model: &VisModel, p: Vec3) -> (u32, Option<u32>) {
        let walk = |mut node: &KdNode| loop {
            match node {
                KdNode::Leaf { cell } => return *cell,
                KdNode::Split { axis, value, low, high } => node = if p[*axis as usize] < *value { low } else { high },
            }
        };
        let tile = walk(&model.top).unwrap();
        (tile, walk(&model.tiles[tile as usize].tree))
    }

    fn reaches(model: &VisModel, from: (u32, u32), to: (u32, u32), gates: bool) -> bool {
        let mut seen = std::collections::HashSet::from([from]);
        let mut stack = vec![from];
        while let Some((tile, cell)) = stack.pop() {
            let cell = &model.tiles[tile as usize].cells[cell as usize];
            let doors = cell.gates.iter().filter(|_| gates).map(|g| (tile, g.cell));
            let next = cell.portals.iter().filter_map(|p| match p.target {
                PortalTarget::Tile { tile, cell } => Some((tile, cell)),
                PortalTarget::Outside => None,
            });
            for n in next.chain(doors) {
                if seen.insert(n) {
                    stack.push(n);
                }
            }
        }
        seen.contains(&to)
    }

    /// Every portal and gate portal has a twin leading back through the same quad or box.
    fn assert_reciprocal(model: &VisModel) {
        for (t, tile) in model.tiles.iter().enumerate() {
            for (c, cell) in tile.cells.iter().enumerate() {
                let here = PortalTarget::Tile { tile: t as u32, cell: c as u32 };
                for p in &cell.portals {
                    let PortalTarget::Tile { tile, cell } = p.target else { continue };
                    let back = &model.tiles[tile as usize].cells[cell as usize];
                    assert!(
                        back.portals.iter().any(|q| q.target == here
                            && q.face == p.face ^ 1
                            && q.plane == p.plane
                            && q.extent == p.extent),
                        "{p:?} from tile {t} cell {c} has no twin"
                    );
                }
                for g in &cell.gates {
                    let back = &tile.cells[g.cell as usize];
                    assert!(back.gates.iter().any(|h| h.cell == c as u32 && h.gate == g.gate && h.bounds == g.bounds));
                }
            }
        }
    }

    #[test]
    fn tile_optimizer_uvd_matches_baseline() {
        let (mut geometries, mut instances) = room_targets(2);
        geometries.splice(0..0, [wall_x(250.0, [0.0, 200.0], [0.0, 512.0]), wall_x(250.0, [328.0, 512.0], [0.0, 512.0])]);
        instances.extend([instance(0x12, 0, INSTANCE_OCCLUDER), instance(0x13, 1, INSTANCE_OCCLUDER)]);
        let scene = Scene { geometries, instances, volumes: vec![volume([0.0; 3], [512.0; 3])] };
        let pool = crate::worker_pool(Some(2));
        for (block_size, block_cells, hash) in [
            (128.0, 64, "979f58528717aca0f71b429f3e8bec45369000787f7ebbdd0b99312b08189411"),
            (64.0, 512, "c48be9543d7d4da86899bd55b34a912018d4b49bc506364b95ac7d9283e93bf4"),
        ] {
            let params = SolveParams { block_size, ..SolveParams::default() };
            let (solved, timing) = pool.install(|| solve_occupancy_profiled(
                Occupancy::from_scene_on(&scene, &params, false),
                Aabb { min: [0.0; 3], max: [512.0; 3] },
                &params,
                &Reach::default(),
            ));
            let Solved::Model(model) = solved else { panic!("fixture has a view volume") };
            let bytes = crate::umbra_tome::write(&crate::umbra_build::build_from_model(&model).unwrap());
            assert_eq!((timing.split_work.input_tiles, timing.split_work.block_cells), (1, block_cells));
            assert_eq!(crate::sha256_hex(&bytes), hash, "{block_size}");
        }
    }

    #[test]
    fn empty_single_tile_is_one_cell_with_six_outside_portals() {
        let scene = Scene { volumes: vec![volume([0.0; 3], [512.0; 3])], ..Scene::default() };
        let model = solve(&scene, &SolveParams::default()).unwrap();
        assert_eq!(model.tiles.len(), 1);
        let tile = &model.tiles[0];
        assert_eq!(tile.cells.len(), 1);
        assert_eq!(tile.tree, KdNode::Leaf { cell: Some(0) });
        let faces: Vec<u8> = tile.cells[0].portals.iter().map(|p| p.face).collect();
        assert_eq!(faces, [0, 1, 2, 3, 4, 5]);
        assert!(tile.cells[0].portals.iter().all(|p| p.target == PortalTarget::Outside
            && p.extent == [[0.0, 512.0], [0.0, 512.0]]));
    }

    #[test]
    fn camera_runs_preserve_voxel_choices_and_weighted_votes_in_partial_ranges() {
        for block in [2, 4] {
            let mut grid = Grid::new([0.0; 3], [3 * block + 1, block + 2, block + 1], 1.0, block);
            for index in 0..grid.blocks.len() {
                grid.air[index] = (index % 7) as u32;
                if index % 3 != 0 {
                    grid.blocks[index] = Some(Block {
                        solid: vec![false; block.pow(3)],
                        cell: (0..block.pow(3)).map(|local| {
                            if (index + local / 3) % 5 == 0 { NO_CELL } else { ((index + local / 3) % 7) as u32 }
                        }).collect(),
                    });
                }
            }
            for merged in [false, true] {
                if merged {
                    grid.merge((0..7).map(|cell| cell / 2).collect());
                }
                let camera = CameraCells::new(&grid);
                assert!(camera.runs.len() < grid.dims.iter().product::<usize>());
                for x0 in 0..grid.dims[0] {
                    for x1 in x0..=grid.dims[0] {
                        let lo = [x0, x0 % grid.dims[1], x0 % grid.dims[2]];
                        let hi = [x1, grid.dims[1], grid.dims[2]];
                        let mut expected = Vec::new();
                        let mut expected_votes = FxHashMap::<u32, usize>::default();
                        for z in lo[2]..hi[2] {
                            for y in lo[1]..hi[1] {
                                for x in x0..x1 {
                                    let cell = grid.cell_at(x, y, z);
                                    let mut choices = Vec::new();
                                    if cell != NO_CELL {
                                        choices.push(cell);
                                    } else {
                                        let at = [x, y, z];
                                        for axis in 0..3 {
                                            for offset in [-1isize, 1] {
                                                let q = at[axis] as isize + offset;
                                                if q < 0 || q as usize >= grid.dims[axis] { continue; }
                                                let mut neighbour = at;
                                                neighbour[axis] = q as usize;
                                                let cell = grid.cell_at(neighbour[0], neighbour[1], neighbour[2]);
                                                if cell != NO_CELL && !choices.contains(&cell) { choices.push(cell); }
                                            }
                                        }
                                    }
                                    for &cell in &choices { *expected_votes.entry(cell).or_default() += 1; }
                                    expected.push(choices);
                                }
                            }
                        }
                        let mut actual = Vec::new();
                        let mut actual_votes = FxHashMap::<u32, usize>::default();
                        camera.scan(lo, hi, |choices, count| {
                            assert!(count > 0);
                            actual.extend(std::iter::repeat_n(choices.to_vec(), count));
                            for &cell in choices { *actual_votes.entry(cell).or_default() += count; }
                            true
                        });
                        assert_eq!(actual, expected, "block={block}, merged={merged}, {lo:?}..{hi:?}");
                        assert_eq!(actual_votes, expected_votes);
                    }
                }
                let mut visits = 0;
                camera.scan([0; 3], grid.dims, |_, _| { visits += 1; false });
                assert_eq!(visits, 1);
            }
        }
    }

    /// [`nearest_cells`] as it scanned every voxel, the reference for the
    /// touched-block scan.
    fn every_voxel_nearest_cells(cells: &[u32], dims: [usize; 3]) -> Vec<(usize, u32)> {
        const UNSEEN: u8 = 0;
        const BESIDE: u8 = 1;
        const INHERITED: u8 = 2;
        let strides = [1, dims[0], dims[0] * dims[1]];
        let neighbours = move |i: usize| {
            let at = [i % dims[0], i / dims[0] % dims[1], i / strides[2]];
            (0..3).flat_map(move |a| {
                let low = (at[a] > 0).then(|| i - strides[a]);
                let high = (at[a] + 1 < dims[a]).then(|| i + strides[a]);
                low.into_iter().chain(high)
            })
        };
        let [nx, ny, nz] = dims;
        let mut state = vec![UNSEEN; cells.len()];
        let mut frontier: Vec<(usize, u32)> = Vec::new();
        let mut i = 0;
        for z in 0..nz {
            for y in 0..ny {
                for x in 0..nx {
                    if cells[i] == NO_CELL {
                        let beside = [
                            (x > 0).then(|| i - 1),
                            (x + 1 < nx).then(|| i + 1),
                            (y > 0).then(|| i - strides[1]),
                            (y + 1 < ny).then(|| i + strides[1]),
                            (z > 0).then(|| i - strides[2]),
                            (z + 1 < nz).then(|| i + strides[2]),
                        ];
                        if let Some(cell) = beside.into_iter().flatten().map(|n| cells[n]).find(|&c| c != NO_CELL) {
                            state[i] = BESIDE;
                            frontier.push((i, cell));
                        }
                    }
                    i += 1;
                }
            }
        }
        let mut inherited = Vec::new();
        let mut next = Vec::new();
        for _ in 1..SOLID_REACH {
            for &(i, cell) in &frontier {
                for n in neighbours(i) {
                    if cells[n] == NO_CELL && state[n] == UNSEEN {
                        state[n] = INHERITED;
                        next.push((n, cell));
                    }
                }
            }
            inherited.extend_from_slice(&next);
            std::mem::swap(&mut frontier, &mut next);
            next.clear();
        }
        inherited.sort_unstable_by_key(|&(voxel, _)| voxel);
        inherited
    }

    #[test]
    fn camera_sparse_runs_match_dense_nearest_choices() {
        for block in [2usize, 4, 8, 16] {
            for pattern in 0..4 {
                let mut grid = Grid::new([0.0; 3], [3 * block + 1, block + 2, block + 1], 1.0, block);
                for index in 0..grid.blocks.len() {
                    grid.air[index] = (index % 3) as u32;
                    if pattern == 1 || (pattern > 1 && index % 3 != 0) {
                        grid.blocks[index] = Some(Block {
                            solid: vec![false; block.pow(3)],
                            cell: (0..block.pow(3)).map(|local| {
                                if pattern < 3 || (local + index) % 19 != 0 { NO_CELL } else { (index % 3) as u32 }
                            }).collect(),
                        });
                    }
                }
                let [nx, ny, nz] = grid.dims;
                let cells: Vec<_> = (0..nz).flat_map(|z| (0..ny).flat_map(move |y| (0..nx).map(move |x| [x, y, z])))
                    .map(|[x, y, z]| grid.cell_at(x, y, z)).collect();
                let inherited = every_voxel_nearest_cells(&cells, grid.dims);
                assert_eq!(nearest_cells(&grid), inherited);
                let camera = CameraCells::new(&grid);
                let mut actual = Vec::new();
                camera.scan([0; 3], grid.dims, |choices, count| {
                    actual.extend(std::iter::repeat_n(choices.to_vec(), count));
                    true
                });
                for (i, &cell) in cells.iter().enumerate() {
                    let mut expected = Vec::new();
                    if cell != NO_CELL {
                        expected.push(cell);
                    } else {
                        let at = [i % nx, i / nx % ny, i / (nx * ny)];
                        for axis in 0..3 {
                            for q in [at[axis].checked_sub(1), (at[axis] + 1 < grid.dims[axis]).then_some(at[axis] + 1)].into_iter().flatten() {
                                let mut n = at;
                                n[axis] = q;
                                let cell = cells[(n[2] * ny + n[1]) * nx + n[0]];
                                if cell != NO_CELL && !expected.contains(&cell) { expected.push(cell); }
                            }
                        }
                        if expected.is_empty() {
                            if let Ok(found) = inherited.binary_search_by_key(&i, |&(voxel, _)| voxel) {
                                expected.push(inherited[found].1);
                            }
                        }
                    }
                    assert_eq!(actual[i], expected, "block={block}, pattern={pattern}, voxel={i}");
                }
            }
        }
    }

    #[test]
    fn nearest_cells_scanning_touched_blocks_match_scanning_every_voxel() {
        let dense = |grid: &Grid| {
            let [nx, ny, nz] = grid.dims;
            (0..nz).flat_map(|z| (0..ny).flat_map(move |y| (0..nx).map(move |x| [x, y, z]))).map(|[x, y, z]| grid.cell_at(x, y, z)).collect::<Vec<u32>>()
        };
        for block in [2, 4] {
            let mut grid = Grid::new([0.0; 3], [3 * block + 1, 2 * block + 2, block + 1], 1.0, block);
            for index in 0..grid.blocks.len() {
                grid.air[index] = (index % 7) as u32;
                if index % 3 == 1 {
                    grid.blocks[index] = Some(Block {
                        solid: vec![false; block.pow(3)],
                        cell: (0..block.pow(3)).map(|local| if index % 6 == 4 || (index + local / 3) % 5 < 3 { NO_CELL } else { ((index + local / 3) % 7) as u32 }).collect(),
                    });
                }
            }
            let cells = dense(&grid);
            assert!(block == 2 || !every_voxel_nearest_cells(&cells, grid.dims).is_empty(), "block {block} has deep solid voxels");
            assert_eq!(nearest_cells(&grid), every_voxel_nearest_cells(&cells, grid.dims), "block {block}");
        }
        let geometries = vec![
            cube([0.0, 0.0, -512.0], 1024.0),
            cube([100.0, 100.0, 520.0], 40.0),
            cube([700.0, 300.0, 512.0], 200.0),
            wall_x(300.0, [0.0, 1024.0], [512.0, 700.0]),
        ];
        let scene = Scene {
            instances: (0..geometries.len() as u32).map(|i| instance(1, i, INSTANCE_OCCLUDER)).collect(),
            geometries,
            volumes: vec![volume([0.0; 3], [1024.0; 3])],
        };
        let params = SolveParams::default();
        let occupancy = Occupancy::from_scene(&scene, &params);
        for max in [[512.0; 3], [1024.0, 512.0, 1024.0]] {
            let (grid, _) = leaf_grid(&occupancy, Aabb { min: [0.0; 3], max }, &params, None);
            let cells = dense(&grid);
            assert_eq!(nearest_cells(&grid), every_voxel_nearest_cells(&cells, grid.dims), "{max:?}");
        }
    }

    #[test]
    fn lazy_joins_and_merges_label_voxels_as_relabelling_them_at_once() {
        let geometries = vec![
            cube([0.0, 0.0, -512.0], 1024.0),
            cube([100.0, 100.0, 520.0], 40.0),
            cube([700.0, 300.0, 600.0], 200.0),
            wall_x(300.0, [0.0, 1024.0], [512.0, 700.0]),
        ];
        let scene = Scene {
            instances: (0..geometries.len() as u32).map(|i| instance(1, i, INSTANCE_OCCLUDER)).collect(),
            geometries,
            volumes: vec![volume([0.0; 3], [1024.0; 3])],
        };
        let params = SolveParams::default();
        let occupancy = Occupancy::from_scene(&scene, &params);
        let grid = |min: Vec3, max: Vec3| leaf_grid(&occupancy, Aabb { min, max }, &params, None);
        let shuffle = |count: u32, seed: u32| -> Vec<u32> { (0..count).map(|c| (c * 7 + seed) % count.max(1) / 2).collect() };
        let ((mut low, low_count), (mut high, high_count)) =
            (grid([0.0, 0.0, 512.0], [512.0, 512.0, 1024.0]), grid([512.0, 0.0, 512.0], [1024.0, 512.0, 1024.0]));
        let (low_merge, high_merge) = (shuffle(low_count, 3), shuffle(high_count, 5));
        let (low_cells, high_cells) = (low_merge.iter().max().unwrap() + 1, high_merge.iter().max().unwrap() + 1);
        let seam = shuffle(low_cells + high_cells, 1);
        let expected: Vec<u32> = (0..low.dims[2])
            .flat_map(|z| (0..low.dims[1]).flat_map(move |y| (0..2 * low.dims[0]).map(move |x| [x, y, z])))
            .map(|[x, y, z]| {
                let (cell, merged, offset) = if x < low.dims[0] {
                    (low.cell_at(x, y, z), &low_merge, 0)
                } else {
                    (high.cell_at(x - low.dims[0], y, z), &high_merge, low_cells)
                };
                if cell == NO_CELL { NO_CELL } else { seam[(merged[cell as usize] + offset) as usize] }
            })
            .collect();
        low.relabel(&low_merge);
        high.relabel(&high_merge);
        let mut joined = join_grids((low, low_cells), (high, high_cells), 0);
        joined.relabel(&seam);
        let [nx, ny, nz] = joined.dims;
        let pending: Vec<u32> =
            (0..nz).flat_map(|z| (0..ny).flat_map(move |y| (0..nx).map(move |x| [x, y, z]))).map(|[x, y, z]| joined.pending_cell_at(x, y, z)).collect();
        assert_eq!(pending, expected);
        joined.resolve();
        let resolved: Vec<u32> =
            (0..nz).flat_map(|z| (0..ny).flat_map(move |y| (0..nx).map(move |x| [x, y, z]))).map(|[x, y, z]| joined.cell_at(x, y, z)).collect();
        assert_eq!(resolved, expected);
        assert!(expected.iter().any(|&c| c == NO_CELL) && expected.iter().any(|&c| c != NO_CELL));
    }

    #[test]
    fn block_face_addressing_matches_voxel_queries_at_partial_edges_and_after_merging() {
        for block in [2, 4, 8] {
            let mut grid = Grid::new([0.0; 3], [2 * block + 1, block + 2, 3 * block - 1], 1.0, block);
            for index in 0..grid.blocks.len() {
                grid.air[index] = (index % 7) as u32;
                if index % 3 != 0 {
                    grid.blocks[index] = Some(Block {
                        solid: vec![false; block.pow(3)],
                        cell: (0..block.pow(3)).map(|local| {
                            if (index + local / 3) % 5 == 0 { NO_CELL } else { ((index + local / 3) % 7) as u32 }
                        }).collect(),
                    });
                }
            }
            for merged in [false, true] {
                if merged {
                    grid.merge((0..7).map(|cell| cell / 2).collect());
                }
                let mut actual = Vec::new();
                block_faces(&grid, None, |axis, layer, low, high, u, v| {
                    for vv in v[0]..v[1] {
                        for uu in u[0]..u[1] {
                            actual.push((axis, layer, low, high, uu, vv));
                        }
                    }
                });
                let mut expected = Vec::new();
                for axis in 0..3 {
                    let [ua, va] = other_axes(axis);
                    for layer in (block..grid.dims[axis]).step_by(block) {
                        for v in 0..grid.dims[va] {
                            for u in 0..grid.dims[ua] {
                                let [x, y, z] = face_voxel(axis, layer - 1, u, v);
                                let low = grid.cell_at(x, y, z);
                                let [x, y, z] = face_voxel(axis, layer, u, v);
                                let high = grid.cell_at(x, y, z);
                                if low != NO_CELL && high != NO_CELL && low != high {
                                    expected.push((axis, layer, low, high, u, v));
                                }
                            }
                        }
                    }
                }
                actual.sort_unstable();
                expected.sort_unstable();
                assert_eq!(actual, expected, "block={block} merged={merged}");
                let count = if merged { 4 } else { 7 };
                let mut expected_boxes = vec![([usize::MAX; 3], [0; 3]); count];
                for z in 0..grid.dims[2] {
                    for y in 0..grid.dims[1] {
                        for x in 0..grid.dims[0] {
                            let cell = grid.cell_at(x, y, z);
                            if cell != NO_CELL {
                                let (lo, hi) = &mut expected_boxes[cell as usize];
                                for (axis, value) in [x, y, z].into_iter().enumerate() {
                                    lo[axis] = lo[axis].min(value);
                                    hi[axis] = hi[axis].max(value + 1);
                                }
                            }
                        }
                    }
                }
                assert_eq!(cell_voxel_boxes(&grid, count as u32), expected_boxes);
            }
        }
    }

    #[test]
    fn retained_label_reservations_exhaust_and_release_their_budget() {
        static BUDGET: AtomicUsize = AtomicUsize::new(0);
        let limit = 8 * std::mem::size_of::<Option<Block>>() + 8 * 8usize.pow(3) * 5;
        let with_faces = limit + RegionFaces::bytes(8, 8);
        assert!(RegionLabels::reserve(8, 8, 8, true, &BUDGET, limit).is_none());
        let retained = RegionLabels::reserve(8, 8, 8, true, &BUDGET, with_faces).unwrap();
        assert_eq!(BUDGET.load(Ordering::Relaxed), with_faces);
        drop(retained);
        let retained = RegionLabels::reserve(8, 8, 8, false, &BUDGET, limit).unwrap();
        assert_eq!(BUDGET.load(Ordering::Relaxed), limit);
        assert!(RegionLabels::reserve(1, 1, 8, false, &BUDGET, limit).is_none());
        drop(retained);
        assert_eq!(BUDGET.load(Ordering::Relaxed), 0);
        drop(RegionLabels::reserve(8, 8, 8, false, &BUDGET, limit).unwrap());
        assert_eq!(BUDGET.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn retained_block_labels_match_relabeling_subregions() {
        let params = SolveParams::default();
        let scene = Scene {
            geometries: vec![cube([-96.0; 3], 48.0), wall_x(128.0, [-128.0, 384.0], [-128.0, 384.0]), wall_x(256.0, [0.0, 128.0], [0.0, 128.0])],
            instances: vec![instance(1, 0, INSTANCE_TARGET_OCCLUDER), instance(2, 1, INSTANCE_TARGET_OCCLUDER), instance(3, 2, INSTANCE_GATE)],
            volumes: Vec::new(),
        };
        let occupancy = Occupancy::from_scene(&scene, &params);
        assert!(RegionLabels::new(MAX_RETAINED_LABEL_BYTES, 0, params.block_voxels(), false).is_none());
        let mut region = Region {
            dims: [4; 3], count: vec![1; 64], solid: vec![false; 64],
            labels: Some(RegionLabels::new(64, 64, params.block_voxels(), false).unwrap()),
        };
        for z in 0..4 {
            for y in 0..4 {
                for x in 0..4 {
                    let world = [x as i32 - 1, y as i32 - 1, z as i32 - 1];
                    if occupancy.block_bits(world).is_some() {
                        let (block, count) = occupancy.block_cells(world, params.min_cell_voxels);
                        let at = (z * 4 + y) * 4 + x;
                        region.labels.as_mut().unwrap().blocks[at] = Some(block);
                        region.solid[at] = true;
                        region.count[at] = count;
                    }
                }
            }
        }
        for (lo, hi) in [([0; 3], [4; 3]), ([0; 3], [2, 4, 4]), ([2, 0, 0], [4; 3]), ([1; 3], [3; 3])] {
            let bounds = Aabb { min: lo.map(|v| (v as f32 - 1.0) * 128.0), max: hi.map(|v| (v as f32 - 1.0) * 128.0) };
            let (expected, expected_count) = leaf_grid(&occupancy, bounds, &params, None);
            let retained = region.labels.take();
            region.labels = RegionLabels::reserve(64, 64, params.block_voxels(), false, &RETAINED_LABEL_BYTES, 0);
            assert!(region.labels.is_none());
            let (fallback, fallback_count) = leaf_grid(&occupancy, bounds, &params, Some((&region, lo)));
            assert_eq!(fallback_count, expected_count);
            assert_eq!(cell_voxel_boxes(&fallback, fallback_count), cell_voxel_boxes(&expected, expected_count));
            region.labels = retained;
            let (actual, actual_count) = leaf_grid(&occupancy, bounds, &params, Some((&region, lo)));
            assert_eq!(actual_count, expected_count);
            assert_eq!(actual.gate_voxels, expected.gate_voxels);
            assert_eq!(cell_voxel_boxes(&actual, actual_count), cell_voxel_boxes(&expected, expected_count));
            for z in 0..actual.dims[2] {
                for y in 0..actual.dims[1] {
                    for x in 0..actual.dims[0] {
                        assert_eq!(actual.cell_at(x, y, z), expected.cell_at(x, y, z));
                        assert_eq!(fallback.cell_at(x, y, z), expected.cell_at(x, y, z));
                    }
                }
            }
        }
    }

    #[test]
    fn a_wall_separates_cells_and_a_hole_in_it_is_their_portal() {
        let (targets, target_instances) = room_targets(1);
        let solid = Scene {
            geometries: [vec![wall_x(256.0, [0.0, 512.0], [0.0, 512.0])], targets].concat(),
            instances: [vec![instance(1, 0, INSTANCE_OCCLUDER)], target_instances].concat(),
            volumes: vec![volume([0.0; 3], [512.0; 3])],
        };
        let model = solve(&solid, &SolveParams::default()).unwrap();
        let (west, east) = (locate(&model, [100.0, 256.0, 256.0]), locate(&model, [400.0, 256.0, 256.0]));
        let (west, east) = ((west.0, west.1.unwrap()), (east.0, east.1.unwrap()));
        assert!(!reaches(&model, west, east, true));

        // Same wall as four panels leaving a 128-unit square hole in the middle:
        // a doorway, which keeps the rooms apart as cells but links them.
        let panels = [
            wall_x(256.0, [0.0, 512.0], [0.0, 192.0]),
            wall_x(256.0, [0.0, 512.0], [320.0, 512.0]),
            wall_x(256.0, [0.0, 192.0], [192.0, 320.0]),
            wall_x(256.0, [320.0, 512.0], [192.0, 320.0]),
        ];
        let (targets, target_instances) = room_targets(4);
        let holed = Scene {
            geometries: [panels.to_vec(), targets].concat(),
            instances: [(0..4).map(|i| instance(1, i, INSTANCE_OCCLUDER)).collect(), target_instances].concat(),
            volumes: vec![volume([0.0; 3], [512.0; 3])],
        };
        let model = solve(&holed, &SolveParams::default()).unwrap();
        let (west, east) = (locate(&model, [100.0, 100.0, 100.0]), locate(&model, [400.0, 100.0, 100.0]));
        let (west, east) = ((west.0, west.1.unwrap()), (east.0, east.1.unwrap()));
        assert_ne!(west, east);
        assert!(reaches(&model, west, east, false));
        let through_wall: Vec<&Portal> = model.tiles[0]
            .cells
            .iter()
            .flat_map(|c| &c.portals)
            .filter(|p| p.face >> 1 == 0 && p.plane == 256.0)
            .collect();
        assert!(!through_wall.is_empty());
        for p in through_wall {
            assert!(p.extent.iter().all(|e| e[0] >= 192.0 && e[1] <= 320.0), "{p:?} is not in the hole");
        }
    }

    /// CK's exact-contact voxels (HOW_PREVIS_WORKS.md, 2.2): a slab x
    /// 256..272 is solid 240..288, three voxels; a face off the grid, even by
    /// a hair, marks one voxel.
    #[test]
    fn faces_on_voxel_boundaries_mark_both_sides() {
        let params = SolveParams::default();
        let mut occupancy = Occupancy::new(&params, None);
        occupancy.add_instance(&instance(1, 0, INSTANCE_OCCLUDER), &wall_x(256.0, [0.0, 64.0], [0.0, 64.0]));
        occupancy.add_instance(&instance(2, 0, INSTANCE_OCCLUDER), &wall_x(132.0, [0.0, 64.0], [0.0, 64.0]));
        occupancy.add_instance(&instance(3, 0, INSTANCE_OCCLUDER), &wall_x(320.05, [0.0, 64.0], [0.0, 64.0]));
        assert!(occupancy.is_solid([15, 1, 1]) && occupancy.is_solid([16, 1, 1]), "on the grid");
        assert!(occupancy.is_solid([8, 1, 1]) && !occupancy.is_solid([7, 1, 1]) && !occupancy.is_solid([9, 1, 1]), "off it");
        assert!(occupancy.is_solid([20, 1, 1]) && !occupancy.is_solid([19, 1, 1]), "0.05 off it");

        let scene = Scene {
            geometries: vec![cuboid([256.0, 0.0, 0.0], [272.0, 512.0, 512.0])],
            instances: vec![instance(1, 0, INSTANCE_TARGET_OCCLUDER)],
            volumes: vec![volume([0.0; 3], [512.0; 3])],
        };
        let model = solve(&scene, &params).unwrap();
        let bounds = |p: Vec3| {
            let (tile, cell) = locate(&model, p);
            model.tiles[tile as usize].cells[cell.unwrap() as usize].bounds
        };
        let (west, east) = (bounds([100.0, 256.0, 256.0]), bounds([400.0, 256.0, 256.0]));
        assert_eq!((west.max[0], east.min[0]), (240.0, 288.0));
    }

    /// Leaf cards voxelize into pockets; CK's optimizer merges the open
    /// space through them, so a camera among them starts in a big cell
    /// (the Point Lookout canopy, HOW_PREVIS_WORKS.md, 9.4).
    #[test]
    fn open_space_among_leaf_cards_stays_large() {
        let mut seed = 12345u32;
        let mut next = |range: f32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32 * range
        };
        let mut cards = Vec::new();
        for _ in 0..80 {
            let (size, at) = (48.0 + next(48.0), [next(464.0), next(464.0), next(464.0)]);
            let card = wall_x(0.0, [0.0, size], [0.0, size]);
            let turn = (next(3.0) as usize).min(2);
            let vertices = card.vertices.iter().map(|v| std::array::from_fn(|a| at[a] + v[(a + 3 - turn) % 3])).collect();
            cards.push(Geometry { vertices, triangles: card.triangles });
        }
        let scene = Scene {
            instances: (0..cards.len() as u32).map(|i| instance(1 + i, i, INSTANCE_TARGET_OCCLUDER)).collect(),
            geometries: cards,
            volumes: vec![volume([0.0; 3], [512.0; 3])],
        };
        let model = solve(&scene, &SolveParams::default()).unwrap();
        let cells = model.tiles[0].cells.len();
        // CK gave 16 cells for its 80-card cloud.
        assert!(cells <= 24, "{cells} cells");
        assert_reciprocal(&model);
    }

    #[test]
    fn neighbouring_tiles_get_reciprocal_portals() {
        // A small occluder, and a cell budget of one, force the volume into two tiles.
        let scene = Scene {
            geometries: vec![cube([100.0; 3], 20.0)],
            instances: vec![instance(1, 0, INSTANCE_OCCLUDER)],
            volumes: vec![volume([0.0; 3], [1024.0, 512.0, 512.0])],
        };
        let one_cell = SolveParams { max_tile_cells: 1, ..SolveParams::default() };
        let model = solve(&scene, &one_cell).unwrap();
        assert_eq!(model.tiles.len(), 2);
        assert_eq!(model.tiles[1].tree, KdNode::Leaf { cell: Some(0) });
        assert!(matches!(&model.top, KdNode::Split { axis: 0, value, low, high }
            if *value == 512.0 && **low == KdNode::Leaf { cell: Some(0) } && **high == KdNode::Leaf { cell: Some(1) }));
        let east: Vec<&Portal> = model.tiles[0]
            .cells
            .iter()
            .flat_map(|c| &c.portals)
            .filter(|p| p.target == PortalTarget::Tile { tile: 1, cell: 0 })
            .collect();
        assert!(!east.is_empty() && east.iter().all(|p| p.face == 1 && p.plane == 512.0));
        assert_reciprocal(&model);

        let straddling = Scene { geometries: vec![cube([500.0, 100.0, 100.0], 20.0)], ..scene };
        let model = solve(&straddling, &one_cell).unwrap();
        assert!(model.tiles.len() > 1);
        assert_reciprocal(&model);
    }

    #[test]
    fn a_target_whose_box_reaches_through_a_wall_is_listed_only_beside_its_surface() {
        // A slanted plate leans on the wall at x = 256 from the room east of it. Its box, grown by the list margin,
        // reaches the room west of the wall; its triangle only touches the wall and the room east of it.
        let plate = Geometry {
            vertices: vec![[262.0, 240.0, 240.0], [300.0, 272.0, 240.0], [300.0, 240.0, 272.0]],
            triangles: vec![[0, 1, 2]],
        };
        let solved = |flags: u32| {
            let scene = Scene {
                geometries: vec![wall_x(256.0, [0.0, 512.0], [0.0, 512.0]), plate.clone()],
                instances: vec![instance(1, 0, INSTANCE_OCCLUDER), instance(0x1234, 1, flags)],
                volumes: vec![volume([0.0; 3], [512.0; 3])],
            };
            solve(&scene, &SolveParams::default()).unwrap()
        };
        let listed = |model: &VisModel, p: Vec3| {
            let (tile, cell) = locate(model, p);
            model.tiles[tile as usize].cells[cell.unwrap() as usize].objects.contains(&0)
        };
        let model = solved(INSTANCE_TARGET);
        assert!(model.objects[0].surface.is_some());
        assert!(listed(&model, [400.0, 256.0, 256.0]));
        assert!(!listed(&model, [100.0, 256.0, 256.0]));
        // A billboard's stand-in is not drawn where its triangles are: it keeps every cell near its box.
        let model = solved(INSTANCE_TARGET | INSTANCE_BOX_LISTED);
        assert!(model.objects[0].surface.is_none());
        assert!(listed(&model, [400.0, 256.0, 256.0]));
        assert!(listed(&model, [100.0, 256.0, 256.0]));
        // A shadow-only shape keeps its box in the tome, which the sun's query reads, and no cell shows it.
        let model = solved(INSTANCE_TARGET | INSTANCE_UNLISTED);
        assert_eq!(model.objects.iter().map(|o| o.user_id).collect::<Vec<_>>(), [0x1234]);
        assert!(model.tiles.iter().flat_map(|t| &t.cells).all(|c| c.objects.is_empty()));
    }

    #[test]
    fn streamed_occupancy_matches_its_scene_and_every_touched_voxel() {
        let params = SolveParams::default();
        let (angle_sin, angle_cos) = 0.5f32.sin_cos();
        let turned = [angle_cos, -angle_sin, 0.0, -37.5, angle_sin, angle_cos, 0.0, 210.25, 0.0, 0.0, 1.0, -3.0];
        let moved = [1.0, 0.0, 0.0, 200.0, 0.0, 1.0, 0.0, -20.0, 0.0, 0.0, 1.0, 64.0];
        let sliver = Geometry { vertices: vec![[3.0, 5.0, 7.0], [250.0, 40.0, 180.0], [60.0, 230.0, 90.5]], triangles: vec![[0, 1, 2]] };
        let reference = |object_id, geometry: Geometry, transform, flags| Scene {
            geometries: vec![geometry],
            instances: vec![Instance { transform, ..instance(object_id, 0, flags) }],
            volumes: Vec::new(),
        };
        let mut streamed = OccupancySink::new(&params, None);
        let mut builder = SceneBuilder::default();
        let mut sink = TeeSink(&mut streamed, &mut builder);
        sink.pooled("box", reference(1, cube([0.0; 3], 40.0), IDENTITY, INSTANCE_TARGET_OCCLUDER));
        sink.pooled("box", reference(2, cube([0.0; 3], 99.0), moved, INSTANCE_TARGET_OCCLUDER));
        sink.pooled("sliver", reference(3, sliver, turned, INSTANCE_TARGET_OCCLUDER));
        sink.pooled("door", reference(0xFE00_0001, wall_x(130.5, [-20.0, 60.0], [0.0, 90.0]), turned, INSTANCE_GATE));
        sink.combined((cube([300.0; 3], 50.0), IDENTITY, INSTANCE_TARGET_OCCLUDER));
        sink.discard_combined();
        sink.combined((wall_x(-60.25, [0.0, 300.0], [-40.0, 200.0]), moved, INSTANCE_TARGET_OCCLUDER));
        sink.combined((cube([10.0, 400.0, 5.0], 30.0), IDENTITY, INSTANCE_TARGET));
        sink.commit_combined(false, &|index| MODEL_ID_BASE + index as u32);
        sink.combined((cube([150.0, -90.0, 0.0], 45.0), turned, INSTANCE_TARGET_OCCLUDER));
        sink.commit_combined(true, &|index| MODEL_ID_BASE + 100 + index as u32);
        let streamed = streamed.finish();
        let scene = builder.finish(volume([0.0; 3], [512.0; 3]));
        let read = Occupancy::from_scene(&scene, &params);
        assert_eq!(streamed.voxels(), read.voxels());
        assert_eq!(streamed.objects, read.objects);
        assert_eq!(streamed.gates, read.gates);
        assert_eq!(streamed.z_range, read.z_range);

        let mut triangles = Vec::new();
        for instance in scene.instances.iter().filter(|i| i.flags & (INSTANCE_OCCLUDER | INSTANCE_GATE) != 0) {
            let geometry = &scene.geometries[instance.model_index as usize];
            let gate = read.gates.iter().position(|&g| g == instance.object_id && instance.flags & INSTANCE_GATE != 0);
            for t in &geometry.triangles {
                let tri = t.map(|v| transform_point(&instance.transform, &geometry.vertices[v as usize]));
                triangles.push((tri, gate.map_or(NO_GATE, |g| g as u32)));
            }
        }
        let (mut solid, mut gate_voxels) = (Vec::new(), Vec::new());
        let (voxel, half) = (params.voxel_size, params.voxel_size / 2.0);
        for z in -8..20 {
            for y in -12..36 {
                for x in -12..30 {
                    let at = [x, y, z];
                    let centre = at.map(|i| i as f32 * voxel + half);
                    // A touch on any of the voxel's faces counts, as in CK.
                    let touching: Vec<u32> = triangles
                        .iter()
                        .filter(|(tri, _)| triangle_overlaps_box(tri, &centre, &[half; 3]))
                        .map(|t| t.1)
                        .collect();
                    if !touching.is_empty() {
                        solid.push([x, y, z]);
                    }
                    if !touching.contains(&NO_GATE) {
                        gate_voxels.extend(touching.into_iter().map(|g| ([x, y, z], g)));
                    }
                }
            }
        }
        solid.sort_unstable();
        gate_voxels.sort_unstable();
        gate_voxels.dedup();
        assert!(!gate_voxels.is_empty());
        assert_eq!(read.voxels(), (solid, gate_voxels));
    }

    #[test]
    fn a_camera_in_a_surface_voxel_starts_in_a_cell_beside_it() {
        let geometries = vec![
            cube([100.0; 3], 40.0),
            cube([150.0, 120.0, 90.0], 30.0),
            cube([96.0, 300.0, 40.0], 20.0),
            wall_x(300.0, [0.0, 512.0], [0.0, 200.0]),
        ];
        let scene = Scene {
            instances: (0..geometries.len() as u32).map(|i| instance(1, i, INSTANCE_OCCLUDER)).collect(),
            geometries,
            volumes: vec![volume([0.0; 3], [512.0; 3])],
        };
        let bounds = Aabb { min: [0.0; 3], max: [512.0; 3] };
        let params = SolveParams::default();
        let (sub, _) = leaf_grid(&Occupancy::from_scene(&scene, &params), bounds, &params, None);
        let cameras = CameraCells::new(&sub);
        let tree = build_tree(&cameras, bounds.min, bounds.max, params.min_tree_leaf);
        let mut surface = 0;
        let mut voxels = Vec::new();
        cameras.scan([0; 3], sub.dims, |choices, count| {
            voxels.extend(std::iter::repeat_n(choices.to_vec(), count));
            true
        });
        for (index, choices) in voxels.iter().enumerate() {
            if choices.is_empty() {
                continue;
            }
            let at = [index % sub.dims[0], index / sub.dims[0] % sub.dims[1], index / (sub.dims[0] * sub.dims[1])];
            surface += usize::from(sub.cell_at(at[0], at[1], at[2]) == NO_CELL);
            let centre: Vec3 = std::array::from_fn(|a| (at[a] as f32 + 0.5) * sub.voxel);
            let mut node = &tree;
            let cell = loop {
                match node {
                    KdNode::Leaf { cell } => break cell.unwrap(),
                    KdNode::Split { axis, value, low, high } => node = if centre[*axis as usize] < *value { low } else { high },
                }
            };
            assert!(choices.contains(&cell), "voxel {at:?} starts in cell {cell}, not one of {choices:?}");
        }
        assert!(surface > 0);
    }

    #[test]
    fn a_closed_door_parts_cells_that_a_gate_portal_joins() {
        let mut geometries = vec![
            wall_x(256.0, [0.0, 512.0], [192.0, 512.0]),
            wall_x(256.0, [0.0, 192.0], [0.0, 192.0]),
            wall_x(256.0, [320.0, 512.0], [0.0, 192.0]),
        ];
        let mut instances: Vec<Instance> = (0..3).map(|i| instance(1, i, INSTANCE_OCCLUDER)).collect();
        geometries.push(wall_x(256.0, [192.0, 320.0], [0.0, 192.0]));
        instances.push(instance(0xFE00_0ABC, 3, INSTANCE_GATE));
        let scene = Scene { geometries, instances, volumes: vec![volume([0.0; 3], [512.0; 3])] };
        let model = solve(&scene, &SolveParams::default()).unwrap();
        assert_eq!(model.gates, vec![0xFE00_0ABC]);
        let (west, east) = (locate(&model, [100.0, 256.0, 100.0]), locate(&model, [400.0, 256.0, 100.0]));
        let (west, east) = ((west.0, west.1.unwrap()), (east.0, east.1.unwrap()));
        assert!(!reaches(&model, west, east, false), "only the door joins the rooms");
        assert!(reaches(&model, west, east, true));
        let gates: Vec<&GatePortal> = model.tiles.iter().flat_map(|t| &t.cells).flat_map(|c| &c.gates).collect();
        assert!(!gates.is_empty());
        for g in gates {
            assert_eq!(g.gate, 0);
            let b = g.bounds;
            assert!(b.min[0] >= 224.0 && b.max[0] <= 288.0 && b.min[1] >= 176.0 && b.max[1] <= 336.0, "{b:?}");
        }
        assert_reciprocal(&model);
    }

    #[test]
    fn a_door_dipping_below_the_floor_joins_no_void_under_it_to_the_room() {
        // Vault111Cryo: a door's run of voxels from just under the floor up into the room joined the void below the
        // floor to the room, and the open door let the walk run on under the floor.
        let floor = Geometry {
            vertices: vec![[0.0, 0.0, 128.0], [512.0, 0.0, 128.0], [512.0, 512.0, 128.0], [0.0, 512.0, 128.0]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        };
        let scene = Scene {
            geometries: vec![floor, cuboid([248.0, 192.0, 120.0], [264.0, 320.0, 200.0])],
            instances: vec![instance(1, 0, INSTANCE_OCCLUDER), instance(0xFE00_0ABC, 1, INSTANCE_GATE)],
            volumes: vec![volume([0.0; 3], [512.0; 3])],
        };
        let model = solve(&scene, &SolveParams::default()).unwrap();
        let (under, room) = (locate(&model, [100.0, 100.0, 50.0]), locate(&model, [100.0, 100.0, 300.0]));
        let (under, room) = ((under.0, under.1.unwrap()), (room.0, room.1.unwrap()));
        assert!(!reaches(&model, under, room, true), "the open door leads under the floor");
        assert_reciprocal(&model);
    }

    #[test]
    fn a_footprint_keeps_only_its_voxels_but_every_target() {
        let footprint = Aabb { min: [f32::NEG_INFINITY, f32::NEG_INFINITY, 0.0], max: [f32::INFINITY, f32::INFINITY, 64.0] };
        let mut occupancy = Occupancy::new(&SolveParams::default(), Some(footprint));
        let wall = wall_x(8.0, [0.0, 32.0], [-200.0, 200.0]);
        occupancy.add_instance(&instance(1, 0, INSTANCE_TARGET_OCCLUDER), &wall);
        let solid_at = |occupancy: &mut Occupancy, z: i32| occupancy.is_solid([0, 1, z]);
        assert!((0..4).all(|z| solid_at(&mut occupancy, z)), "inside the footprint");
        assert!(!solid_at(&mut occupancy, -1) && !solid_at(&mut occupancy, 4), "above and below it");
        assert_eq!((occupancy.objects[0].bounds.min[2], occupancy.objects[0].bounds.max[2]), (-200.0, 200.0));
    }

    #[test]
    fn cells_sealed_from_the_camera_collapse_into_one_per_tile() {
        let scene = Scene {
            geometries: vec![cube([256.0; 3], 1536.0)],
            instances: vec![instance(1, 0, INSTANCE_TARGET_OCCLUDER)],
            volumes: vec![volume([0.0; 3], [2048.0; 3])],
        };
        let params = SolveParams::default();
        let solve_with = |reach: &Reach| {
            let occupancy = Occupancy::from_scene(&scene, &params);
            let Solved::Model(model) = solve_occupancy(occupancy, scene_volume(&scene.volumes).unwrap(), &params, reach) else {
                panic!("no model");
            };
            model
        };
        let inside = |c: &Cell| (0..3).all(|a| c.bounds.min[a] >= 256.0 && c.bounds.max[a] <= 1792.0);
        let most_inside = |m: &VisModel| m.tiles.iter().map(|t| t.cells.iter().filter(|c| inside(c)).count()).max().unwrap();
        let cells = |m: &VisModel| m.tiles.iter().map(|t| t.cells.len()).sum::<usize>();

        let open = solve_with(&Reach::default());
        let sky = solve_with(&Reach { sky: true, points: Vec::new() });
        assert_eq!(most_inside(&sky), 1);
        assert!(cells(&sky) <= cells(&open));
        assert_reciprocal(&sky);

        let points = vec![[1024.0; 3]];
        let inner = solve_with(&Reach { sky: false, points: points.clone() });
        assert_eq!(most_inside(&inner), most_inside(&open), "an interior keeps what its points reach in full");
        assert_eq!(most_inside(&solve_with(&Reach { sky: true, points })), 1, "under the sky it is one cell per tile");
    }

    #[test]
    fn space_under_a_lid_stays_only_where_someone_can_stand_in_it() {
        let scene = Scene {
            geometries: vec![cuboid([0.0, 0.0, 512.0], [1024.0, 1024.0, 544.0])],
            instances: vec![instance(1, 0, INSTANCE_TARGET_OCCLUDER)],
            volumes: vec![volume([0.0; 3], [1024.0; 3])],
        };
        let params = SolveParams::default();
        let open_to_the_side = |points: Vec<Vec3>| {
            let occupancy = Occupancy::from_scene(&scene, &params);
            let Solved::Model(model) = solve_occupancy(occupancy, scene_volume(&scene.volumes).unwrap(), &params, &Reach { sky: true, points })
            else {
                panic!("no model");
            };
            assert_reciprocal(&model);
            let (tile, cell) = locate(&model, [8.0, 512.0, 256.0]);
            let portals = &model.tiles[tile as usize].cells[cell.unwrap() as usize].portals;
            // Extents run over y and z here; the open cell above the lid has side portals of its own.
            portals.iter().any(|p| p.face == 0 && p.target == PortalTarget::Outside && p.extent[1][0] < 512.0)
        };
        assert!(open_to_the_side(vec![[512.0, 512.0, 256.0]]));
        assert!(!open_to_the_side(Vec::new()));
    }

    fn sky_reached(model: &VisModel) -> std::collections::HashSet<(u32, u32)> {
        let mut seen = std::collections::HashSet::new();
        for (t, tile) in model.tiles.iter().enumerate() {
            for (c, cell) in tile.cells.iter().enumerate() {
                if cell.portals.iter().any(|p| p.face == 5 && p.target == PortalTarget::Outside) {
                    let from = (t as u32, c as u32);
                    seen.extend(model.tiles.iter().enumerate().flat_map(|(tt, tile)| {
                        (0..tile.cells.len() as u32).map(move |cc| (tt as u32, cc))
                    }).filter(|&to| reaches(model, from, to, true)));
                    return seen;
                }
            }
        }
        seen
    }

    /// CK drops unreachable space: a camera anywhere inside a closed cube
    /// starts in a cell outside it (HOW_PREVIS_WORKS.md, 2.5).
    #[test]
    fn a_camera_inside_a_closed_mesh_starts_in_the_space_around_it() {
        let scene = Scene {
            geometries: vec![cube([192.0, 192.0, 64.0], 128.0)],
            instances: vec![instance(1, 0, INSTANCE_TARGET_OCCLUDER)],
            volumes: vec![volume([0.0; 3], [512.0; 3])],
        };
        let params = SolveParams::default();
        let occupancy = Occupancy::from_scene(&scene, &params);
        let Solved::Model(model) = solve_occupancy(occupancy, scene_volume(&scene.volumes).unwrap(), &params, &Reach { sky: true, points: Vec::new() })
        else {
            panic!("no model");
        };
        let reached = sky_reached(&model);
        for p in [[256.0, 256.0, 128.0], [194.0, 256.0, 128.0], [256.0, 256.0, 190.0], [192.5, 200.0, 70.0]] {
            let (tile, cell) = locate(&model, p);
            let cell = cell.unwrap_or_else(|| panic!("{p:?} has no cell"));
            assert!(reached.contains(&(tile, cell)), "{p:?} starts in sealed cell {cell}");
        }
        assert!(model.tiles.iter().any(|t| t.cells.iter().any(|c| c.objects.contains(&0))));
    }

    /// Point Lookout 000096D6: a camera 0.5 units inside a tile, in a rock
    /// surface voxelized two voxels deep, found no cell and the runtime culled
    /// everything.
    #[test]
    fn solid_voxels_near_open_space_accept_a_cell_and_deep_ones_any() {
        let mut grid = Grid::new([0.0; 3], [16, 16, 16], 16.0, 16);
        let mut block = Block { solid: vec![false; 16 * 16 * 16], cell: vec![NO_CELL; 16 * 16 * 16] };
        for z in 0..16 {
            for y in 0..16 {
                for x in 2..14 {
                    block.solid[(z * 16 + y) * 16 + x] = true;
                }
            }
        }
        grid.blocks[0] = Some(block);
        assert_eq!(label_cells(&mut grid, 1), 2);
        let camera = CameraCells::new(&grid);
        let accepted = |x: usize| {
            let mut out = Vec::new();
            camera.scan([x, 8, 8], [x + 1, 9, 9], |choices, _| {
                out.extend_from_slice(choices);
                true
            });
            out
        };
        assert_eq!(accepted(2).len(), 1, "a surface voxel takes its open neighbour's cell");
        assert_eq!(accepted(3), accepted(2), "one voxel deeper still has the nearest cell");
        assert_eq!(accepted(2 + SOLID_REACH - 1), accepted(2));
        assert!(accepted(8).is_empty(), "deep solid stays unconstrained");
    }

    #[test]
    fn sorted_pair_spans_match_a_map_of_grown_spans() {
        let mut map: std::collections::BTreeMap<(u32, u32), Option<[usize; 4]>> = std::collections::BTreeMap::new();
        let mut spans = Vec::new();
        for i in 0..2000usize {
            let key = (((i * i) % 7) as u32, ((i * 3 + i / 9) % 5) as u32);
            let (u, v) = ((i * 13) % 32, (i * 29) % 32);
            grow_span(map.entry(key).or_default(), u, v);
            add_pair_span(&mut spans, key, [u, u + 1, v, v + 1]);
        }
        let expected: Vec<_> = map.into_iter().map(|(key, span)| (key, span.unwrap())).collect();
        assert_eq!(sorted_pair_spans(spans), expected);
    }

    #[test]
    fn block_portals_merge_quads_of_a_key_in_key_order() {
        let geometries = vec![cube([0.0, 0.0, -512.0], 1024.0), cube([100.0, 100.0, 520.0], 40.0), wall_x(300.0, [0.0, 1024.0], [512.0, 700.0])];
        let scene = Scene {
            instances: (0..geometries.len() as u32).map(|i| instance(1, i, INSTANCE_OCCLUDER)).collect(),
            geometries,
            volumes: vec![volume([0.0; 3], [1024.0; 3])],
        };
        let params = SolveParams::default();
        let occupancy = Occupancy::from_scene(&scene, &params);
        let bounds = Aabb { min: [0.0, 0.0, 512.0], max: [1024.0, 512.0, 1024.0] };
        let (grid, _) = leaf_grid(&occupancy, bounds, &params, None);
        let mut map: std::collections::BTreeMap<(usize, usize, u32, u32), [f32; 4]> = std::collections::BTreeMap::new();
        block_faces(&grid, None, |axis, layer, low, high, u, v| {
            let [ua, va] = other_axes(axis);
            let quad = [
                grid.origin[ua] + u[0] as f32 * grid.voxel,
                (grid.origin[ua] + u[1] as f32 * grid.voxel).min(bounds.max[ua]),
                grid.origin[va] + v[0] as f32 * grid.voxel,
                (grid.origin[va] + v[1] as f32 * grid.voxel).min(bounds.max[va]),
            ];
            map.entry((axis, layer, low, high)).and_modify(|q| grow(q, &quad)).or_insert(quad);
        });
        let expected: Vec<_> = map.into_iter().map(|((axis, layer, low, high), quad)| (axis, grid.origin[axis] + layer as f32 * grid.voxel, low, high, quad)).collect();
        assert!(expected.len() > 10);
        assert_eq!(block_portals(&grid, &bounds), expected);
    }

    #[test]
    fn setting_leaves_joins_siblings_as_an_identity_remap_does() {
        fn tree(depth: u32, next: &mut u32) -> KdNode {
            if depth == 0 {
                *next += 1;
                return KdNode::Leaf { cell: Some(*next) };
            }
            let (low, high) = (tree(depth - 1, next), tree(depth - 1, next));
            KdNode::Split { axis: (depth % 3) as u8, value: depth as f32, low: Box::new(low), high: Box::new(high) }
        }
        for seed in 0..20u32 {
            let cells: Vec<Option<u32>> = (0..64u32).map(|i| (i * 7 + seed) % 11).map(|c| (c != 0).then_some(c % (seed % 4 + 1))).collect();
            let (mut fused, mut separate) = (tree(6, &mut 0), tree(6, &mut 0));
            set_leaves(&mut fused, &mut 0, &cells);
            fn plain(node: &mut KdNode, next: &mut usize, cells: &[Option<u32>]) {
                match node {
                    KdNode::Leaf { cell } => {
                        *cell = cells[*next];
                        *next += 1;
                    }
                    KdNode::Split { low, high, .. } => {
                        plain(low, next, cells);
                        plain(high, next, cells);
                    }
                }
            }
            plain(&mut separate, &mut 0, &cells);
            remap_tree(&mut separate, &(0..8).collect::<Vec<u32>>());
            assert_eq!(fused, separate, "seed {seed}");
        }
    }

    #[test]
    fn every_point_resolves_to_a_cell_that_contains_it() {
        // 3.75 tiles wide with an occluder in every block: one 1920-wide tile would put the block-plane cell walls up
        // to 64 units off its midpoint tree.
        let geometries: Vec<Geometry> = (0..4).map(|i| cube([100.0 + 512.0 * i as f32, 200.0, 200.0], 40.0)).collect();
        let scene = Scene {
            instances: (0..4).map(|i| instance(i + 1, i, INSTANCE_OCCLUDER)).collect(),
            geometries,
            volumes: vec![volume([0.0; 3], [1920.0, 512.0, 512.0])],
        };
        let params = SolveParams::default();
        let model = solve(&scene, &params).unwrap();
        assert_eq!(model.bounds.max[0], 2048.0, "the partial tile is padded to a power of two of voxels");
        for tile in model.tiles.iter().filter(|t| t.cells.len() > 1) {
            for a in 0..3 {
                assert!(spans_power_of_two_voxels(tile.bounds.max[a] - tile.bounds.min[a], params.voxel_size), "{:?}", tile.bounds);
            }
        }
        let walk = |mut node: &KdNode, p: Vec3| loop {
            match node {
                KdNode::Leaf { cell } => return *cell,
                KdNode::Split { axis, value, low, high } => node = if p[*axis as usize] < *value { low } else { high },
            }
        };
        let step = params.voxel_size;
        let (mut x, mut checked) = (step / 2.0, 0);
        while x < model.bounds.max[0] {
            let p = [x, 300.0, 300.0];
            let tile = &model.tiles[walk(&model.top, p).unwrap() as usize];
            if let Some(cell) = walk(&tile.tree, p) {
                let b = tile.cells[cell as usize].bounds;
                assert!((0..3).all(|a| b.min[a] <= p[a] && p[a] <= b.max[a]), "{p:?} maps to cell {b:?}");
                checked += 1;
            }
            x += step;
        }
        assert!(checked > 100);
    }

    #[test]
    fn a_leaf_search_from_any_node_finds_the_leaf_the_root_reaches() {
        let leaf = |cell| Box::new(KdNode::Leaf { cell: Some(cell) });
        let split = |axis, value, low, high| Box::new(KdNode::Split { axis, value, low, high });
        // Cells number the leaves depth-first. The x = 2 split under x >= 4
        // lies outside its box: no point reaches its low side.
        let tree = *split(0, 4.0, split(1, 2.0, leaf(0), split(0, 2.0, leaf(1), leaf(2))), split(2, 6.0, split(0, 2.0, leaf(3), leaf(4)), leaf(5)));
        let bounds = Aabb { min: [0.0; 3], max: [8.0; 3] };
        let (mut nodes, mut leaves) = (Vec::new(), Vec::new());
        flatten_tree(&tree, bounds, bounds, 0, &mut nodes, &mut leaves);
        assert_eq!(leaves.iter().map(|leaf| leaf.cell).collect::<Vec<_>>(), (0..6).map(Some).collect::<Vec<_>>());
        let coordinates = [-1.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0];
        for x in coordinates {
            for y in coordinates {
                for z in coordinates {
                    let p = [x, y, z];
                    let expected = super::locate(&tree, &p).unwrap() as usize;
                    for from in 0..nodes.len() {
                        assert_eq!(locate_leaf(&nodes, from, &p), expected, "{p:?} from node {from}");
                    }
                }
            }
        }
    }
}
