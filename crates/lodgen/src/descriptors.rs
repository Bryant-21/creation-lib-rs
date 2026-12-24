use crate::input::{StaticDesc, WorldspaceInput};
use crate::settings::LodSettings;

#[derive(Clone, Debug)]
pub struct BBox {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl BBox {
    pub fn empty() -> Self {
        Self { min: [f32::INFINITY; 3], max: [f32::NEG_INFINITY; 3] }
    }

    pub fn grow_vertex(&mut self, v: [f32; 3]) {
        for axis in 0..3 {
            if v[axis] < self.min[axis] {
                self.min[axis] = v[axis];
            }
            if v[axis] > self.max[axis] {
                self.max[axis] = v[axis];
            }
        }
    }

    pub fn grow_box(&mut self, o: &BBox) {
        self.grow_vertex(o.min);
        self.grow_vertex(o.max);
    }

    fn top(&self, zero_clamp: bool) -> f32 {
        if zero_clamp && self.max[2] < 0.0 { 0.0 } else { self.max[2] }
    }

    pub fn center(&self, zero_clamp: bool) -> [f32; 3] {
        let top = self.top(zero_clamp);
        [(self.min[0] + self.max[0]) / 2.0, (self.min[1] + self.max[1]) / 2.0, (self.min[2] + top) / 2.0]
    }

    pub fn extent(&self, zero_clamp: bool) -> [f32; 3] {
        let top = self.top(zero_clamp);
        [(self.max[0] - self.min[0]) / 2.0, (self.max[1] - self.min[1]) / 2.0, (top - self.min[2]) / 2.0]
    }

    pub fn radius(&self) -> f32 {
        let c = self.center(false);
        let d = [self.max[0] - c[0], self.max[1] - c[1], self.max[2] - c[2]];
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
    }
}

#[derive(Clone, Debug, Default)]
pub struct OutDesc {
    pub total_tri_count: u32,
    pub reduced_tri_count: u32,
}

#[derive(Clone, Debug)]
pub struct QuadDesc {
    pub z_order: u32,
    pub x: i32,
    pub y: i32,
    pub quad_level: i32,
    pub quad_index: i32,
    pub quad_offset: f32,
    pub static_indices: Vec<usize>,
    pub statics: Vec<StaticDesc>,
    pub out_values: OutDesc,
}

impl QuadDesc {
    pub fn static_refs<'a>(&'a self, world: &'a WorldspaceInput) -> impl Iterator<Item = &'a StaticDesc> + 'a {
        self.static_indices.iter().filter_map(|&i| world.refs.get(i)).chain(self.statics.iter())
    }
}

#[derive(Clone, Debug)]
pub struct TerrainDesc {
    pub index: i32,
    pub x: i32,
    pub y: i32,
    pub quad_level: i32,
    pub water_height: f32,
    pub land_flags: i32,
    pub bbox: BBox,
    pub height_values: Vec<f32>,
}

impl TerrainDesc {
    pub fn is_under_water(&self, z: f32) -> bool {
        !self.water_height.is_nan() && self.water_height < 16_777_216.0 && self.water_height > z
    }
}

fn terrain_quad(x: i32, y: i32, level: i32, index: i32) -> QuadDesc {
    QuadDesc {
        z_order: 0,
        x,
        y,
        quad_level: level,
        quad_index: index,
        quad_offset: 16384.0,
        static_indices: Vec::new(),
        statics: Vec::new(),
        out_values: OutDesc::default(),
    }
}

fn chunk_keeps(settings: &LodSettings, level: i32, x: i32, y: i32) -> bool {
    match &settings.global.chunk {
        Some(chunk) if chunk.level == level => chunk.w <= x && x <= chunk.e && chunk.s <= y && y <= chunk.n,
        _ => true,
    }
}

fn grid(level: i32, x0: i32, y0: i32, x1: i32, y1: i32, settings: &LodSettings) -> Vec<QuadDesc> {
    let mut quads = Vec::new();
    if level <= 0 {
        return quads;
    }
    let mut y = y0;
    while y <= y1 {
        let mut x = x0;
        while x <= x1 {
            if chunk_keeps(settings, level, x, y) {
                let index = quads.len() as i32;
                quads.push(terrain_quad(x, y, level, index));
            }
            match x.checked_add(level) {
                Some(next) => x = next,
                None => break,
            }
        }
        match y.checked_add(level) {
            Some(next) => y = next,
            None => break,
        }
    }
    quads
}

pub fn quads_for(world: &WorldspaceInput, level: i32, settings: &LodSettings) -> Vec<QuadDesc> {
    grid(level, world.sw_cell.0, world.sw_cell.1, world.ne_cell.0, world.ne_cell.1, settings)
}

pub fn terrain_quads_for(world: &WorldspaceInput, level: i32, settings: &LodSettings) -> Vec<QuadDesc> {
    let Some((mut min_x, mut min_y, mut max_x, mut max_y)) = world.land_cell_bounds() else { return Vec::new() };
    if let Some(b) = settings.global.bounds {
        min_x = min_x.max(b.w);
        min_y = min_y.max(b.s);
        max_x = max_x.min(b.e);
        max_y = max_y.min(b.n);
        if min_x > max_x || min_y > max_y {
            return Vec::new();
        }
    }
    if level <= 0 {
        return Vec::new();
    }
    let sw = crate::driver::aligned_configured_southwest(world, settings);
    let start_x = sw.0 + (min_x - sw.0) / level * level;
    let start_y = sw.1 + (min_y - sw.1) / level * level;
    grid(level, start_x, start_y, max_x, max_y, settings)
}
