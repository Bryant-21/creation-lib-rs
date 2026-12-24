//! Terrain LOD: per-quad height blocks, decimated `.btr` meshes and their textures.

pub mod btd4_source;
pub mod btd_source;
pub mod dense_textures;
mod external_recipe;
pub mod external_textures;
mod greedy_tin;
pub mod terrain_lod;
pub mod textures;

use crate::descriptors::QuadDesc;
use crate::naming;
use crate::output::btr::{build_btr_nif, build_btr_nif_with_water};
use crate::progress::{QuadCtx, QuadOutputs};

/// RMAOS of an uncovered external texel: the LAND fallback's rough, non-metal, unoccluded dielectric.
const UNCOVERED_RMAOS: [u8; 4] = [191, 0, 255, 10];

pub fn generate_quad_with(
    quad: &QuadDesc,
    ctx: &QuadCtx,
    dense: Option<&dense_textures::DenseTerrainSource>,
    btd4: Option<&terrain_native::btd4::Btd4Reader>,
    external: Option<&external_textures::ExternalTerrainSource>,
) -> anyhow::Result<QuadOutputs> {
    let (world, settings) = (ctx.world, ctx.settings);
    let level = quad.quad_level;
    let season = match settings.global.season.as_deref() {
        Some(season) if !season.is_empty() => format!(".{season}"),
        _ => String::new(),
    };
    let block = match btd4 {
        Some(reader) => btd4_source::assemble_block(reader, world, quad)?,
        None => terrain_lod::terrain_block(world, quad, settings)?,
    };
    let dense_block = dense.map(|_| block.clone());
    let mesh = terrain_lod::build_terrain_mesh_from_block(world, quad, settings, block)?;
    if mesh.verts.is_empty() {
        return Ok(QuadOutputs::default());
    }

    let name = &world.editor_id;
    let (x, y) = (quad.x, quad.y);
    let out = |rel: &str| ctx.paths.output_dir.join(rel.replace('\\', "/"));
    let diffuse_name = naming::terrain_diffuse(name, level, x, y, &season);
    let msn_name = naming::terrain_msn(name, level, x, y, &season);
    let scale = level as f32;
    let mut nif = match terrain_lod::water_sheet(world, quad, settings) {
        Some(water) => build_btr_nif_with_water(
            &mesh.verts, &mesh.uvs, &mesh.tris, &diffuse_name, &msn_name, &mesh.bbox, scale, 0.0, &water,
        )?,
        None => build_btr_nif(&mesh.verts, &mesh.uvs, &mesh.tris, &diffuse_name, &msn_name, &mesh.bbox, scale, 0.0)?,
    };
    let btr_path = out(&naming::btr(name, level, x, y));
    if let Some(parent) = btr_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    nif.save(Some(btr_path.clone())).map_err(|e| anyhow::anyhow!("btr save: {e}"))?;

    let size = settings.terrain.levels[textures::lod_index(level)].diffuse_size.max(1);
    let external_path = external.zip(btd4);
    let dense_tile = match (external_path, dense, &dense_block) {
        (Some((source, reader)), _, _) => Some(source.composite(reader, quad, size)?),
        (None, Some(source), Some(block)) => Some(dense_textures::composite_quad_dense(source, quad, block, size)?),
        _ => None,
    };
    let (diffuse_path, msn_path) = (out(&diffuse_name), out(&msn_name));
    let mut written = vec![diffuse_path.clone(), msn_path.clone()];
    match dense_tile {
        Some(mut tile) if tile.uncovered.contains(&false) => {
            let land = if tile.uncovered.contains(&true) {
                Some(textures::composite_quad_at(world, quad, settings, ctx.paths, tile.size, tile.size)?)
            } else {
                None
            };
            if let (Some(_), Some(land)) = (external_path, &land) {
                for i in (0..tile.uncovered.len()).filter(|&i| tile.uncovered[i]) {
                    tile.normal_rgba[4 * i..4 * i + 4].copy_from_slice(&land.normal_rgba[4 * i..4 * i + 4]);
                    tile.rmaos_rgba[4 * i..4 * i + 4].copy_from_slice(&UNCOVERED_RMAOS);
                }
            }
            let rmaos_path = out(&naming::terrain_rmaos(name, level, x, y, &season));
            let glow_path = out(&naming::terrain_glow(name, level, x, y, &season));
            let paths = dense_textures::DenseTilePaths {
                diffuse: &diffuse_path,
                msn: &msn_path,
                rmaos: &rmaos_path,
                glow: &glow_path,
            };
            let glows = dense_textures::write_dense_tile(&tile, land.as_ref(), &paths, settings, level)?;
            written.push(rmaos_path);
            if glows {
                written.push(glow_path);
            }
        }
        _ => {
            let tile = textures::composite_quad(world, quad, settings, ctx.paths)?;
            textures::write_tile_dds(&tile, &diffuse_path, &msn_path, settings, level)?;
        }
    }
    Ok(QuadOutputs { meshes: vec![btr_path], textures: written, object_lod: None })
}

