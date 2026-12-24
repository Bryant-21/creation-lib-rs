use super::{
    dense_textures::DenseTile,
    external_recipe::{Recipe, cross, mix, normalize, read_recipes},
};
use crate::{
    descriptors::QuadDesc,
    settings::{LodSettings, TerrainSource},
};
use anyhow::{Context, Result, anyhow, ensure};
use terrain_native::{
    btd4::Btd4Reader,
    unreal::{
        Affine,
        archive::{Component, Index},
    },
};

pub struct ExternalTerrainSource {
    index: Index,
    recipes: Vec<Recipe>,
}
struct Tile {
    heights: Vec<u16>,
    normals: Vec<u8>,
    paint: Vec<Vec<u8>>,
    target: Affine,
    unreal: Affine,
    basis: [[f64; 3]; 3],
    size: usize,
    section: [f64; 2],
    recipe: usize,
}

fn matrix(value: &serde_json::Value) -> Result<Affine> {
    let matrix: Affine = serde_json::from_value(value.clone())?;
    ensure!(
        matrix.iter().flatten().all(|v| v.is_finite()),
        "Nonfinite terrain transform"
    );
    Ok(matrix)
}
fn transform(matrix: Affine, local: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|r| matrix[r][3] + (0..3).map(|c| matrix[r][c] * local[c]).sum::<f64>())
}
fn interpolate(side: usize, local: [f64; 2], sample: impl Fn(usize) -> f32) -> f32 {
    let [x, y] = local.map(|v| v.clamp(0.0, (side - 1) as f64));
    let (ix, iy) = (x.floor() as usize, y.floor() as usize);
    let (nx, ny) = ((ix + 1).min(side - 1), (iy + 1).min(side - 1));
    mix(
        mix(
            sample(iy * side + ix),
            sample(iy * side + nx),
            (x - ix as f64) as f32,
        ),
        mix(
            sample(ny * side + ix),
            sample(ny * side + nx),
            (x - ix as f64) as f32,
        ),
        (y - iy as f64) as f32,
    )
}
impl Tile {
    fn load(archive: Component, recipes: &[Recipe]) -> Result<Self> {
        let meta = &archive.metadata;
        let target = matrix(&meta["local_to_target"])?;
        let unreal = matrix(&meta["local_to_unreal"])?;
        let basis: [[f64; 3]; 3] =
            serde_json::from_value(meta["local_to_unreal_no_scaling"].clone())?;
        ensure!(
            basis.iter().flatten().all(|v| v.is_finite()),
            "Nonfinite terrain normal frame"
        );
        let size = meta["size_quads"]
            .as_u64()
            .context("Missing landscape size")? as usize;
        ensure!(
            (1..=2048).contains(&size)
                && target[0][2] == 0.0
                && target[1][2] == 0.0
                && (target[0][0] * target[1][1] - target[0][1] * target[1][0]).abs() > 1e-12,
            "Invalid terrain heightfield transform"
        );
        let section: [f64; 2] = serde_json::from_value(meta["section_base"].clone())?;
        ensure!(
            section.iter().all(|v| v.is_finite()),
            "Invalid terrain section origin"
        );
        let instances = meta["material_instances"]
            .as_array()
            .context("Missing landscape material binding")?;
        ensure!(
            instances.len() == 1,
            "Landscape material LOD bindings are unsupported"
        );
        let material = instances[0]["ObjectPath"]
            .as_str()
            .context("Invalid landscape material identity")?;
        let recipe = recipes
            .iter()
            .position(|r| r.materials.iter().any(|m| m == material))
            .context("No verified material for landscape component")?;
        for (field, encoding, stride) in [("heights", "u16le", 2), ("normals", "unorm8_xy", 2)] {
            ensure!(
                meta["grids"][field]["side"] == size + 1,
                "Landscape grid differs from component"
            );
            archive
                .grid(&meta["grids"][field], encoding, stride)
                .map_err(anyhow::Error::msg)?;
        }
        let layers = meta["grids"]["layers"]
            .as_array()
            .context("Missing landscape paint grids")?;
        for layer in layers {
            ensure!(
                layer["side"] == size + 1,
                "Landscape paint grid differs from component"
            );
            let bytes = archive
                .grid(layer, "unorm8", 1)
                .map_err(anyhow::Error::msg)?;
            ensure!(
                layer["layer_name"] != "Visibility" || bytes.iter().all(|&v| v == 0),
                "Landscape holes cannot be baked as solid terrain"
            );
        }
        for name in &recipes[recipe].paint {
            ensure!(
                name.is_empty() || layers.iter().filter(|l| l["layer_name"] == *name).count() == 1,
                "Missing or ambiguous landscape paint {name}"
            );
        }
        let heights = archive
            .grid(&meta["grids"]["heights"], "u16le", 2)
            .map_err(anyhow::Error::msg)?
            .chunks_exact(2)
            .map(|v| u16::from_le_bytes([v[0], v[1]]))
            .collect();
        let normals = archive
            .grid(&meta["grids"]["normals"], "unorm8_xy", 2)
            .map_err(anyhow::Error::msg)?
            .to_vec();
        let paint = recipes[recipe]
            .paint
            .iter()
            .map(|name| -> Result<Vec<u8>> {
                if name.is_empty() {
                    return Ok(Vec::new());
                }
                let layer = layers.iter().find(|l| l["layer_name"] == *name).unwrap();
                Ok(archive
                    .grid(layer, "unorm8", 1)
                    .map_err(anyhow::Error::msg)?
                    .to_vec())
            })
            .collect::<Result<Vec<_>>>()?;
        for r in 0..3 {
            for c in 0..4 {
                let expected = unreal[r][c] * 800.0 / 1143.0 * if r == 1 { -1.0 } else { 1.0 };
                ensure!(
                    (expected - target[r][c]).abs() < 1e-6,
                    "Landscape component transforms disagree"
                );
            }
        }
        Ok(Self {
            heights,
            normals,
            paint,
            target,
            unreal,
            basis,
            size,
            section,
            recipe,
        })
    }
    fn local(&self, world: [f64; 2]) -> Option<[f64; 2]> {
        let m = self.target;
        let [x, y] = [world[0] - m[0][3], world[1] - m[1][3]];
        let determinant = m[0][0] * m[1][1] - m[0][1] * m[1][0];
        let local = [
            (x * m[1][1] - y * m[0][1]) / determinant,
            (y * m[0][0] - x * m[1][0]) / determinant,
        ];
        local
            .iter()
            .all(|&v| v >= -1e-6 && v <= self.size as f64 + 1e-6)
            .then_some(local)
    }
    fn shade(
        &self,
        local: [f64; 2],
        recipe: &Recipe,
        footprint: f64,
    ) -> Result<super::external_recipe::Material> {
        self.shade_at_height(local, recipe, footprint, None)
    }
    fn shade_at_height(
        &self,
        local: [f64; 2],
        recipe: &Recipe,
        footprint: f64,
        world_z: Option<f64>,
    ) -> Result<super::external_recipe::Material> {
        let height = interpolate(self.size + 1, local, |i| f32::from(self.heights[i]));
        let mut world = transform(
            self.unreal,
            [local[0], local[1], (f64::from(height) - 32768.0) / 128.0],
        );
        if let Some(z) = world_z {
            world[2] = z;
        }
        let nxy: [f32; 2] = std::array::from_fn(|c| {
            interpolate(self.size + 1, local, |i| {
                f32::from(self.normals[i * 2 + c]) / 255.0
            }) * 2.0
                - 1.0
        });
        let n = [
            nxy[0],
            nxy[1],
            (1.0 - nxy[0] * nxy[0] - nxy[1] * nxy[1]).max(0.0).sqrt(),
        ];
        let t = normalize([n[2], 0.0, -n[0]]);
        let basis = [t, cross(n, t), n]
            .map(|v| std::array::from_fn(|r| (0..3).map(|c| self.basis[r][c] as f32 * v[c]).sum()));
        let mut paint = [0.0; 10];
        for (i, bytes) in self
            .paint
            .iter()
            .enumerate()
            .filter(|(_, bytes)| !bytes.is_empty())
        {
            paint[i] = interpolate(self.size + 1, local, |p| f32::from(bytes[p]) / 255.0);
        }
        let local_footprint = footprint
            / (self.unreal[0][0].hypot(self.unreal[1][0]))
                .min(self.unreal[0][1].hypot(self.unreal[1][1]));
        Ok(recipe.shade(
            world,
            [local[0] + self.section[0], local[1] + self.section[1]],
            basis,
            paint,
            footprint,
            local_footprint,
        ))
    }
}

