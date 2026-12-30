//! Occupancy voxelization on the GPU (wgpu compute), bit-identical to the CPU.
//!
//! The occupancy is a set of solid voxels, the union over triangles of the voxels
//! each one touches, so triangles may be rasterized in any order, on any device,
//! and a triangle may be redone on the CPU: the bits come out the same as long as
//! each voxel's verdict does. The verdict is f32 arithmetic (`add_triangle` and
//! `triangle_overlaps_box` in umbra_solve.rs), which the shader repeats in the
//! same operation order. It matches bit for bit because:
//!
//! 1. WGSL rounds f32 `+`, `-` and `*` exactly (nearest-even). Every result goes
//!    through an XOR with a runtime zero, so no compiler can contract a multiply
//!    and an add into an FMA or reassociate across it.
//! 2. Flush-to-zero, which WGSL allows, never fires: a triangle goes to the GPU
//!    only if each coordinate is 0 or has magnitude in [2^-18, 2^30], and its
//!    voxel range is inside ±2^23. Each coordinate is then a multiple of 2^-41
//!    and voxel centres are multiples of 2^-1, so differences are multiples of
//!    2^-41, cross products of 2^-82 and dot products of 2^-123. Exact rounding
//!    keeps a value on its grid, so every nonzero intermediate is at least
//!    2^-123: never subnormal. The magnitude bounds keep every value under 2^110.
//! 3. WGSL division is not exact, so `plane_at`'s one division is done in
//!    integers, correctly rounded. A quotient outside [2^-97, 2^30) (whose `/
//!    voxel`, `floor` or `as i32` could leave the proof) flags the triangle,
//!    and the CPU rasterizes it instead.
//!
//! Comparisons, `min`, `max`, `abs`, `floor` and negation are exact; signed
//! zeros reach only comparisons and `floor`, where they make no difference.
//! Gate (door) triangles stay on the CPU. A target's go through [`hits`], which also says which voxels each touches.
//!
//! [`label_blocks`] labels the empty voxels of 8³ blocks for the solve's block
//! count (`gpu_blocks.wgsl`). That is integer work, so it is exact on any device.

use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use wgpu::util::DeviceExt;

use crate::f32ops::Vec3;

#[path = "gpu_camera.rs"]
pub(crate) mod camera;

/// u32 words per queued triangle: vertices 0..9, normal 9..12, offset 12, axis 13,
/// voxel range lo 14..17 and hi 17..20, column count 20.
const TRI_WORDS: usize = 24;
const WORKGROUP: u64 = 256;
const MAX_TRIANGLES: usize = 1 << 18;
const MAX_COLUMNS: u64 = 1 << 26;
/// Columns per [`hits`] dispatch, a word of output each.
const MAX_HIT_COLUMNS: u64 = 1 << 22;
/// Larger voxel boxes are rasterized in Z slabs of at most this many bitset bytes.
const MAX_SLAB_BYTES: u64 = 64 << 20;
/// A batch whose voxel box needs a bitset larger than this is split in space.
const MAX_BOX_BYTES: u64 = 4 * MAX_SLAB_BYTES;

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    hits: wgpu::ComputePipeline,
    blocks: wgpu::ComputePipeline,
    adapter: String,
}

static GPU: OnceLock<Option<Gpu>> = OnceLock::new();

/// Set once the GPU returns an impossible result; every GPU path then takes its CPU fallback.
pub(crate) static DISTRUSTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn distrust(flag: &AtomicBool, error: &str) {
    if !flag.swap(true, Ordering::Relaxed) {
        eprintln!("previs: the GPU returned bad data ({error}); using the CPU for the rest of the run");
    }
}

