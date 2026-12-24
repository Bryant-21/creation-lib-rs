//! Object LOD: shapes from LOD models, quad tiles and the records-instancing state.

pub mod fo76_bto;
pub mod geometry;
pub mod hybrid;
pub mod instance_array_index;
pub mod instance_layers;
pub mod instance_transform;
pub mod instanced;
pub mod lodtex_index;
pub mod meshopt_decimator;
pub mod object_lod;
pub mod parse_nif;
pub mod qem;
pub mod static_desc;

use std::time::Instant;

use crate::atlas::AtlasResult;
use crate::descriptors::QuadDesc;
use crate::input::{StaticDesc, identity_part_transform};
use crate::progress::{LodGenStats, LodPaths, ObjectQuadTelemetry, QuadCtx, QuadOutputs};
use crate::settings::{Fo76BtoNodeLayout, LodSettings};
use instance_layers::{ArrayFormats, AtlasTile, InstanceLayers};
use instanced::{InstanceGroup, InstancePart, ObjectIds, RecordGroup};
use object_lod::{BtoShape, BuildMode, transform_shape, transform_shape_with_world};
use static_desc::{ShapeDesc, ShapeFlags};

pub fn write_source_bto_shapes(quad: &QuadDesc, ctx: &QuadCtx<'_>, all_shapes: Vec<ShapeDesc>) -> anyhow::Result<QuadOutputs> {
    write_tile(quad, ctx, all_shapes, BuildMode::Source)
}

pub fn write_atlassed_source_bto_shapes(quad: &QuadDesc, ctx: &QuadCtx<'_>, all_shapes: Vec<ShapeDesc>) -> anyhow::Result<QuadOutputs> {
    write_tile(quad, ctx, all_shapes, BuildMode::Source)
}

fn level_slot(level: i32) -> usize {
    match level {
        8 => 1,
        16 => 2,
        32 => 3,
        _ => 0,
    }
}

/// World-wide records-instancing state shared by every object quad of a run.
pub struct RecordInstancing {
    object_ids: ObjectIds<String>,
    /// Data-relative object atlas, the only page the instance renderer binds.
    atlas_diffuse: String,
    layers: InstanceLayers,
}

impl RecordInstancing {
    pub fn new(world_id: &str, atlas: &AtlasResult) -> Self {
        Self {
            object_ids: ObjectIds::new(world_id),
            atlas_diffuse: crate::atlas::atlas::data_relative_path(&atlas.diffuse),
            layers: InstanceLayers::default(),
        }
    }

    pub fn finish(&self, world_id: &str, settings: &LodSettings, paths: &LodPaths) -> anyhow::Result<LodGenStats> {
        let objects = &settings.objects;
        self.layers.finish(&paths.output_dir, world_id, &ArrayFormats::new(objects, false), settings.global.workers, |tile| {
            crate::atlas::atlas::load_atlas_tile_slice(
                &paths.data_dirs,
                &tile.key,
                objects.atlas_size,
                objects.max_tile_size,
                instance_array_index::SLICE_SIZE,
            )
        })
    }

    fn generate_quad(&self, quad: &QuadDesc, ctx: &QuadCtx<'_>, atlas: &AtlasResult) -> anyhow::Result<QuadOutputs> {
        let refs: Vec<&StaticDesc> = quad.static_refs(ctx.world).collect();
        let slot = level_slot(quad.quad_level);
        let min_count = ctx.settings.objects.fo76_bto_instanced_min_count as usize;
        let (record_groups, mut merged, _) = instanced::group_record_instances(&refs, slot, min_count);
        let mut groups = Vec::new();
        for group in record_groups {
            match self.group_shape(&group, refs[group.refs[0]], slot, ctx, atlas) {
                Some((object, shape, layer)) => groups.push(InstanceGroup {
                    object,
                    model: group.model,
                    shape,
                    layer,
                    instances: group.instances,
                    ids: group.ids,
                }),
                None => merged.extend(&group.refs),
            }
        }
        merged.sort_unstable();
        let shapes = collect_quad_shapes(quad, ctx, atlas, merged.iter().map(|&i| refs[i]));
        let mut outputs = write_tile(quad, ctx, shapes, BuildMode::Generated)?;
        if !groups.is_empty() {
            let written = outputs.object_lod.as_ref().and_then(|t| t.bto_path.clone());
            let (path, _, created) = instanced::append_instance_groups(ctx, quad, written, &groups, Some(&self.layers))?;
            if created {
                outputs.meshes.push(path);
            }
        }
        Ok(outputs)
    }

