use anyhow::Context;
use terrain_native::btd::BtdFile;

use super::greedy_tin::Tin;
use super::{btd4_source, btd_source};
use crate::descriptors::{BBox, QuadDesc};
use crate::input::WorldspaceInput;
use crate::output::btr::{WaterMesh, WaterSegment};
use crate::settings::{LodSettings, TerrainSource};

pub const LAND_POSTS_PER_CELL: usize = 32;

/// Water heights at or above this are "no water".
const NO_WATER: f32 = 16777216.0;

#[derive(Debug, Clone)]
pub struct TerrainBlock {
    pub size: usize,
    pub posts_per_cell: usize,
    pub heights: Vec<f32>,
    pub water: Vec<f32>,
}

pub fn block_size(level: usize, posts_per_cell: usize) -> usize {
    (posts_per_cell * level + 1).min(1025)
}

#[derive(Debug, Clone)]
pub struct TerrainMesh {
    pub verts: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub tris: Vec<[u16; 3]>,
    pub bbox: BBox,
}

/// The quad's LAND posts, row by row; a later cell wins the edge posts it shares with an earlier one,
/// a missing cell included.
pub fn assemble_block(world: &WorldspaceInput, quad: &QuadDesc, _settings: &LodSettings) -> TerrainBlock {
    let cells = quad.quad_level.max(0) as usize;
    let div = quad.quad_level as f32;
    let n = LAND_POSTS_PER_CELL;
    let size = n * cells + 1;
    let world_water = world.water_height / div;
    let mut heights = vec![0.0f32; size * size];
    let mut water = vec![world_water; size * size];
    for r in 0..cells {
        for c in 0..cells {
            let cell = world.cell(quad.x + c as i32, quad.y + r as i32);
            for k in 0..=n {
                for l in 0..=n {
                    let i = (n * c + l) + (n * r + k) * size;
                    match cell {
                        Some(cell) => {
                            heights[i] = cell.heights[l + (n + 1) * k] / div;
                            water[i] = cell.water_height / div;
                        }
                        None => {
                            heights[i] = 0.0 / div;
                            water[i] = world_water;
                        }
                    }
                }
            }
        }
    }
    TerrainBlock { size, posts_per_cell: n, heights, water }
}

pub fn terrain_block(world: &WorldspaceInput, quad: &QuadDesc, settings: &LodSettings) -> anyhow::Result<TerrainBlock> {
    match settings.terrain.source {
        TerrainSource::Land => Ok(assemble_block(world, quad, settings)),
        TerrainSource::Btd => {
            let path = settings.terrain.btd_path.as_deref().context("terrain.source=btd needs terrain.btd_path")?;
            let mut btd = BtdFile::open(path).map_err(|e| anyhow::anyhow!("open BTD {path}: {e}"))?;
            btd_source::assemble_block_from_btd(&mut btd, world, quad)
        }
        TerrainSource::Btd4 => {
            let reader = btd4_source::open(settings)?.expect("terrain.source=btd4 always opens a reader");
            btd4_source::assemble_block(&reader, world, quad)
        }
    }
}

fn level_index(level: i32) -> anyhow::Result<usize> {
    match level {
        4 => Ok(0),
        8 => Ok(1),
        16 => Ok(2),
        32 => Ok(3),
        _ => anyhow::bail!("unsupported lodLevel {level}"),
    }
}

/// The 17×17 lattice posts that must stay: the block border, and under-water posts when water is emitted.
fn forced_posts(world: &WorldspaceInput, quad: &QuadDesc, settings: &LodSettings, block: &TerrainBlock) -> Vec<[usize; 2]> {
    let terrain = &settings.terrain;
    let size = block.size;
    if !terrain.protect_cell_borders || size <= 1 {
        return Vec::new();
    }
    let level = quad.quad_level as usize;
    let stride = (2 * level * block.posts_per_cell / 32).max(1);
    let edge = size - 1;
    let wet = terrain.emit_water && !world.no_lod_water && level != 4;
    let mut forced = Vec::new();
    for y in (0..size).step_by(stride) {
        for x in (0..size).step_by(stride) {
            let i = x + y * size;
            let (height, water) = (block.heights[i], block.water[i]);
            if x % edge == 0 || y % edge == 0 || (wet && water < NO_WATER && height < water) {
                forced.push([x, y]);
            }
        }
    }
    forced
}