fn gpu() -> Option<&'static Gpu> {
    if DISTRUSTED.load(Ordering::Relaxed) {
        return None;
    }
    GPU.get_or_init(|| {
        // `WGPU_BACKEND` (e.g. vulkan, dx12) picks the backend for A/B runs.
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .ok()?;
        let limits = adapter.limits();
        let info = adapter.get_info();
        // Only NVIDIA is tested; an RX 9070 XT returned cells that don't exist.
        const NVIDIA: u32 = 0x10de;
        if info.vendor != NVIDIA {
            eprintln!("previs: GPU path is NVIDIA only, using the CPU ({})", info.name);
            return None;
        }
        let adapter_name = format!("{} ({:?})", info.name, info.backend);
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("previs occupancy"),
            required_limits: wgpu::Limits {
                max_storage_buffer_binding_size: limits.max_storage_buffer_binding_size,
                max_buffer_size: limits.max_buffer_size,
                ..wgpu::Limits::default()
            },
            ..Default::default()
        }))
        .ok()?;
        // A backend shader compiler that rejects the WGSL (DX12's FXC does) raises an Internal error;
        // uncaptured, wgpu panics instead of letting previs fall back to the CPU.
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("previs occupancy"),
            source: wgpu::ShaderSource::Wgsl(include_str!("gpu_occupancy.wgsl").into()),
        });
        let [pipeline, hits] = ["main", "hits"].map(|entry| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("previs occupancy"),
                layout: None,
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("previs blocks"),
            source: wgpu::ShaderSource::Wgsl(include_str!("gpu_blocks.wgsl").into()),
        });
        let blocks = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("previs blocks"),
            layout: None,
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        for scope in [validation, internal] {
            if let Some(error) = pollster::block_on(scope.pop()) {
                eprintln!("previs: GPU occupancy unavailable: {error}");
                return None;
            }
        }
        Some(Gpu { device, queue, pipeline, hits, blocks, adapter: adapter_name })
    })
    .as_ref()
}

pub fn adapter() -> Option<&'static str> {
    gpu().map(|gpu| gpu.adapter.as_str())
}

pub fn available() -> bool {
    gpu().is_some()
}

/// Whether the GPU path supports this lattice: the proof needs a power-of-two
/// voxel (so `/ voxel` is exact) and blocks of whole u32 words.
pub(crate) fn supports(voxel: f32, block: usize) -> bool {
    (1.0..=1024.0).contains(&voxel) && voxel.to_bits() & 0x7f_ffff == 0 && block >= 4 && block.is_power_of_two()
}

/// Whether a triangle meets the input bounds of the proof (module docs, point 2).
pub(crate) fn exact_on_gpu(tri: &[Vec3; 3], lo: &[i32; 3], hi: &[i32; 3]) -> bool {
    let coordinate = |c: f32| c == 0.0 || (c.abs() >= 2f32.powi(-18) && c.abs() <= 2f32.powi(30));
    tri.iter().flatten().all(|&c| coordinate(c)) && lo.iter().chain(hi).all(|v| v.abs() < 1 << 23)
}

/// Triangles waiting for [`rasterize`], reduced to what `add_triangle` derives per
/// triangle before its column walk.
#[derive(Default)]
pub(crate) struct Batch {
    words: Vec<u32>,
    columns: u64,
}

pub(crate) struct Queued {
    pub tri: [Vec3; 3],
    pub normal: Vec3,
    pub offset: f32,
    pub axis: usize,
    pub lo: [i32; 3],
    pub hi: [i32; 3],
}

impl Batch {
    pub fn clear(&mut self) {
        self.words.clear();
        self.columns = 0;
    }