    /// The group's object id, model-space shape and texture layer, built from its first ref; None keeps it merged.
    fn group_shape(
        &self,
        group: &RecordGroup,
        first: &StaticDesc,
        slot: usize,
        ctx: &QuadCtx<'_>,
        atlas: &AtlasResult,
    ) -> Option<(u32, BtoShape, u32)> {
        let object = self.object_ids.claim_record(&group.model, &first.material_swap)?;
        let mut stat = first.clone();
        stat.pos = [0.0; 3];
        stat.rot = [0.0; 3];
        stat.scale = 1.0;
        stat.part_transform = identity_part_transform();
        stat.part_scale = 1.0;
        let shapes = parse_nif::parse_nif(&stat, slot, ctx).ok()?;
        // Level 1 at the origin: the transform keeps model space and only applies the atlas remap.
        let model_space = QuadDesc {
            z_order: 0,
            x: 0,
            y: 0,
            quad_level: 1,
            quad_index: 0,
            quad_offset: 4096.0,
            static_indices: Vec::new(),
            statics: Vec::new(),
            out_values: Default::default(),
        };
        let mut parts = Vec::new();
        let mut texture_set = None;
        for mut shape in shapes {
            let tile = AtlasTile::lookup(&atlas.list, &shape.textures[..3], shape.alpha_threshold);
            if !transform_shape(&model_space, &stat, &mut shape, &atlas.list, &ctx.settings.objects) {
                continue;
            }
            texture_set.get_or_insert_with(|| shape.textures.clone());
            parts.push(InstancePart {
                alpha: shape.flags.contains(ShapeFlags::IS_ALPHA),
                alpha_threshold: shape.alpha_threshold,
                diffuse: shape.textures[0].clone(),
                geometry: shape.geometry,
                tile,
            });
        }
        if parts.iter().any(|part| part.alpha) {
            return None;
        }
        let (shape, layer) = instanced::instance_group_shape(parts, texture_set?, &self.atlas_diffuse, &self.layers).ok()?;
        Some((object, shape, layer))
    }
}

/// The quad-space shapes of `refs` at the quad's level, in ref order; nothing is written.
pub fn collect_quad_shapes<'a>(
    quad: &QuadDesc,
    ctx: &QuadCtx<'_>,
    atlas: &AtlasResult,
    refs: impl IntoIterator<Item = &'a StaticDesc>,
) -> Vec<ShapeDesc> {
    let slot = level_slot(quad.quad_level);
    let objects = &ctx.settings.objects;
    let mut out = Vec::new();
    for stat in refs {
        let Some(model) = stat.lod_models[slot].as_deref() else {
            continue;
        };
        let shapes = if model.to_lowercase().ends_with(".dds") && crate::trees::is_tree(stat) {
            let flat = crate::trees::tree3d::load_flat_desc(model, ctx);
            crate::trees::tree3d::build_flat_trunk(&flat, model)
        } else {
            match parse_nif::parse_nif(stat, slot, ctx) {
                Ok(shapes) => shapes,
                Err(error) => {
                    eprintln!("[lodgen] generate_quad: skipping ref {} - {error}", stat.ref_id);
                    continue;
                }
            }
        };
        for mut shape in shapes {
            if transform_shape_with_world(quad, stat, &mut shape, &atlas.list, objects, ctx.world) {
                out.push(shape);
            }
        }
    }
    out
}

pub fn generate_quad(quad: &QuadDesc, ctx: &QuadCtx<'_>, atlas: &AtlasResult, instancing: Option<&RecordInstancing>) -> anyhow::Result<QuadOutputs> {
    match instancing {
        Some(instancing) => instancing.generate_quad(quad, ctx, atlas),
        None => {
            let shapes = collect_quad_shapes(quad, ctx, atlas, quad.static_refs(ctx.world));
            write_tile(quad, ctx, shapes, BuildMode::Generated)
        }
    }
}

