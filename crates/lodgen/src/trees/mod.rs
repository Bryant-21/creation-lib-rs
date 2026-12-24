//! Tree LOD: 3D trees inside object tiles, flat billboards and the `.btt` / `.lst` files.

pub mod billboard_place;
pub mod tree3d;

use crate::atlas::AtlasResult;
use crate::billboards::BillboardManifest;
use crate::descriptors::QuadDesc;
use crate::input::StaticDesc;
use crate::progress::{QuadCtx, QuadOutputs};

pub fn is_tree(stat: &StaticDesc) -> bool {
    stat.is_billboard || stat.base_flags & 0x1000 != 0
}

fn level_index(level: i32) -> usize {
    match level {
        8 => 1,
        16 => 2,
        32 => 3,
        _ => 0,
    }
}

pub fn load_billboard_manifest(ctx: &QuadCtx<'_>) -> Option<BillboardManifest> {
    let name = crate::naming::billboard_manifest(&ctx.world.editor_id);
    std::iter::once(&ctx.paths.output_dir)
        .chain(&ctx.paths.data_dirs)
        .map(|dir| dir.join(&name))
        .filter(|path| source_vfs::is_file(path))
        .find_map(|path| BillboardManifest::load(&path).ok())
}

pub fn generate_quad(quad: &QuadDesc, ctx: &QuadCtx<'_>, atlas: &AtlasResult) -> anyhow::Result<QuadOutputs> {
    let trees: Vec<&StaticDesc> = quad.static_refs(ctx.world).filter(|r| is_tree(r)).collect();
    if trees.is_empty() {
        return Ok(QuadOutputs::default());
    }
    if ctx.settings.trees.trees_3d {
        return tree3d::generate_quad(quad, ctx, atlas, &trees);
    }
    match load_billboard_manifest(ctx) {
        Some(manifest) => billboard_place::generate_quad(quad, ctx, atlas, &trees, Some(&manifest)),
        None => Ok(QuadOutputs::default()),
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::BTreeMap;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    use crate::atlas::{AtlasList, AtlasResult};
    use crate::descriptors::{OutDesc, QuadDesc};
    use crate::input::{RefInput, identity_part_transform};
    use crate::progress::LodPaths;

    pub fn tree_ref(ref_id: &str, pos: [f32; 3], scale: f32, model: &str) -> RefInput {
        RefInput {
            ref_id: ref_id.to_owned(),
            ref_flags: 0,
            enable_parent: 0,
            cell: (0, 0),
            pos,
            rot: [0.0; 3],
            scale,
            color: 0.0,
            alpha_threshold: 0,
            is_billboard: true,
            is_grass: false,
            base_name: String::new(),
            base_flags: 0x1000,
            material_name: String::new(),
            full_model: model.to_owned(),
            lod_models: [Some(model.to_owned()), None, None, None],
            part_transform: identity_part_transform(),
            part_scale: 1.0,
            material_swap: BTreeMap::new(),
            hideable_by_id: false,
        }
    }

    pub fn quad(x: i32, y: i32, statics: Vec<RefInput>) -> QuadDesc {
        QuadDesc {
            z_order: 0,
            x,
            y,
            quad_level: 4,
            quad_index: 0,
            quad_offset: 4096.0,
            static_indices: Vec::new(),
            statics,
            out_values: OutDesc::default(),
        }
    }

    pub fn empty_atlas() -> AtlasResult {
        AtlasResult {
            map_path: PathBuf::new(),
            diffuse: PathBuf::new(),
            normal: PathBuf::new(),
            specular: PathBuf::new(),
            atlas_size: (0, 0),
            uv: HashMap::new(),
            list: AtlasList::new(),
            dds_written: 0,
        }
    }

    pub fn paths(dir: &Path) -> LodPaths {
        LodPaths { data_dirs: vec![dir.to_path_buf()], output_dir: dir.to_path_buf(), source_data_dir: None }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::game::Game;
    use crate::input::WorldspaceInput;
    use crate::settings::LodSettings;

    #[test]
    fn billboard_mode_quad_writes_btt() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = r#"{"atlas": "a", "atlas_normal": "b", "atlas_w": 512, "atlas_h": 512, "entries": [
            {"model": "meshes/trees/pinetree.dds", "index": 0, "width": 150.0, "height": 512.0, "shift_z": 8.0,
             "uv_min_x": 0.0, "uv_max_x": 1.0, "uv_min_y": 0.0, "uv_max_y": 1.0}]}"#;
        std::fs::write(dir.path().join("Task9World_billboard_manifest.json"), manifest).unwrap();
        let world = WorldspaceInput::from_cells("Task9World", Vec::new());
        let game = Game::fo4();
        let paths = paths(dir.path());
        let mut settings = LodSettings::fo4_default();
        settings.trees.trees_3d = false;
        let ctx = QuadCtx { world: &world, settings: &settings, game: &game, paths: &paths, level: 4 };
        let r = tree_ref("00AABB01", [100.0, 200.0, 50.0], 1.0, "meshes/trees/pinetree.dds");
        let out = generate_quad(&quad(0, 0, vec![r]), &ctx, &empty_atlas()).unwrap();
        assert_eq!(out.meshes.len(), 1);
        assert!(out.meshes[0].to_string_lossy().ends_with(".btt"));
        let expected = "01000000 00000000 01000000 0000c842 00004843 00004842 83aa9b40 0000803f 01bbaa00 00000000 00000000";
        assert_eq!(crate::output::btt::tests::hex(&source_vfs::read(&out.meshes[0]).unwrap()), expected);
    }

    struct Quiet;
    impl crate::progress::Progress for Quiet {
        fn report(&mut self, _: &str, _: f32) {}
    }

    #[test]
    fn driver_tree_list_holds_only_placed_species() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = r#"{"atlas": "a", "atlas_normal": "b", "atlas_w": 512, "atlas_h": 512, "entries": [
            {"model": "meshes/trees/referenced.dds", "index": 0, "width": 150.0, "height": 512.0, "shift_z": 8.0,
             "uv_min_x": 0.0, "uv_max_x": 0.5, "uv_min_y": 0.0, "uv_max_y": 1.0},
            {"model": "meshes/trees/orphan.dds", "index": 7, "width": 200.0, "height": 600.0, "shift_z": 0.0,
             "uv_min_x": 0.5, "uv_max_x": 1.0, "uv_min_y": 0.0, "uv_max_y": 1.0}]}"#;
        std::fs::write(dir.path().join("LstExcludeWorld_billboard_manifest.json"), manifest).unwrap();
        let mut world = WorldspaceInput::from_cells("LstExcludeWorld", Vec::new());
        world.refs.push(tree_ref("00000077", [100.0, 200.0, 50.0], 1.0, "meshes/trees/referenced.dds"));
        let mut settings = LodSettings::fo4_default();
        settings.trees.trees_3d = false;
        settings.global.lod_min = 4;
        settings.global.lod_max = 4;
        settings.global.write_lodsettings = false;
        let stats = crate::driver::run_trees(&world, &settings, &Game::fo4(), &paths(dir.path()), &empty_atlas(), &mut Quiet).unwrap();
        assert_eq!(stats.btt, 1);
        let lst = source_vfs::read(dir.path().join("Meshes/Terrain/LstExcludeWorld/Trees/LstExcludeWorld.lst")).unwrap();
        let expected = "01000000 00000000 00001643 00000044 00000000 00000000 0000003f 0000803f 00000000";
        assert_eq!(crate::output::btt::tests::hex(&lst), expected);
    }
}