    pub fn len(&self) -> usize {
        self.words.len() / TRI_WORDS
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    pub fn full(&self) -> bool {
        self.len() >= MAX_TRIANGLES || self.columns >= MAX_COLUMNS
    }

    pub fn push(&mut self, q: &Queued) -> bool {
        let [ua, va] = match q.axis {
            0 => [1, 2],
            1 => [0, 2],
            _ => [0, 1],
        };
        let columns = (q.hi[ua] - q.lo[ua]) as u64 * (q.hi[va] - q.lo[va]) as u64;
        if columns > MAX_COLUMNS {
            return false;
        }
        let mut record = [0u32; TRI_WORDS];
        for (slot, value) in record.iter_mut().zip(q.tri.iter().flatten().chain(&q.normal).chain([&q.offset])) {
            *slot = value.to_bits();
        }
        record[13] = q.axis as u32;
        for a in 0..3 {
            record[14 + a] = q.lo[a] as u32;
            record[17 + a] = q.hi[a] as u32;
        }
        record[20] = columns as u32;
        self.words.extend_from_slice(&record);
        self.columns += columns;
        true
    }

    pub fn append(&mut self, other: Batch) {
        self.words.extend(other.words);
        self.columns += other.columns;
    }

    pub fn get(&self, index: usize) -> Queued {
        let r = &self.words[index * TRI_WORDS..(index + 1) * TRI_WORDS];
        let f = |i: usize| f32::from_bits(r[i]);
        Queued {
            tri: [[f(0), f(1), f(2)], [f(3), f(4), f(5)], [f(6), f(7), f(8)]],
            normal: [f(9), f(10), f(11)],
            offset: f(12),
            axis: r[13] as usize,
            lo: [r[14] as i32, r[15] as i32, r[16] as i32],
            hi: [r[17] as i32, r[18] as i32, r[19] as i32],
        }
    }

    /// Splits into runs of at most [`MAX_HIT_COLUMNS`] columns, in order; a larger triangle is a run of its own.
    pub fn hit_runs(&self) -> Vec<std::ops::Range<usize>> {
        let mut runs = Vec::new();
        let (mut start, mut columns) = (0, 0);
        for (index, r) in self.words.chunks_exact(TRI_WORDS).enumerate() {
            if index > start && columns + r[20] as u64 > MAX_HIT_COLUMNS {
                runs.push(start..index);
                (start, columns) = (index, 0);
            }
            columns += r[20] as u64;
        }
        runs.push(start..self.len());
        runs
    }

    fn bounds(&self) -> ([i32; 3], [i32; 3]) {
        self.bounds_of(0..self.len())
    }

    fn bounds_of(&self, indices: impl IntoIterator<Item = usize>) -> ([i32; 3], [i32; 3]) {
        let mut lo = [i32::MAX; 3];
        let mut hi = [i32::MIN; 3];
        for r in indices.into_iter().map(|i| &self.words[i * TRI_WORDS..(i + 1) * TRI_WORDS]) {
            for a in 0..3 {
                lo[a] = lo[a].min(r[14 + a] as i32);
                hi[a] = hi[a].max(r[17 + a] as i32);
            }
        }
        (lo, hi)
    }
}

type GpuTask = Box<dyn FnOnce() + Send>;

static SERVICE_NANOS: AtomicU64 = AtomicU64::new(0);
static POLL_NANOS: AtomicU64 = AtomicU64::new(0);
static PENDING: AtomicUsize = AtomicUsize::new(0);

struct PendingTask;

impl Drop for PendingTask {
    fn drop(&mut self) { PENDING.fetch_sub(1, Ordering::Relaxed); }
}

/// Seconds the GPU service thread spent on previs tasks, and the part of that spent waiting for
/// the device (`poll`), since the process started.
pub fn service_seconds() -> (f64, f64) {
    let seconds = |n: &AtomicU64| n.load(Ordering::Relaxed) as f64 * 1e-9;
    (seconds(&SERVICE_NANOS), seconds(&POLL_NANOS))
}

/// Runs `task` on the process's GPU service thread (`regen_core::gpu`, shared with the texture
/// encoder), so no compute worker touches the device: workers queue their flushes and the one
/// thread submits and polls them in turn. A panic stays on the task (its sender drops).
fn on_gpu_thread(task: impl FnOnce() + Send + 'static) {
    static QUEUE: OnceLock<regen_core::gpu::GpuQueue<GpuTask>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        regen_core::gpu::GpuQueue::new(regen_core::gpu::GpuThread::shared(), 64, |tasks: &crossbeam_channel::Receiver<GpuTask>| {
            for task in tasks.try_iter() {
                let started = std::time::Instant::now();
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
                SERVICE_NANOS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        })
    });
    PENDING.fetch_add(1, Ordering::Relaxed);
    let pending = PendingTask;
    let task: GpuTask = Box::new(move || {
        let _pending = pending;
        task();
    });
    if let Err(task) = queue.push(task) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
    }
}

enum Slab {
    Bits([i32; 3], [usize; 3], Vec<u32>),
    Done(Result<Vec<usize>, String>),
}