pub fn build_terrain_mesh_from_block(
    world: &WorldspaceInput,
    quad: &QuadDesc,
    settings: &LodSettings,
    block: TerrainBlock,
) -> anyhow::Result<TerrainMesh> {
    let level = quad.quad_level;
    let index = level_index(level)?;
    let terrain = &settings.terrain;
    let lvl = &terrain.levels[index];
    let cap = i64::from(lvl.max_vertices).min(65535);
    let limit = if terrain.skirts == 0 { cap } else { (cap - 2000).max(512) };
    let forced = forced_posts(world, quad, settings, &block);
    let mut tin = Tin::new(block.size, &block.heights);
    tin.run(lvl.quality, limit, &forced);
    let (posts, raw_tris) = tin.output();

    let n = (block.posts_per_cell * level as usize) as f32;
    let s = 4096.0 / n;
    let mut order: Vec<usize> = (0..posts.len()).collect();
    order.sort_by_key(|&i| posts[i][1] * 4096 + posts[i][0]);
    let mut remap = vec![0u32; posts.len()];
    let mut verts = Vec::with_capacity(posts.len());
    let mut uvs = Vec::with_capacity(posts.len());
    let mut bbox = BBox::empty();
    for (new, &old) in order.iter().enumerate() {
        remap[old] = new as u32;
        let [x, y] = posts[old];
        let (fx, fy) = (x as f32, y as f32);
        let vertex = [fx * s, fy * s, block.heights[x + y * block.size]];
        bbox.grow_vertex(vertex);
        verts.push(vertex);
        uvs.push([fx / n, 1.0 - (fy / n)]);
    }
    let tris: Vec<[u32; 3]> = raw_tris.iter().map(|t| t.map(|i| remap[i as usize])).collect();
    let mut out_tris: Vec<[u16; 3]> = tris.iter().map(|t| t.map(|i| i as u16)).collect();

    if terrain.skirts != 0 {
        let depth = if terrain.skirts < 0 {
            terrain.skirts as f32 / level as f32
        } else {
            terrain.skirts as f32 - (index as f32 - 1.0) * 63.0
        };
        let lower = |v: [f32; 3]| [v[0], v[1], if depth > 0.0 { v[2] - depth } else { depth }];
        for tri in tris.iter().rev() {
            for (a, b) in [(tri[0], tri[1]), (tri[1], tri[2]), (tri[2], tri[0])] {
                let (pa, pb) = (verts[a as usize], verts[b as usize]);
                let outward = if pa[1] == 0.0 && pb[1] == 0.0 {
                    pa[0] < pb[0]
                } else if pa[1] == 4096.0 && pb[1] == 4096.0 {
                    pa[0] > pb[0]
                } else if pa[0] == 0.0 && pb[0] == 0.0 {
                    pa[1] > pb[1]
                } else if pa[0] == 4096.0 && pb[0] == 4096.0 {
                    pa[1] < pb[1]
                } else {
                    continue;
                };
                let (c0, c1) = (verts.len() as u16, (verts.len() + 1) as u16);
                for p in [pa, pb] {
                    let skirt = lower(p);
                    bbox.grow_vertex(skirt);
                    verts.push(skirt);
                }
                uvs.push(uvs[a as usize]);
                uvs.push(uvs[b as usize]);
                let (a, b) = (a as u16, b as u16);
                if outward {
                    out_tris.extend([[b, a, c0], [b, c0, c1]]);
                } else {
                    out_tris.extend([[b, c0, a], [b, c1, c0]]);
                }
            }
        }
    }
    Ok(TerrainMesh { verts, uvs, tris: out_tris, bbox })
}

