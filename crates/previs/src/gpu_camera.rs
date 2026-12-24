use super::{bytemuck_u32, gpu, on_gpu_thread, read, Gpu};
use std::sync::{Mutex, MutexGuard, OnceLock, TryLockError};
use wgpu::util::DeviceExt;

/// A choice byte per voxel, followed by a run-start bit per voxel in block-row order.
pub(crate) const BLOCK_WORDS: usize = 128 + 16;

pub(crate) fn ticket() -> Option<MutexGuard<'static, ()>> {
    static TICKET: Mutex<()> = Mutex::new(());
    try_ticket(&TICKET, super::PENDING.load(std::sync::atomic::Ordering::Relaxed) != 0)
}

pub(crate) fn try_ticket(ticket: &Mutex<()>, busy: bool) -> Option<MutexGuard<'_, ()>> {
    if busy { return None; }
    match ticket.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::WouldBlock) => None,
        Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
    }
}

fn pipeline(gpu: &Gpu) -> Result<&'static wgpu::ComputePipeline, String> {
    static PIPELINE: OnceLock<Result<wgpu::ComputePipeline, String>> = OnceLock::new();
    PIPELINE.get_or_init(|| {
        let device = &gpu.device;
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("previs camera cells"),
            source: wgpu::ShaderSource::Wgsl(include_str!("gpu_camera.wgsl").into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("previs camera cells"),
            layout: None, module: &module, entry_point: Some("main"),
            compilation_options: Default::default(), cache: None,
        });
        let errors = [validation, internal].map(|scope| pollster::block_on(scope.pop()));
        match errors.into_iter().flatten().next() {
            Some(error) => Err(error.to_string()),
            None => Ok(pipeline),
        }
    }).as_ref().map_err(Clone::clone)
}

pub(crate) fn fits(blocks: usize, touched: usize) -> bool {
    let Some(gpu) = gpu() else { return false };
    let limits = gpu.device.limits();
    let limit = limits.max_buffer_size.min(limits.max_storage_buffer_binding_size as u64).min(super::MAX_SLAB_BYTES);
    touched != 0 && touched as u64 <= limit / (BLOCK_WORDS * 4) as u64 && blocks as u64 <= limit / 4
        && touched as u64 <= u64::from(limits.max_compute_workgroups_per_dimension).pow(2)
}

pub(crate) fn runs(dims: [u32; 3], block_dims: [u32; 3], lookup: Vec<u32>, touched: Vec<u32>, cells: Vec<u32>) -> Result<(Vec<u32>, Vec<u32>), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    on_gpu_thread(move || {
        let result = dispatch(dims, block_dims, &lookup, &touched, &cells);
        let _ = tx.send(result.map(|words| (lookup, words)));
    });
    rx.recv().map_err(|_| "GPU camera task stopped".to_owned())?
}

fn dispatch(dims: [u32; 3], blocks: [u32; 3], lookup: &[u32], touched: &[u32], cells: &[u32]) -> Result<Vec<u32>, String> {
    let gpu = gpu().ok_or("no GPU adapter")?;
    let device = &gpu.device;
    let limits = device.limits();
    let size = (touched.len() * BLOCK_WORDS * 4) as u64;
    let count = touched.len() as u32;
    let groups_x = count.min(limits.max_compute_workgroups_per_dimension);
    let groups_y = count.div_ceil(groups_x);
    let pipeline = pipeline(gpu)?;
    let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let init = |words: &[u32], usage| device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("previs camera input"), contents: bytemuck_u32(words), usage,
    });
    let params = [dims[0], dims[1], dims[2], groups_x, blocks[0], blocks[1], blocks[2], count];
    let buffers = [
        init(&params, wgpu::BufferUsages::UNIFORM),
        init(lookup, wgpu::BufferUsages::STORAGE),
        init(touched, wgpu::BufferUsages::STORAGE),
        init(cells, wgpu::BufferUsages::STORAGE),
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("previs camera runs"), size, usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC, mapped_at_creation: false,
        }),
    ];
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("previs camera readback"), size, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
    });
    let entries: [_; 5] = std::array::from_fn(|i| wgpu::BindGroupEntry { binding: i as u32, resource: buffers[i].as_entire_binding() });
    let bind = device.create_bind_group(&wgpu::BindGroupDescriptor { label: Some("previs camera"), layout: &pipeline.get_bind_group_layout(0), entries: &entries });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("previs camera") });
    {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("previs camera"), timestamp_writes: None });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(groups_x, groups_y, 1);
    }
    encoder.copy_buffer_to_buffer(&buffers[4], 0, &readback, 0, size);
    gpu.queue.submit([encoder.finish()]);
    let result = read(gpu, &readback, size);
    let errors = [validation, memory].map(|scope| pollster::block_on(scope.pop()));
    match errors.into_iter().flatten().next() {
        Some(error) => Err(error.to_string()),
        None => result,
    }
}