/// [`rasterize_here`] on the GPU service thread. Slabs stream back as they are read (at most two
/// in flight), so a large batch never holds all of its slabs at once.
pub(crate) fn rasterize(batch: Batch, voxel: f32, block: usize, visit: impl FnMut([i32; 3], [usize; 3], &[u32])) -> (Batch, Result<Vec<usize>, String>) {
    rasterize_with(batch, visit, move |batch, visit| rasterize_here(batch, voxel, block, visit))
}

fn rasterize_with(
    batch: Batch,
    mut visit: impl FnMut([i32; 3], [usize; 3], &[u32]),
    solve: impl FnOnce(&Batch, &mut dyn FnMut([i32; 3], [usize; 3], &[u32])) -> Result<Vec<usize>, String> + Send + 'static,
) -> (Batch, Result<Vec<usize>, String>) {
    // Keep the input alive for CPU fallback even if the service task panics.
    let batch = Arc::new(Mutex::new(batch));
    let owned = Arc::clone(&batch);
    let (tx, rx) = std::sync::mpsc::sync_channel(2);
    on_gpu_thread(move || {
        let input = owned.lock().unwrap_or_else(|error| error.into_inner());
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| solve(&input, &mut |origin, dims, words| {
            let _ = tx.send(Slab::Bits(origin, dims, words.to_vec()));
        }))).unwrap_or_else(|_| Err("the GPU task panicked".into()));
        drop(input);
        let _ = tx.send(Slab::Done(done));
    });
    let mut result = Err("the GPU task stopped".into());
    for slab in rx {
        match slab {
            Slab::Bits(origin, dims, words) => visit(origin, dims, &words),
            Slab::Done(done) => { result = done; break; }
        }
    }
    let batch = std::mem::take(&mut *batch.lock().unwrap_or_else(|error| error.into_inner()));
    (batch, result)
}

/// One run of [`Batch::hit_runs`]: which voxels each triangle touches.
pub(crate) struct Hits {
    /// Per column, in the triangles' order (`v` then `u`): how far its first voxel lies above the triangle's `lo`,
    /// shifted by 8, and a mask of the voxels touched from there.
    pub columns: Vec<u32>,
    /// Per triangle, nonzero when the CPU must do it instead.
    pub fallback: Vec<u32>,
}

/// The voxels the triangles of `run` touch, from the GPU service thread.
pub(crate) fn hits(batch: &Batch, run: std::ops::Range<usize>, voxel: f32) -> Result<Hits, String> {
    let words = batch.words[run.start * TRI_WORDS..run.end * TRI_WORDS].to_vec();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    on_gpu_thread(move || {
        let _ = tx.send(hits_here(&words, voxel));
    });
    rx.recv().unwrap_or_else(|_| Err("the GPU task stopped".into()))
}

fn hits_here(words: &[u32], voxel: f32) -> Result<Hits, String> {
    let gpu = gpu().ok_or("no GPU adapter")?;
    let count = words.len() / TRI_WORDS;
    let mut total = 0u32;
    let starts: Vec<u32> = words.chunks_exact(TRI_WORDS).map(|r| {
        total += r[20];
        total - r[20]
    }).collect();
    if u64::from(total) > MAX_HIT_COLUMNS {
        return Ok(Hits { columns: Vec::new(), fallback: vec![1; count] });
    }
    let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let device = &gpu.device;
    let init = |contents: &[u32], usage| {
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: Some("previs hits"), contents: bytemuck_u32(contents), usage })
    };
    let buffer = |size, usage| device.create_buffer(&wgpu::BufferDescriptor { label: Some("previs hits"), size, usage, mapped_at_creation: false });
    let mut params = [0u32; 16];
    params[1..3].copy_from_slice(&[count as u32, total]);
    params[4..7].copy_from_slice(&[voxel, 1.0 / voxel, voxel * 0.5].map(f32::to_bits));
    let uniform = init(&params, wgpu::BufferUsages::UNIFORM);
    let tris = init(words, wgpu::BufferUsages::STORAGE);
    let starts = init(&starts, wgpu::BufferUsages::STORAGE);
    let (columns_bytes, flag_bytes) = (u64::from(total) * 4, count as u64 * 4);
    let output = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC;
    let (columns, fallback) = (buffer(columns_bytes, output), buffer(flag_bytes, output));
    let readback = buffer(columns_bytes + flag_bytes, wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ);
    let resources = [&uniform, &tris, &starts, &columns, &fallback];
    let entries: Vec<_> =
        resources.iter().enumerate().map(|(i, b)| wgpu::BindGroupEntry { binding: i as u32, resource: b.as_entire_binding() }).collect();
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("previs hits"),
        layout: &gpu.hits.get_bind_group_layout(0),
        entries: &entries,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("previs hits") });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("previs hits"), timestamp_writes: None });
        pass.set_pipeline(&gpu.hits);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(u64::from(total).div_ceil(WORKGROUP) as u32, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&columns, 0, &readback, 0, columns_bytes);
    encoder.copy_buffer_to_buffer(&fallback, 0, &readback, columns_bytes, flag_bytes);
    gpu.queue.submit([encoder.finish()]);
    let out = read(gpu, &readback, columns_bytes + flag_bytes);
    for scope in [validation, memory] {
        if let Some(error) = pollster::block_on(scope.pop()) {
            return Err(error.to_string());
        }
    }
    let mut columns = out?;
    let fallback = columns.split_off(total as usize);
    Ok(Hits { columns, fallback })
}