pub fn build_terrain_mesh(world: &WorldspaceInput, quad: &QuadDesc, settings: &LodSettings) -> anyhow::Result<TerrainMesh> {
    let block = terrain_block(world, quad, settings)?;
    build_terrain_mesh_from_block(world, quad, settings, block)
}

/// One 2-triangle sheet per cell whose water stands above its lowest post, welded; `None` when no cell has water.
pub(crate) fn water_sheet(world: &WorldspaceInput, quad: &QuadDesc, settings: &LodSettings) -> Option<WaterMesh> {
    if !settings.terrain.emit_water || world.no_lod_water {
        return None;
    }
    let level = quad.quad_level;
    let div = level as f32;
    let s = 4096.0 / div;
    let mut verts: Vec<[f32; 3]> = Vec::new();
    let mut tris: Vec<[u32; 3]> = Vec::new();
    let mut segments = Vec::new();
    let mut bbox = BBox::empty();
    for j in 0..level.max(0) {
        for k in 0..level.max(0) {
            let (w, floor) = match world.cell(quad.x + j, quad.y + k) {
                Some(cell) => (cell.water_height, cell.heights.iter().fold(f32::INFINITY, |m, &h| m.min(h))),
                None => (world.water_height, 0.0),
            };
            let emitted = !w.is_nan() && w > floor && w < NO_WATER;
            if !emitted {
                continue;
            }
            let (ox, oy, z) = (j as f32 * s, k as f32 * s, w / div);
            let base = verts.len() as u32;
            let (sw, ne) = ([ox, oy, z], [ox + s, oy + s, z]);
            verts.extend([sw, [ox + s, oy, z], [ox, oy + s, z], ne]);
            bbox.grow_vertex(sw);
            bbox.grow_vertex(ne);
            segments.push(WaterSegment { id: (level * j + k) as u32, first_triangle: tris.len() as u32, triangles: 2 });
            tris.extend([[base, base + 1, base + 2], [base + 1, base + 3, base + 2]]);
        }
    }
    if verts.is_empty() {
        return None;
    }
    let mut welded: Vec<[f32; 3]> = Vec::new();
    let mut seen = std::collections::HashMap::new();
    let remap: Vec<u16> = verts
        .iter()
        .map(|v| {
            *seen.entry(v.map(f32::to_bits)).or_insert_with(|| {
                welded.push(*v);
                (welded.len() - 1) as u16
            })
        })
        .collect();
    let tris = tris.iter().map(|t| t.map(|i| remap[i as usize])).collect();
    Some(WaterMesh { verts: welded, tris, segments, bbox })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::input::CellInput;

    pub(crate) fn quad(x: i32, y: i32, level: i32) -> QuadDesc {
        QuadDesc {
            z_order: 0,
            x,
            y,
            quad_level: level,
            quad_index: 0,
            quad_offset: level as f32 * 4096.0,
            static_indices: Vec::new(),
            statics: Vec::new(),
            out_values: Default::default(),
        }
    }

    pub(crate) fn cell(x: i32, y: i32, height: f32, water: f32) -> CellInput {
        CellInput {
            x,
            y,
            heights: vec![height; 33 * 33],
            vertex_colors: Vec::new(),
            layers: Vec::new(),
            hidden_quadrants: [false; 4],
            water_height: water,
        }
    }

    pub(crate) fn flat_world(cells: i32, height: f32, water: f32) -> WorldspaceInput {
        let cells = (0..cells).flat_map(|y| (0..cells).map(move |x| cell(x, y, height, water))).collect();
        WorldspaceInput::from_cells("W", cells)
    }

    #[test]
    fn block_sizes() {
        assert_eq!(block_size(4, 32), 129);
        assert_eq!(block_size(4, 128), 513);
        assert_eq!(block_size(8, 128), 1025);
        assert_eq!(block_size(32, 32), 1025);
        let block = assemble_block(&flat_world(4, 10.0, 0.0), &quad(0, 0, 4), &LodSettings::fo4_default());
        assert_eq!((block.posts_per_cell, block.size, block.heights.len(), block.water.len()), (32, 129, 16641, 16641));
        assert_eq!(block.heights[128 + 128 * 129], 2.5);
    }

    #[test]
    fn a_missing_cell_after_a_present_one_resets_their_shared_posts() {
        let mut world = WorldspaceInput::from_cells("W", vec![cell(0, 0, 8.0, 40.0)]);
        world.water_height = 4.0;
        let block = assemble_block(&world, &quad(0, 0, 4), &LodSettings::fo4_default());
        assert_eq!(block.heights[31 + 31 * 129], 2.0);
        // Post 32 on row 0 is shared with cell (1, 0), visited later and missing.
        assert_eq!((block.heights[32], block.water[32]), (0.0, 1.0));
        assert_eq!(block.water[0], 10.0);
    }

    #[test]
    fn flat_quads_keep_the_border_lattice_and_skirt_it() {
        let world = flat_world(16, 10.0, -3.4028235e38);
        let mesh = build_terrain_mesh(&world, &quad(0, 0, 16), &LodSettings::fo4_default()).unwrap();
        assert_eq!((mesh.verts.len(), mesh.tris.len()), (192, 190));
        for at in [[0.0, 2048.0], [4096.0, 2048.0], [2048.0, 0.0], [2048.0, 4096.0]] {
            assert!(mesh.verts.iter().any(|v| v[0] == at[0] && v[1] == at[1]));
        }
        assert!(mesh.verts.iter().any(|v| v[2] == 0.625 - 193.0));
    }

    #[test]
    fn under_water_posts_are_forced() {
        let mut world = flat_world(16, -10.0, 100.0);
        world.water_height = 100.0;
        let mesh = build_terrain_mesh(&world, &quad(0, 0, 16), &LodSettings::fo4_default()).unwrap();
        assert_eq!((mesh.verts.len(), mesh.tris.len()), (417, 640));
    }

    #[test]
    fn skirt_depth_rules() {
        let mut settings = LodSettings::fo4_default();
        settings.terrain.skirts = 100;
        let mesh = build_terrain_mesh(&flat_world(32, 64.0, 0.0), &quad(0, 0, 32), &settings).unwrap();
        assert_eq!(mesh.bbox.min[2], -26.0);
        settings.terrain.skirts = -200;
        let mesh = build_terrain_mesh(&flat_world(4, 64.0, 0.0), &quad(0, 0, 4), &settings).unwrap();
        assert_eq!(mesh.bbox.min[2], -50.0);
        settings.terrain.skirts = 0;
        let mesh = build_terrain_mesh(&flat_world(4, 64.0, 0.0), &quad(0, 0, 4), &settings).unwrap();
        assert_eq!((mesh.verts.len(), mesh.tris.len()), (64, 62));
    }

    #[test]
    fn flooded_cells_weld_into_one_sheet() {
        let world = flat_world(16, -100.0, 0.0);
        let water = water_sheet(&world, &quad(0, 0, 16), &LodSettings::fo4_default()).unwrap();
        assert_eq!((water.verts.len(), water.tris.len(), water.segments.len()), (289, 512, 256));
        assert_eq!((water.bbox.min[0], water.bbox.max[0], water.bbox.max[1]), (0.0, 4096.0, 4096.0));
        assert!(water.tris.iter().flatten().all(|&i| (i as usize) < water.verts.len()));
        assert_eq!((water.segments[17].id, water.segments[17].first_triangle), (17, 34));
    }

    #[test]
    fn landless_quads_take_the_world_water() {
        let cells = (40..44).flat_map(|y| (40..44).map(move |x| cell(x, y, 100.0, 50.0))).collect();
        let mut world = WorldspaceInput::from_cells("W", cells);
        world.water_height = 50.0;
        let water = water_sheet(&world, &quad(0, 0, 16), &LodSettings::fo4_default()).unwrap();
        assert_eq!(water.tris.len(), 512);
        world.no_lod_water = true;
        assert!(water_sheet(&world, &quad(0, 0, 16), &LodSettings::fo4_default()).is_none());
    }
}