fn write_tile(quad: &QuadDesc, ctx: &QuadCtx<'_>, shapes: Vec<ShapeDesc>, mode: BuildMode) -> anyhow::Result<QuadOutputs> {
    if shapes.is_empty() {
        return Ok(QuadOutputs::default());
    }
    let objects = &ctx.settings.objects;
    let started = Instant::now();
    let built = object_lod::build_tile(&mut quad.clone(), shapes, objects, mode);
    let shape_build_secs = started.elapsed().as_secs_f64();
    if built.shapes.is_empty() {
        return Ok(QuadOutputs::default());
    }
    let season = ctx.settings.global.season.as_deref().unwrap_or("");
    let rel = crate::naming::bto(&ctx.world.editor_id, ctx.level, quad.x, quad.y, season);
    let path = ctx.paths.output_dir.join(rel.replace('\\', "/"));
    let layout = match mode {
        BuildMode::Generated => Fo76BtoNodeLayout::Fo4PerShape,
        BuildMode::Source => objects.fo76_bto_node_layout,
    };
    let report = crate::output::bto::write_bto_layout(&path, &built.shapes, layout)?;
    Ok(QuadOutputs {
        meshes: vec![path.clone()],
        textures: Vec::new(),
        object_lod: Some(ObjectQuadTelemetry {
            level: quad.quad_level,
            x: quad.x,
            y: quad.y,
            bto_path: Some(path),
            bto_bytes: report.bytes,
            output_shape_count: built.shapes.len() as u64,
            shape_build_secs,
            write_report: report,
            simplify: built.simplify,
            models: built.models,
        }),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    use nif_core_native::model::{NifFile, NifValue};

    use super::*;
    use crate::atlas::{AtlasList, AtlasRect};
    use crate::descriptors::BBox;
    use crate::game::Game;
    use crate::input::WorldspaceInput;
    use crate::objects::geometry::LodGeometry;
    use crate::objects::static_desc::ShaderKind;

    fn quad(level: i32, x: i32, y: i32, static_indices: Vec<usize>) -> QuadDesc {
        QuadDesc {
            z_order: 0,
            x,
            y,
            quad_level: level,
            quad_index: 0,
            quad_offset: 16384.0,
            static_indices,
            statics: Vec::new(),
            out_values: Default::default(),
        }
    }

    fn far_harbor_shape(textures: [&str; 3]) -> ShapeDesc {
        let mut geometry = LodGeometry::new();
        geometry.vertices = vec![[0.0, 0.0, 0.0], [10.0, 0.0, 1.0], [0.0, 10.0, 2.0]];
        geometry.uvcoords = vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        geometry.normals = vec![[0.0, 0.0, 1.0]; 3];
        geometry.tangents = vec![[1.0, 0.0, 0.0]; 3];
        geometry.bitangents = vec![[0.0, 1.0, 0.0]; 3];
        geometry.triangles = vec![[0, 1, 2]];
        let mut slots: [String; 10] = Default::default();
        for (slot, texture) in [0, 1, 7].into_iter().zip(textures) {
            slots[slot] = texture.into();
        }
        ShapeDesc {
            name: "shape".into(),
            static_model: "meshes\\lod\\a.nif".into(),
            geometry,
            flags: ShapeFlags::HAS_LOD_FLAG,
            textures: slots,
            source_materials: Vec::new(),
            textures_key: String::new(),
            texture_clamp_mode: 0,
            alpha_threshold: 128,
            alpha_flags: 4844,
            backlight_power: 0.0,
            specular_strength: 1.0,
            smoothness: 1.0,
            grayscale_to_palette_scale: 1.0,
            enable_parent: 0,
            shader_type: ShaderKind::Lighting,
            x: 0.0,
            y: 0.0,
            bounding_box: BBox::empty(),
            segments: Vec::new(),
            uv_scale: [1.0, 1.0],
            uv_offset: [0.0, 0.0],
            ref_flags: 0,
            node_transform: identity_part_transform(),
            node_scale: 1.0,
            translation: [0.0; 3],
            rotation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            bto_translation: None,
            bto_scale: None,
        }
    }

    const FAR_HARBOR: [&str; 3] = [
        r"textures\terrain\dlc03farharbor\objects\dlc03farharbor.objects.dds",
        r"textures\terrain\dlc03farharbor\objects\dlc03farharbor.objects_n.dds",
        r"textures\terrain\dlc03farharbor\objects\dlc03farharbor.objects_s.dds",
    ];

    fn paths(dir: &Path) -> LodPaths {
        LodPaths { data_dirs: vec![dir.join("data")], output_dir: dir.join("out"), source_data_dir: None }
    }

    fn reference(id: u32, model: &str, x: f32) -> StaticDesc {
        StaticDesc {
            ref_id: format!("{id:08X}"),
            ref_flags: 0,
            enable_parent: 0,
            cell: (0, 0),
            pos: [x, 100.0, 0.0],
            rot: [0.0; 3],
            scale: 1.0,
            color: 1.0,
            alpha_threshold: 128,
            is_billboard: false,
            is_grass: false,
            base_name: String::new(),
            base_flags: 0,
            material_name: String::new(),
            full_model: String::new(),
            lod_models: [Some(model.into()), None, None, None],
            part_transform: identity_part_transform(),
            part_scale: 1.0,
            material_swap: Default::default(),
            hideable_by_id: true,
        }
    }

    fn empty_atlas(dir: &Path) -> AtlasResult {
        AtlasResult {
            map_path: PathBuf::new(),
            diffuse: dir.join("out/Textures/Terrain/W/Objects/W.Objects.dds"),
            normal: PathBuf::new(),
            specular: PathBuf::new(),
            atlas_size: (0, 0),
            uv: HashMap::new(),
            list: AtlasList::new(),
            dds_written: 0,
        }
    }

    #[test]
    fn a_source_tile_is_written_with_its_shader_constants() {
        let tmp = tempfile::tempdir().unwrap();
        let world = WorldspaceInput::from_cells("DLC03FarHarbor", Vec::new());
        let settings = LodSettings::fo4_default();
        let (game, paths) = (Game::fo4(), paths(tmp.path()));
        let ctx = QuadCtx { world: &world, settings: &settings, game: &game, paths: &paths, level: 16 };
        let outputs = write_source_bto_shapes(&quad(16, -9, 5, Vec::new()), &ctx, vec![far_harbor_shape(FAR_HARBOR)]).unwrap();
        let path = paths.output_dir.join("Meshes/Terrain/DLC03FarHarbor/Objects/DLC03FarHarbor.16.-9.5.bto");
        assert_eq!(outputs.meshes, vec![path.clone()]);
        let telemetry = outputs.object_lod.unwrap();
        assert_eq!((telemetry.level, telemetry.x, telemetry.y, telemetry.output_shape_count), (16, -9, 5, 1));
        let bytes = source_vfs::read(&path).unwrap();
        assert!(bytes.len() > 100);
        assert_eq!(telemetry.bto_bytes, bytes.len() as u64);
        let nif = NifFile::from_bytes(&bytes, None).unwrap();
        assert_eq!((nif.blocks[0].type_name.as_str(), nif.header.bs_version), ("NiNode", 130));
        for name in [
            "BSMultiBoundNode",
            "BSSubIndexTriShape",
            "BSLightingShaderProperty",
            "BSShaderTextureSet",
            "BSMultiBound",
            "BSMultiBoundAABB",
        ] {
            assert!(!nif.find_blocks(name).is_empty(), "{name}");
        }
        let shader = &nif.blocks[nif.find_blocks("BSLightingShaderProperty")[0]];
        assert_eq!(shader.get_field("Shader Flags 1").map(NifValue::as_i64), Some(0x8040_0001));
        assert_eq!(shader.get_field("Shader Flags 2").map(NifValue::as_i64), Some(5));
    }

    #[test]
    fn the_grouped_layout_puts_every_shape_under_one_node() {
        let tmp = tempfile::tempdir().unwrap();
        let world = WorldspaceInput::from_cells("W", Vec::new());
        let mut settings = LodSettings::fo4_default();
        let (game, paths) = (Game::fo4(), paths(tmp.path()));
        let shapes = || {
            let mut alpha = far_harbor_shape(FAR_HARBOR);
            alpha.flags |= ShapeFlags::IS_ALPHA;
            alpha.alpha_threshold = 200;
            vec![far_harbor_shape(FAR_HARBOR), alpha]
        };
        let tile = quad(16, -46, -29, Vec::new());
        let written = |settings: &LodSettings| {
            let ctx = QuadCtx { world: &world, settings, game: &game, paths: &paths, level: 16 };
            let outputs = write_source_bto_shapes(&tile, &ctx, shapes()).unwrap();
            NifFile::from_bytes(&source_vfs::read(&outputs.meshes[0]).unwrap(), None).unwrap()
        };
        let per_shape = written(&settings);
        assert_eq!(per_shape.find_blocks("BSMultiBoundNode").len(), 2);
        let names: Vec<String> = per_shape
            .find_blocks("BSSubIndexTriShape")
            .into_iter()
            .map(|b| match per_shape.blocks[b].get_field("Name") {
                Some(NifValue::String(name)) => name.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(names, ["obj", "obj-at"]);
        let alpha = &per_shape.blocks[per_shape.find_blocks("NiAlphaProperty")[0]];
        assert_eq!(alpha.get_field("Threshold").map(NifValue::as_i64), Some(200));

        settings.objects.fo76_bto_node_layout = Fo76BtoNodeLayout::Fo76Grouped;
        let grouped = written(&settings);
        let nodes = grouped.find_blocks("BSMultiBoundNode");
        let children = |id: usize| match grouped.blocks[id].get_field("Children") {
            Some(NifValue::Array(children)) => children.len(),
            _ => 0,
        };
        assert_eq!((nodes.len(), children(nodes[0]), children(0)), (1, 2, 1));
    }

    #[test]
    fn records_sharing_a_model_become_one_instance_group() {
        use crate::objects::instance_layers::{UvRect, scale_layer};
        let tmp = tempfile::tempdir().unwrap();
        let paths = paths(tmp.path());
        let data = &paths.data_dirs[0];
        let mut settings = LodSettings::fo4_default();
        settings.objects.instance_records = true;
        let rock = [r"textures\rock\rock01_d.dds", r"textures\rock\rock01_n.dds", ""];
        let model_shapes =
            object_lod::build_bto(&mut quad(1, 0, 0, Vec::new()), vec![far_harbor_shape(rock)], &settings.objects);
        crate::output::bto::write_bto(&data.join("meshes/lod/rock01_lod.nif"), &model_shapes).unwrap();
        for (name, rgba) in [("rock/rock01_d", [200u8, 100, 50, 255]), ("rock/rock01_n", [128, 128, 255, 255]), ("other_d", [9, 9, 9, 255])] {
            let path = data.join(format!("textures/{name}.dds"));
            directxtex_native::write_dds_rgba_image(&path, 64, 64, &rgba.repeat(64 * 64), "R8G8B8A8_UNORM", false).unwrap();
        }
        let mut atlas = empty_atlas(tmp.path());
        atlas.atlas_size = (4096, 4096);
        let key = r"textures\rock\rock01_d.dds,textures\rock\rock01_n.dds";
        let rect = AtlasRect::from_map_row(256, 256, 0, 0, 4096, 4096, r"Textures\Terrain\W\Objects\W.Objects.dds", false);
        atlas.list.insert(key.into(), rect);

        let mut world = WorldspaceInput::from_cells("W", Vec::new());
        for (i, scale) in [1.3, 0.7, 2.1].into_iter().enumerate() {
            let mut r = reference(0x101 + i as u32, r"meshes\lod\rock01_lod.nif", 100.0 * (i + 1) as f32);
            r.scale = scale;
            world.refs.push(r);
        }
        let game = Game::fo4();
        let ctx = QuadCtx { world: &world, settings: &settings, game: &game, paths: &paths, level: 4 };
        let instancing = RecordInstancing::new("W", &atlas);
        let other = AtlasRect::from_map_row(256, 256, 0, 512, 4096, 4096, "w.dds", false);
        assert_eq!(instancing.layers.assign(Some(&AtlasTile { key: r"textures\other_d.dds".into(), rect: UvRect::of(&other) })), 0);

        let outputs = generate_quad(&quad(4, 0, 0, vec![0, 1, 2]), &ctx, &atlas, Some(&instancing)).unwrap();

        assert_eq!(outputs.meshes.len(), 1);
        assert!(outputs.object_lod.is_none());
        let nif = NifFile::from_bytes(&source_vfs::read(&outputs.meshes[0]).unwrap(), None).unwrap();
        let roots: Vec<&str> = nif.header.footer_roots.iter().map(|&r| nif.blocks[r as usize].type_name.as_str()).collect();
        assert_eq!(roots, ["NiNode", "BSTriShape", crate::output::instance_block::BLOCK_TYPE]);
        let data_block = &nif.blocks[nif.header.footer_roots[2] as usize];
        let (_, instances, ids) = crate::output::instance_block::decode(&data_block.remainder).unwrap();
        assert_eq!(ids, vec![0x101, 0x102, 0x103]);
        assert_eq!(instances[2].pos, [300.0, 100.0, 0.0]);
        for (instance, scale) in instances.iter().zip([1.3f32, 0.7, 2.1]) {
            assert_eq!(scale_layer(instance.scale), 1);
            assert!(((instance.scale - scale) / scale).abs() < 2f32.powi(-12));
        }
        assert!(instancing.layers.tiles()[1].key.eq_ignore_ascii_case(key));

        let finished = instancing.finish("W", &settings, &paths).unwrap();
        assert_eq!((finished.dds, finished.warnings.len()), (3, 0), "{:?}", finished.warnings);
    }
}