/// Each face has a 64-bit open-voxel mask and the single component rank, or a mixed/solid sentinel.
pub(crate) type FaceWords = [[u32; 3]; 6];

pub(crate) fn label_blocks(bits: &[u64], min_cell_voxels: usize, faces: bool, mut visit: impl FnMut(usize, Vec<u32>, u32, Option<FaceWords>)) -> Result<(), String> {
    let owned = bits.to_vec();
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<_, String>>(1 << 12);
    on_gpu_thread(move || {
        let done = label_blocks_here(&owned, min_cell_voxels, faces, |index, cells, count, masks| {
            let _ = tx.send(Ok((index, cells, count, masks)));
        });
        if let Err(error) = done {
            let _ = tx.send(Err(error));
        }
    });
    let mut labelled = 0;
    for item in rx {
        let (index, cells, count, masks) = item?;
        visit(index, cells, count, masks);
        labelled += 1;
    }
    if labelled * 8 != bits.len() {
        return Err("the GPU task stopped".into());
    }
    Ok(())
}

/// Rasterizes `batch` on the GPU. `visit(origin, dims, words)` receives the solid
/// bits of a box of `dims` blocks from block `origin`, `block³ / 32` words per
/// block in `(z * dims[1] + y) * dims[0] + x` order, each block's bits in
/// [`Occupancy`](crate::umbra_solve::Occupancy) order. Returns the triangles the
/// CPU must rasterize; on an error the caller rasterizes the whole batch.
fn rasterize_here(batch: &Batch, voxel: f32, block: usize, visit: impl FnMut([i32; 3], [usize; 3], &[u32])) -> Result<Vec<usize>, String> {
    let gpu = gpu().ok_or("no GPU adapter")?;
    let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = (|| {
        let mut visit = visit;
        if box_bytes(batch.bounds_of(0..batch.len()), block) <= MAX_BOX_BYTES {
            return dispatch(gpu, batch, voxel, block, &mut visit);
        }
        let mut groups = Vec::new();
        let mut fallback = Vec::new();
        partition(batch, (0..batch.len()).collect(), block, &mut groups, &mut fallback);
        for group in groups {
            let mut part = Batch::default();
            for &i in &group {
                part.words.extend_from_slice(&batch.words[i * TRI_WORDS..(i + 1) * TRI_WORDS]);
            }
            fallback.extend(dispatch(gpu, &part, voxel, block, &mut visit)?.into_iter().map(|i| group[i]));
        }
        Ok(fallback)
    })();
    for scope in [validation, memory] {
        if let Some(error) = pollster::block_on(scope.pop()) {
            return Err(error.to_string());
        }
    }
    result
}