impl ExternalTerrainSource {
    pub fn load(settings: &LodSettings) -> Result<Option<Self>> {
        if settings.terrain.source != TerrainSource::Btd4 {
            return Ok(None);
        }
        let path = settings
            .terrain
            .btd4_path
            .as_deref()
            .context("Missing external BTD4 path")?;
        let index = Index::open(std::path::Path::new(path)).map_err(anyhow::Error::msg)?;
        let frame = matrix(&index.metadata["unreal_to_target"])?;
        let scale = 800.0 / 1143.0;
        for r in 0..3 {
            for c in 0..4 {
                let expected = if r == c {
                    if r == 1 { -scale } else { scale }
                } else {
                    0.0
                };
                ensure!(
                    (frame[r][c] - expected).abs() < 1e-8,
                    "External terrain material frame has not been verified"
                );
            }
        }
        let recipes = read_recipes(&index)?;
        Ok(Some(Self { index, recipes }))
    }

    pub fn composite(&self, btd: &Btd4Reader, quad: &QuadDesc, size: u32) -> Result<DenseTile> {
        ensure!(
            self.index.metadata["worldspace"] == btd.header().worldspace_editor_id,
            "External terrain world identity mismatch"
        );
        ensure!(
            (1..=8192).contains(&size),
            "Invalid external terrain LOD texture size"
        );
        let origin = [f64::from(quad.x) * 4096.0, f64::from(quad.y) * 4096.0];
        let units = f64::from(quad.quad_level) * 4096.0;
        let mut tiles = Vec::new();
        for (i, c) in self.index.components.iter().enumerate() {
            if c.bounds[0] < origin[0] + units
                && c.bounds[2] > origin[0]
                && c.bounds[1] < origin[1] + units
                && c.bounds[3] > origin[1]
            {
                tiles.push(Tile::load(
                    self.index.component(i).map_err(anyhow::Error::msg)?,
                    &self.recipes,
                )?);
            }
        }
        let n = size as usize;
        let texel = units / f64::from(size);
        let subs = (texel / 32.0).ceil().clamp(1.0, 4.0) as usize;
        let mut result = DenseTile {
            size,
            diffuse_rgba: vec![0; n * n * 4],
            normal_rgba: vec![0; n * n * 4],
            rmaos_rgba: vec![0; n * n * 4],
            glow_rgba: None,
            uncovered: vec![true; n * n],
            warnings: vec![],
        };
        let encode = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        for row in 0..n {
            for col in 0..n {
                let mut rgb = [0.0; 3];
                let mut normal = [0.0; 3];
                let mut roughness = 0.0;
                let mut specular = 0.0;
                let mut count = 0;
                for sy in 0..subs {
                    for sx in 0..subs {
                        let world = [
                            origin[0] + (col as f64 + (sx as f64 + 0.5) / subs as f64) * texel,
                            origin[1]
                                + (n as f64 - row as f64 - 1.0 + (sy as f64 + 0.5) / subs as f64)
                                    * texel,
                        ];
                        if !btd.contains_cell(
                            (world[0] / 4096.0).floor() as i32,
                            (world[1] / 4096.0).floor() as i32,
                        ) {
                            continue;
                        }
                        let (tile, local) = tiles
                            .iter()
                            .find_map(|tile| tile.local(world).map(|local| (tile, local)))
                            .ok_or_else(|| anyhow!("Uncovered BTD4 material at {world:?}"))?;
                        let sample = tile.shade(
                            local,
                            &self.recipes[tile.recipe],
                            texel / subs as f64 * 1143.0 / 800.0,
                        )?;
                        ensure!(
                            sample
                                .colour
                                .iter()
                                .chain(&sample.normal)
                                .chain([&sample.roughness, &sample.specular])
                                .all(|v| v.is_finite()),
                            "Nonfinite landscape material sample"
                        );
                        for c in 0..3 {
                            rgb[c] += sample.colour[c];
                            normal[c] += sample.normal[c];
                        }
                        roughness += sample.roughness.powi(4);
                        specular += sample.specular;
                        count += 1;
                    }
                }
                if count == 0 {
                    continue;
                }
                let inv = 1.0 / count as f32;
                normal = normal.map(|v| v * inv);
                let length = normal
                    .iter()
                    .map(|v| v * v)
                    .sum::<f32>()
                    .sqrt()
                    .clamp(0.001, 1.0);
                normal = normalize(normal);
                roughness = (roughness * inv + (1.0 - length) / length)
                    .min(1.0)
                    .sqrt()
                    .sqrt();
                let pixel = row * n + col;
                let i = pixel * 4;
                for c in 0..3 {
                    result.diffuse_rgba[i + c] = encode((rgb[c] * inv).powf(1.0 / 2.2));
                }
                result.diffuse_rgba[i + 3] = 255;
                result.normal_rgba[i..i + 4].copy_from_slice(&[
                    encode(normal[0] * 0.5 + 0.5),
                    encode(normal[2] * 0.5 + 0.5),
                    encode(normal[1] * 0.5 + 0.5),
                    255,
                ]);
                result.rmaos_rgba[i..i + 4].copy_from_slice(&[
                    encode(roughness),
                    0,
                    255,
                    encode(specular * inv * 0.08),
                ]);
                result.uncovered[pixel] = false;
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn external_grid_preserves_endpoints_and_bilinear_weights() {
        let values = [0.0, 1.0, 2.0, 4.0];
        assert_eq!(interpolate(2, [0.5, 0.5], |i| values[i]), 1.75);
        assert_eq!(interpolate(2, [1.0, 1.0], |i| values[i]), 4.0);
    }
    #[test]
    #[ignore = "requires converted installed-source terrain"]
    fn installed_external_material_lod() {
        let path = std::env::var("MK_EXTERNAL_TERRAIN").unwrap();
        let mut settings = LodSettings::fo4_default();
        settings.terrain.source = TerrainSource::Btd4;
        settings.terrain.btd4_path = Some(path.clone());
        let source = ExternalTerrainSource::load(&settings).unwrap().unwrap();
        let btd = Btd4Reader::open(std::path::Path::new(&path)).unwrap();
        let h = btd.header();
        let quad = QuadDesc {
            x: h.cell_min_x,
            y: h.cell_min_y,
            quad_level: 4,
            quad_offset: 16384.0,
            z_order: 0,
            quad_index: 0,
            static_indices: vec![],
            statics: vec![],
            out_values: Default::default(),
        };
        let tile = source.composite(&btd, &quad, 128).unwrap();
        assert!(tile.uncovered.iter().any(|v| !*v));
        assert!(
            tile.rmaos_rgba
                .chunks_exact(4)
                .any(|v| v[2] == 255 && v[3] > 0)
        );
        assert!(tile.diffuse_rgba.chunks_exact(4).any(|v| v[0] != v[1]));
        assert!(
            tile.normal_rgba
                .chunks_exact(4)
                .filter(|v| v[3] == 255)
                .all(|v| v[1] > 127)
        );
        if let Ok(path) = std::env::var("MK_EXTERNAL_TERRAIN_GPU_REFERENCE") {
            let samples = source_vfs::read_to_string(path).unwrap();
            let mut count = 0;
            for line in samples
                .lines()
                .filter_map(|line| line.strip_prefix("sample,"))
            {
                let fields: Vec<f64> = line.split(',').map(|v| v.parse().unwrap()).collect();
                assert_eq!(fields.len(), 9);
                let xy = [fields[0], fields[1]];
                let tile = source
                    .index
                    .components
                    .iter()
                    .enumerate()
                    .find_map(|(i, c)| {
                        if xy[0] < c.bounds[0]
                            || xy[0] > c.bounds[2]
                            || xy[1] < c.bounds[1]
                            || xy[1] > c.bounds[3]
                        {
                            return None;
                        }
                        Some(
                            Tile::load(source.index.component(i).unwrap(), &source.recipes)
                                .unwrap(),
                        )
                    })
                    .unwrap();
                let material = tile
                    .shade_at_height(
                        tile.local(xy).unwrap(),
                        &source.recipes[tile.recipe],
                        32.0 * 1143.0 / 800.0,
                        Some(0.0),
                    )
                    .unwrap();
                let actual = [
                    material.colour[0],
                    material.colour[1],
                    material.colour[2],
                    material.roughness,
                    material.normal[0],
                    material.normal[1],
                    material.normal[2],
                ];
                for (c, (actual, expected)) in actual.iter().zip(&fields[2..]).enumerate() {
                    assert!(
                        (f64::from(*actual) - expected).abs() < 0.015,
                        "GPU sample {count}, channel {c}: CPU {actual}, GPU {expected}"
                    );
                }
                count += 1;
            }
            assert!(count >= 4);
            println!("Compared {count} far terrain samples against the Fusion GPU shader");
        }
        let output = tempfile::tempdir().unwrap();
        let paths = crate::progress::LodPaths {
            data_dirs: vec![],
            output_dir: output.path().into(),
            source_data_dir: None,
        };
        let mut world = crate::input::WorldspaceInput::from_cells(&h.worldspace_editor_id, vec![]);
        world.no_lod_water = true;
        let game = crate::game::Game::fo4();
        for level in &mut settings.terrain.levels {
            level.diffuse_size = 128;
            level.normal_size = 128;
        }
        for level in [4, 8, 16, 32] {
            let quad = QuadDesc {
                x: h.cell_min_x.div_euclid(level) * level,
                y: h.cell_min_y.div_euclid(level) * level,
                quad_level: level,
                quad_offset: level as f32 * 4096.0,
                ..quad.clone()
            };
            let ctx = crate::progress::QuadCtx {
                world: &world,
                settings: &settings,
                game: &game,
                paths: &paths,
                level,
            };
            let files =
                super::super::generate_quad_with(&quad, &ctx, None, Some(&btd), Some(&source))
                    .unwrap();
            assert_eq!(files.meshes.len(), 1);
            assert_eq!(files.textures.len(), 3);
            let mesh = nif_core_native::model::NifFile::load(&files.meshes[0]).unwrap();
            assert!(!mesh.blocks.is_empty());
            for file in &files.textures {
                let texture = directxtex_native::read_dds_mips_rgba8(file).unwrap();
                assert_eq!((texture.width, texture.height), (128, 128));
                if file.to_string_lossy().ends_with("_msn.dds") {
                    assert!(texture.mips[0].2[1] > 240, "Uncovered LAND normal must point up");
                }
                if file.to_string_lossy().ends_with("_rmaos.dds") {
                    assert!(texture.mips[0].2[2] > 240 && texture.mips[0].2[3] > 0,
                        "Uncovered LAND must retain ambient visibility and dielectric reflectance");
                }
            }
        }
        println!(
            "Verified BTR and three DDS outputs at LOD4/8/16/32: {}",
            output.keep().display()
        );
    }
}
