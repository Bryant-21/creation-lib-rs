use std::collections::BTreeMap;

use crate::atlas::AtlasResult;
use crate::billboards::BillboardManifest;
use crate::descriptors::QuadDesc;
use crate::input::StaticDesc;
use crate::output::btt::{TreeRecord, write_btt};
use crate::progress::{QuadCtx, QuadOutputs};

fn form_id(ref_id: &str) -> u32 {
    let mut hex = ref_id;
    while let Some(rest) = hex.strip_prefix("0x") {
        hex = rest;
    }
    u32::from_str_radix(hex, 16).unwrap_or(0)
}

fn rotation(ref_id: &str) -> f32 {
    let hash = ref_id.bytes().fold(0x811C_9DC5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193));
    let u = (hash as f64 / 4_294_967_295.0) as f32;
    u * 2.0 * std::f32::consts::PI
}

pub fn generate_quad(
    quad: &QuadDesc,
    ctx: &QuadCtx<'_>,
    atlas: &AtlasResult,
    trees: &[&StaticDesc],
    manifest: Option<&BillboardManifest>,
) -> anyhow::Result<QuadOutputs> {
    let _ = atlas;
    let Some(manifest) = manifest else { return Ok(QuadOutputs::default()) };
    let mut sorted = trees.to_vec();
    sorted.sort_by(|a, b| a.ref_id.cmp(&b.ref_id));
    let slot = super::level_index(ctx.level);
    let mut blocks = BTreeMap::<i32, Vec<TreeRecord>>::new();
    for stat in sorted {
        let model = stat.lod_models[slot].as_deref().unwrap_or(&stat.full_model);
        let Some(species) = manifest.by_model(model) else { continue };
        blocks.entry(species.index).or_default().push(TreeRecord {
            pos: stat.pos,
            rotation: rotation(&stat.ref_id),
            scale: stat.scale,
            form_id: form_id(&stat.ref_id),
        });
    }
    if blocks.is_empty() {
        return Ok(QuadOutputs::default());
    }
    let relative = crate::naming::btt(&ctx.world.editor_id, ctx.level, quad.x, quad.y).replace('\\', "/");
    let path = ctx.paths.output_dir.join(relative);
    write_btt(&path, &blocks)?;
    Ok(QuadOutputs { meshes: vec![path], ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billboards::BillboardEntry;
    use crate::game::Game;
    use crate::input::WorldspaceInput;
    use crate::output::btt::tests::hex;
    use crate::settings::LodSettings;
    use crate::trees::test_support::*;

    #[test]
    fn rotation_known_answers() {
        let cases = [
            ("00000001", 0x3EBB_E19B),
            ("00000002", 0x3EAF_5089),
            ("00000003", 0x3EA2_BF78),
            ("AABB0001", 0x40B2_CFCD),
            ("00AABB01", 0x409B_AA83),
            ("DEADBEEF", 0x4003_EE05),
            ("00000077", 0x4070_3594),
            ("", 0x404A_CEEE),
            ("0001A2B3:0", 0x40BD_9E28),
        ];
        for (id, bits) in cases {
            assert_eq!(rotation(id).to_bits(), bits, "{id}");
        }
    }

    fn entry(model: &str, index: i32, width: f32, height: f32, u: (f32, f32)) -> BillboardEntry {
        BillboardEntry {
            model: model.to_owned(),
            index,
            width,
            height,
            shift_z: 0.0,
            uv_min_x: u.0,
            uv_max_x: u.1,
            uv_min_y: 0.0,
            uv_max_y: 1.0,
        }
    }

    fn manifest() -> BillboardManifest {
        BillboardManifest {
            atlas: "Textures\\Terrain\\LODGen\\World\\WorldTreeLod.dds".to_owned(),
            atlas_normal: "Textures\\Terrain\\LODGen\\World\\WorldTreeLod_n.dds".to_owned(),
            atlas_w: 512,
            atlas_h: 512,
            entries: vec![
                entry("meshes/trees/species_b.dds", 2, 120.0, 400.0, (0.5, 1.0)),
                entry("meshes/trees/species_a.dds", 1, 100.0, 300.0, (0.0, 0.5)),
            ],
        }
    }

    fn place(q: QuadDesc, dir: &std::path::Path) -> QuadOutputs {
        let world = WorldspaceInput::from_cells("World", Vec::new());
        let game = Game::fo4();
        let paths = paths(dir);
        let mut settings = LodSettings::fo4_default();
        settings.trees.trees_3d = false;
        let ctx = QuadCtx { world: &world, settings: &settings, game: &game, paths: &paths, level: 4 };
        let trees: Vec<&StaticDesc> = q.statics.iter().collect();
        generate_quad(&q, &ctx, &empty_atlas(), &trees, Some(&manifest())).unwrap()
    }

    #[test]
    fn buckets_known_answer() {
        let dir = tempfile::tempdir().unwrap();
        let refs = vec![
            tree_ref("00000003", [70.0, 80.0, 90.0], 1.5, "meshes/trees/species_b.dds"),
            tree_ref("00000002", [40.0, 50.0, 60.0], 1.5, "meshes/trees/species_a.dds"),
            tree_ref("00000001", [10.0, 20.0, 30.0], 1.5, "meshes/trees/species_a.dds"),
            tree_ref("00000009", [0.0; 3], 1.5, "meshes/trees/unknown.dds"),
        ];
        let out = place(quad(0, 0, refs), dir.path());
        assert_eq!(out.meshes, [dir.path().join("Meshes/Terrain/World/Trees/World.4.0.0.btt")]);
        assert!(out.textures.is_empty() && out.object_lod.is_none());
        let expected = "02000000 01000000 02000000 00002041 0000a041 0000f041 9be1bb3e 0000c03f 01000000 00000000 00000000 \
                        00002042 00004842 00007042 8950af3e 0000c03f 02000000 00000000 00000000 02000000 01000000 \
                        00008c42 0000a042 0000b442 78bfa23e 0000c03f 03000000 00000000 00000000";
        assert_eq!(hex(&source_vfs::read(&out.meshes[0]).unwrap()), expected);
    }

    #[test]
    fn negative_quad_path_and_full_model_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = tree_ref("AABB0001", [0.0, 0.0, 100.0], 1.5, "meshes/trees/species_a.dds");
        r.lod_models[0] = None;
        let out = place(quad(-3, 7, vec![r]), dir.path());
        assert_eq!(out.meshes, [dir.path().join("Meshes/Terrain/World/Trees/World.4.-3.7.btt")]);
        let expected = "01000000 01000000 01000000 00000000 00000000 0000c842 cdcfb240 0000c03f 0100bbaa 00000000 00000000";
        assert_eq!(hex(&source_vfs::read(&out.meshes[0]).unwrap()), expected);
    }
}