fn box_bytes((lo, hi): ([i32; 3], [i32; 3]), block: usize) -> u64 {
    let shift = block.trailing_zeros();
    let blocks: u64 = (0..3).map(|a| (((hi[a] - 1) >> shift) - (lo[a] >> shift) + 1) as u64).product();
    blocks * (block * block * block / 8) as u64
}

/// Splits `indices` at the median triangle along the longest axis until each
/// group's voxel box fits [`MAX_BOX_BYTES`]; a lone triangle too big for it goes
/// to `cpu`.
fn partition(batch: &Batch, mut indices: Vec<usize>, block: usize, groups: &mut Vec<Vec<usize>>, cpu: &mut Vec<usize>) {
    let bounds = batch.bounds_of(indices.iter().copied());
    if box_bytes(bounds, block) <= MAX_BOX_BYTES {
        groups.push(indices);
        return;
    }
    if indices.len() == 1 {
        cpu.extend(indices);
        return;
    }
    let (lo, hi) = bounds;
    let axis = (0..3).max_by_key(|&a| hi[a] as i64 - lo[a] as i64).unwrap();
    let centre = |i: &usize| batch.words[i * TRI_WORDS + 14 + axis] as i32 as i64 + batch.words[i * TRI_WORDS + 17 + axis] as i32 as i64;
    indices.sort_by_key(centre);
    let high = indices.split_off(indices.len() / 2);
    partition(batch, indices, block, groups, cpu);
    partition(batch, high, block, groups, cpu);
}

fn dispatch(gpu: &Gpu, batch: &Batch, voxel: f32, block: usize, mut visit: impl FnMut([i32; 3], [usize; 3], &[u32])) -> Result<Vec<usize>, String> {
    let count = batch.len();
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut starts = Vec::with_capacity(count);
    let mut total = 0u32;
    for r in batch.words.chunks_exact(TRI_WORDS) {
        starts.push(total);
        total += r[20];
    }
    let shift = block.trailing_zeros();
    let block_words = (block * block * block / 32) as u64;
    let (lo, hi) = batch.bounds();
    let origin: [i32; 3] = std::array::from_fn(|a| lo[a] >> shift);
    let dims: [u32; 3] = std::array::from_fn(|a| (((hi[a] - 1) >> shift) - origin[a] + 1) as u32);
    let plane_bytes = dims[0] as u64 * dims[1] as u64 * block_words * 4;
    let slab = (MAX_SLAB_BYTES / plane_bytes).max(1).min(dims[2] as u64) as u32;
    let device = &gpu.device;
    let tris = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("previs triangles"),
        contents: bytemuck_u32(&batch.words),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let starts = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("previs starts"),
        contents: bytemuck_u32(&starts),
        usage: wgpu::BufferUsages::STORAGE,
    });
    let fallback_bytes = count as u64 * 4;
    let fallback = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("previs fallback"),
        contents: &vec![0u8; fallback_bytes as usize],
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    });
    let slab_bytes = plane_bytes * slab as u64;
    let bits = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("previs bits"),
        size: slab_bytes,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("previs readback"),
        size: slab_bytes.max(fallback_bytes),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let groups = (total as u64).div_ceil(WORKGROUP);
    let groups_x = groups.min(65_535) as u32;
    let groups_y = groups.div_ceil(groups_x as u64) as u32;
    let mut z = 0;
    while z < dims[2] {
        let slab_dims = [dims[0], dims[1], slab.min(dims[2] - z)];
        let slab_origin = [origin[0], origin[1], origin[2] + z as i32];
        let params: [u32; 16] = [
            0,
            count as u32,
            total,
            groups_x,
            voxel.to_bits(),
            (1.0 / voxel).to_bits(),
            (voxel * 0.5).to_bits(),
            shift,
            (slab_origin[0] << shift) as u32,
            (slab_origin[1] << shift) as u32,
            (slab_origin[2] << shift) as u32,
            slab_dims[0],
            slab_dims[1],
            slab_dims[2],
            0,
            0,
        ];
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("previs params"),
            contents: bytemuck_u32(&params),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("previs occupancy"),
            layout: &gpu.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: uniform.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: tris.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: starts.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: bits.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 4, resource: fallback.as_entire_binding() },
            ],
        });
        let used = plane_bytes * slab_dims[2] as u64;
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("previs occupancy") });
        encoder.clear_buffer(&bits, 0, Some(used));
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("previs occupancy"), timestamp_writes: None });
            pass.set_pipeline(&gpu.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.dispatch_workgroups(groups_x, groups_y, 1);
        }
        encoder.copy_buffer_to_buffer(&bits, 0, &readback, 0, used);
        gpu.queue.submit([encoder.finish()]);
        let words = read(gpu, &readback, used)?;
        visit(slab_origin, slab_dims.map(|d| d as usize), &words);
        z += slab_dims[2];
    }
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("previs fallback") });
    encoder.copy_buffer_to_buffer(&fallback, 0, &readback, 0, fallback_bytes);
    gpu.queue.submit([encoder.finish()]);
    let flags = read(gpu, &readback, fallback_bytes)?;
    Ok(flags.iter().enumerate().filter(|(_, f)| **f != 0).map(|(i, _)| i).collect())
}