pub fn generate_quad(quad: &QuadDesc, ctx: &QuadCtx) -> anyhow::Result<QuadOutputs> {
    let btd4 = btd4_source::open(ctx.settings)?;
    let external = external_textures::ExternalTerrainSource::load(ctx.settings)?;
    generate_quad_with(quad, ctx, None, btd4.as_ref(), external.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::LodPaths;
    use crate::settings::LodSettings;
    use nif_core_native::model::{NifFile, NifValue};
    use terrain_lod::tests::{flat_world, quad};

    fn vec3(value: Option<&NifValue>) -> [f64; 3] {
        match value {
            Some(NifValue::Vec3(v)) => v.map(f64::from),
            Some(NifValue::Struct(v)) => ["x", "y", "z"].map(|k| number(&v[k])),
            other => panic!("not a vector: {other:?}"),
        }
    }

    fn vertex_z(vertex: &NifValue) -> f64 {
        let NifValue::Struct(fields) = vertex else { panic!("vertex {vertex:?}") };
        vec3(fields.get("Vertex"))[2]
    }

    fn number(value: &NifValue) -> f64 {
        match value {
            NifValue::Float(v) => *v,
            other => other.as_i64() as f64,
        }
    }

    #[test]
    fn dry_level_4_quad_writes_one_btr_and_two_textures() {
        let mut world = flat_world(4, 0.0, 100.0);
        for cell in world.cells_mut() {
            cell.vertex_colors = vec![[255; 3]; 33 * 33];
        }
        world.no_lod_water = true;
        let settings = LodSettings::fo4_default();
        let game = crate::game::Game::fo4();
        let output = tempfile::tempdir().unwrap();
        let paths = LodPaths { data_dirs: vec![], output_dir: output.path().into(), source_data_dir: None };
        let ctx = QuadCtx { world: &world, settings: &settings, game: &game, paths: &paths, level: 4 };
        let files = generate_quad_with(&quad(0, 0, 4), &ctx, None, None, None).unwrap();
        assert_eq!(files.meshes.len(), 1);
        assert!(files.meshes[0].to_string_lossy().ends_with("W.4.0.0.btr"));
        assert_eq!(files.textures.len(), 2);
        assert!(files.textures[1].to_string_lossy().ends_with("W.4.0.0_msn.dds"));
        assert!(files.meshes.iter().chain(&files.textures).all(source_vfs::is_file));

        let nif = NifFile::load(&files.meshes[0]).unwrap();
        assert!(nif.blocks.iter().all(|b| b.get_field("Name") != Some(&NifValue::String("WATER".into()))));
        let land = &nif.blocks[1];
        assert_eq!(vec3(land.get_field("Translation")), [0.0, 0.0, -638.0]);
        let Some(NifValue::Struct(sphere)) = land.get_field("Bounding Sphere") else { panic!() };
        assert_eq!(vec3(sphere.get("Center")), [2048.0, 2048.0, 0.0]);
        assert!((number(&sphere["Radius"]) - 2900.698).abs() < 1e-3);
        assert_eq!(vec3(nif.blocks[5].get_field("Position")), [8192.0, 8192.0, -638.0]);
        assert_eq!(vec3(nif.blocks[5].get_field("Extent")), [8192.0, 8192.0, 638.0]);
        let vertices = land.vertex_data();
        assert_eq!(vertices.len(), 192);
        assert!(vertices.iter().all(|v| [159.5, -159.5].contains(&vertex_z(v))));
    }
}
