use anyhow::{Context, ensure};
use terrain_native::btd4::Btd4Reader;

use super::terrain_lod::{TerrainBlock, block_size};
use crate::{
    descriptors::QuadDesc,
    input::WorldspaceInput,
    settings::{LodSettings, TerrainSource},
};

pub fn open(settings: &LodSettings) -> anyhow::Result<Option<Btd4Reader>> {
    if settings.terrain.source != TerrainSource::Btd4 {
        return Ok(None);
    }
    let path = settings
        .terrain
        .btd4_path
        .as_deref()
        .context("terrain.source=btd4 requires terrain.btd4_path")?;
    Btd4Reader::open(std::path::Path::new(path))
        .map(Some)
        .map_err(|e| anyhow::anyhow!("BTD4 {path}: {e}"))
}

pub fn assemble_block(
    btd: &Btd4Reader,
    world: &WorldspaceInput,
    quad: &QuadDesc,
) -> anyhow::Result<TerrainBlock> {
    ensure!(
        btd.header()
            .worldspace_editor_id
            .eq_ignore_ascii_case(&world.editor_id),
        "BTD4 worldspace differs from LOD world"
    );
    let level = quad.quad_level as usize;
    ensure!(
        [4, 8, 16, 32].contains(&level),
        "Unsupported BTD4 LOD level {level}"
    );
    let (ppc, _) = super::btd_source::posts_per_cell_for_level(level);
    let size = block_size(level, ppc);
    let mut heights = vec![0.0; size * size];
    let mut water = vec![world.water_height / level as f32; size * size];
    let mut covered = vec![false; size * size];
    for row in -1..=level as i32 {
        for col in -1..=level as i32 {
            let xy = (quad.x + col, quad.y + row);
            let dense = btd
                .cell(xy.0, xy.1)
                .map(|c| c.heights.context("BTD4 cell lacks heights"))
                .transpose()?;
            let land = world.cell(xy.0, xy.1);
            let interior = col >= 0 && row >= 0 && col < level as i32 && row < level as i32;
            if !interior && dense.is_none() {
                continue;
            }
            let range = |cell: i32| {
                if cell < 0 {
                    ppc..=ppc
                } else if cell == level as i32 {
                    0..=0
                } else {
                    0..=ppc
                }
            };
            for y in range(row) {
                for x in range(col) {
                    let index = (row * ppc as i32 + y as i32) as usize * size
                        + (col * ppc as i32 + x as i32) as usize;
                    if interior {
                        water[index] =
                            land.map_or(world.water_height, |c| c.water_height) / level as f32;
                    }
                    if let Some(samples) = &dense {
                        heights[index] = (btd.header().height_min
                            + f32::from(samples[(y * 128 / ppc) * 129 + x * 128 / ppc])
                                * btd.header().height_scale)
                            / level as f32;
                        covered[index] = true;
                    } else if !covered[index] {
                        heights[index] = land.map_or(0.0, |c| {
                            land_height(
                                &c.heights,
                                x as f32 * 32.0 / ppc as f32,
                                y as f32 * 32.0 / ppc as f32,
                            )
                        }) / level as f32;
                    }
                }
            }
        }
    }
    Ok(TerrainBlock {
        size,
        posts_per_cell: ppc,
        heights,
        water,
    })
}

fn land_height(heights: &[f32], x: f32, y: f32) -> f32 {
    let ix = (x as usize).min(31);
    let iy = (y as usize).min(31);
    let (fx, fy) = (x - ix as f32, y - iy as f32);
    let [a, b, c, d] = [
        heights[iy * 33 + ix],
        heights[iy * 33 + ix + 1],
        heights[(iy + 1) * 33 + ix],
        heights[(iy + 1) * 33 + ix + 1],
    ];
    if fx >= fy {
        a + (b - a) * fx + (d - b) * fy
    } else {
        a + (d - c) * fx + (c - a) * fy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use terrain_native::btd4::{Btd4Header, Btd4Writer, CellChannels};

    #[test]
    fn btd4_lod_uses_fo4_cell_origin_dense_edges_and_all_levels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("W.btd4");
        let mut writer = Btd4Writer::with_external_geometry(
            Btd4Header {
                density: 128,
                height_min: -1000.0,
                height_scale: 0.5,
                worldspace_editor_id: "W".into(),
                plugin_names: vec!["Test.esm".into()],
                cell_min_x: -4,
                cell_max_x: -4,
                cell_min_y: -4,
                cell_max_y: -4,
            },
            &dir.path().join("spill"),
        )
        .unwrap();
        writer
            .add_cell(
                -4,
                -4,
                CellChannels {
                    heights: Some(
                        (0..129)
                            .flat_map(|y| (0..129).map(move |x| (x + y * 2) as u16))
                            .collect(),
                    ),
                    raw_terrain: None,
                    alphas: None,
                    layers: None,
                    gcvr: None,
                    colors: None,
                    grass_points: None,
                },
            )
            .unwrap();
        writer.finish(&path).unwrap();
        let btd = Btd4Reader::open(&path).unwrap();
        let world = WorldspaceInput::from_cells("W", vec![]);
        for level in [4, 8, 16, 32] {
            let quad = QuadDesc {
                z_order: 0,
                x: -4,
                y: -4,
                quad_level: level,
                quad_index: 0,
                quad_offset: level as f32 * 4096.0,
                static_indices: vec![],
                statics: vec![],
                out_values: Default::default(),
            };
            let block = assemble_block(&btd, &world, &quad).unwrap();
            let ppc = block.posts_per_cell;
            assert_eq!(block.size, ppc * level as usize + 1);
            assert!(block.size <= 1025);
            assert_eq!(block.heights[0] * level as f32, -1000.0);
            assert_eq!(block.heights[ppc] * level as f32, -936.0);
            assert_eq!(block.heights[ppc * block.size + ppc] * level as f32, -808.0);
            assert_eq!(block.heights[(ppc + 1) * block.size + ppc + 1], 0.0);
            let wrong = WorldspaceInput::from_cells("Other", vec![]);
            assert!(assemble_block(&btd, &wrong, &quad).is_err());
            let west = QuadDesc {
                x: quad.x - level,
                ..quad
            };
            let adjacent = assemble_block(&btd, &world, &west).unwrap();
            for y in 0..=ppc {
                assert_eq!(
                    adjacent.heights[y * adjacent.size + adjacent.size - 1],
                    block.heights[y * block.size]
                );
            }
        }
    }

    #[test]
    fn native_fallback_follows_land_triangles() {
        let mut heights = vec![0.0; 33 * 33];
        heights[34] = 16.0;
        assert_eq!(land_height(&heights, 0.5, 0.5), 8.0);
        assert_eq!(land_height(&heights, 0.75, 0.25), 4.0);
        assert_eq!(land_height(&heights, 0.25, 0.75), 4.0);
    }
}