const MAX_LABEL_BLOCKS: usize = 1 << 15;
const LABEL_WORDS: usize = 257;

/// `label_block` for 8³ blocks given as 8 u64 solid-bit words each: per block,
/// each voxel's cell (`u32::MAX` for solid) and the cell count.
fn label_blocks_here(bits: &[u64], min_cell_voxels: usize, faces: bool, mut visit: impl FnMut(usize, Vec<u32>, u32, Option<FaceWords>)) -> Result<(), String> {
    let gpu = gpu().ok_or("no GPU adapter")?;
    let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = (|| {
        for (chunk, words) in bits.chunks(MAX_LABEL_BLOCKS * 8).enumerate() {
            let count = words.len() / 8;
            let solid: Vec<u32> = words.iter().flat_map(|w| [*w as u32, (*w >> 32) as u32]).collect();
            let groups_x = count.min(65_535) as u32;
            let stride = LABEL_WORDS + if faces { 18 } else { 0 };
            let params = [count as u32, min_cell_voxels.min(u32::MAX as usize) as u32, groups_x, stride as u32];
            let device = &gpu.device;
            let init = |contents: &[u32], usage| device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: Some("previs blocks"), contents: bytemuck_u32(contents), usage });
            let uniform = init(&params, wgpu::BufferUsages::UNIFORM);
            let input = init(&solid, wgpu::BufferUsages::STORAGE);
            let size = (count * stride * 4) as u64;
            let output = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("previs labels"),
                size,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("previs labels readback"),
                size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("previs blocks"),
                layout: &gpu.blocks.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: uniform.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: input.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 2, resource: output.as_entire_binding() },
                ],
            });
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("previs blocks") });
            {
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("previs blocks"), timestamp_writes: None });
                pass.set_pipeline(&gpu.blocks);
                pass.set_bind_group(0, &bind, &[]);
                pass.dispatch_workgroups(groups_x, count.div_ceil(groups_x as usize) as u32, 1);
            }
            encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, size);
            gpu.queue.submit([encoder.finish()]);
            let out = read(gpu, &readback, size)?;
            for (index, block) in out.chunks_exact(stride).enumerate() {
                let cells = block[..256]
                    .iter()
                    .flat_map(|pair| [pair & 0xffff, pair >> 16])
                    .map(|c| if c == 0xffff { u32::MAX } else { c })
                    .collect();
                let masks = faces.then(|| std::array::from_fn(|i| block[LABEL_WORDS + i * 3..][..3].try_into().unwrap()));
                visit(chunk * MAX_LABEL_BLOCKS + index, cells, block[256], masks);
            }
        }
        Ok(())
    })();
    for scope in [validation, memory] {
        if let Some(error) = pollster::block_on(scope.pop()) {
            return Err(error.to_string());
        }
    }
    result
}

fn read(gpu: &Gpu, buffer: &wgpu::Buffer, size: u64) -> Result<Vec<u32>, String> {
    let slice = buffer.slice(..size);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    let started = std::time::Instant::now();
    gpu.device.poll(wgpu::PollType::wait_indefinitely()).map_err(|e| e.to_string())?;
    POLL_NANOS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    rx.recv().map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
    let words = {
        let mapped = slice.get_mapped_range().map_err(|e| e.to_string())?;
        mapped.chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
    };
    buffer.unmap();
    Ok(words)
}

fn bytemuck_u32(words: &[u32]) -> &[u8] {
    // SAFETY: u32 has no padding and any byte is a valid u8.
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), std::mem::size_of_val(words)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_batch_survives_service_failure_and_reuses_capacity() {
        for panic in [false, true] {
            let mut batch = Batch { words: vec![7; TRI_WORDS], columns: 12 };
            batch.words.reserve(1000);
            let allocation = batch.words.as_ptr();
            let capacity = batch.words.capacity();
            let (mut batch, result) = rasterize_with(batch, |_, _, _| {}, move |_, _| {
                if panic { panic!("service failure"); }
                Err("submission failure".into())
            });
            assert!(result.is_err());
            assert_eq!(batch.words, vec![7; TRI_WORDS]);
            assert_eq!(batch.words.as_ptr(), allocation);
            batch.clear();
            assert!(batch.is_empty());
            assert_eq!(batch.columns, 0);
            assert_eq!(batch.words.capacity(), capacity);
        }
    }

    fn divide_on_gpu(pairs: &[u32]) -> Vec<u32> {
        let gpu = gpu().unwrap();
        let device = &gpu.device;
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(include_str!("gpu_occupancy.wgsl").into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &module,
            entry_point: Some("check_divide"),
            compilation_options: Default::default(),
            cache: None,
        });
        let count = (pairs.len() / 2) as u32;
        let mut params = [0u32; 16];
        params[2] = count;
        let init = |contents: &[u32], usage| device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: None, contents: bytemuck_u32(contents), usage });
        let uniform = init(&params, wgpu::BufferUsages::UNIFORM);
        let input = init(pairs, wgpu::BufferUsages::STORAGE);
        let output = init(&vec![0; pairs.len()], wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
        let size = pairs.len() as u64 * 4;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: uniform.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: input.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: output.as_entire_binding() },
            ],
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.dispatch_workgroups(count.div_ceil(256), 1, 1);
        }
        encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, size);
        gpu.queue.submit([encoder.finish()]);
        read(gpu, &readback, size).unwrap()
    }

    /// The integer division agrees with the CPU's f32 division bit for bit
    /// wherever it reports a result, and reports one exactly when the numerator
    /// is zero or the CPU's quotient is in [2^-97, 2^30). (f32 division has no exact ties,
    /// so guard and sticky bits cover all rounding.)
    #[test]
    fn integer_division_matches_cpu() {
        if !available() {
            eprintln!("no GPU adapter: skipped");
            return;
        }
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u32
        };
        let mut pairs = Vec::new();
        let edge_mantissas = [0, 1, 0x7f_ffff, 0x40_0000, 0x3f_ffff, 0x55_5555];
        for i in 0..1 << 21 {
            let mut float = |exponent_span: u32| {
                let bits = next();
                let mantissa = if i % 4 == 0 { edge_mantissas[(bits % 6) as usize] } else { bits & 0x7f_ffff };
                let exponent = 127 - exponent_span + next() % (2 * exponent_span);
                (bits & 0x8000_0000) | exponent << 23 | mantissa
            };
            let a = if i % 97 == 0 { 0 } else { float(126) };
            pairs.extend([a, float(100)]);
        }
        let results = divide_on_gpu(&pairs);
        let mut checked = 0;
        for (pair, result) in pairs.chunks_exact(2).zip(results.chunks_exact(2)) {
            let q = f32::from_bits(pair[0]) / f32::from_bits(pair[1]);
            let in_range = pair[0] << 1 == 0 || (q.abs() >= 2f32.powi(-97) && q.abs() < 2f32.powi(30));
            assert_eq!(result[1] != 0, in_range, "{:08x} / {:08x} = {q:e}", pair[0], pair[1]);
            if in_range {
                assert_eq!(result[0], q.to_bits(), "{:08x} / {:08x}", pair[0], pair[1]);
                checked += 1;
            }
        }
        assert!(checked > 1 << 19, "{checked}");
    }
}
