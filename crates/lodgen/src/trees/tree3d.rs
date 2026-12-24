use crate::atlas::AtlasResult;
use crate::descriptors::{BBox, QuadDesc};
use crate::input::StaticDesc;
use crate::objects::geometry::LodGeometry;
use crate::objects::object_lod::{build_bto, transform_shape_with_world};
use crate::objects::static_desc::{ShaderKind, ShapeDesc, ShapeFlags};
use crate::progress::{QuadCtx, QuadOutputs};

#[derive(Clone, Debug, Default)]
pub struct FlatDesc {
    pub width: f32,
    pub depth: f32,
    pub height: f32,
    pub shift_x: f32,
    pub shift_y: f32,
    pub shift_z: f32,
    pub scale: f32,
    pub complex: bool,
    pub dimensions: Vec<[f32; 3]>,
}

const KEYWORDS: [&str; 9] = ["WIDTH", "DEPTH", "HEIGHT", "SHIFTX", "SHIFTY", "SHIFTZ", "SCALE", "ADJUST", "COMPLEX"];

fn parse_flat_desc(fd: &mut FlatDesc, text: &str) {
    // shortcut: rows past plane 1 are never stored (they never reach output), so a huge plane index cannot exhaust memory.
    fd.dimensions = vec![[fd.width, fd.height, 0.0], [fd.depth, fd.height, 0.0]];
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim().to_uppercase();
        if !KEYWORDS.iter().any(|k| key.contains(k)) {
            continue;
        }
        let value: String =
            if key.contains("COMPLEX") { value.trim().to_owned() } else { value.chars().filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-').collect() };
        if value.is_empty() {
            continue;
        }
        let number = value.parse::<f32>().ok();
        if let Some((base, suffix)) = key.rsplit_once('_')
            && let Ok(plane) = suffix.parse::<u64>()
        {
            let row = plane.saturating_sub(1);
            if let (Some(n), Some(dims)) = (number, fd.dimensions.get_mut(row as usize)) {
                match base {
                    "WIDTH" => dims[0] = n / 2.0,
                    "HEIGHT" => dims[1] = n,
                    "ADJUST" => dims[2] = n,
                    _ => {}
                }
            }
            continue;
        }
        if key == "COMPLEX" {
            match value.to_lowercase().as_str() {
                "true" => fd.complex = true,
                "false" => fd.complex = false,
                _ => {}
            }
            continue;
        }
        let Some(n) = number else { continue };
        match key.as_str() {
            "WIDTH" => {
                fd.width = n / 2.0;
                fd.depth = fd.width;
                fd.dimensions[0][0] = fd.width;
                fd.dimensions[1][0] = fd.width;
            }
            "DEPTH" => {
                fd.depth = n / 2.0;
                fd.dimensions[1][0] = fd.depth;
            }
            "HEIGHT" => {
                fd.height = n;
                fd.dimensions[0][1] = n;
                fd.dimensions[1][1] = n;
            }
            "SHIFTX" => fd.shift_x = n,
            "SHIFTY" => fd.shift_y = n,
            "SHIFTZ" => fd.shift_z = n,
            "SCALE" => fd.scale = n,
            _ => {}
        }
    }
}

fn sidecar_path(dds_model: &str) -> String {
    let lower = dds_model.to_lowercase();
    match lower.strip_suffix(".dds") {
        Some(stem) => format!("{stem}.txt"),
        None => format!("{dds_model}.txt"),
    }
}

pub(crate) fn load_flat_desc(dds_model: &str, ctx: &QuadCtx<'_>) -> FlatDesc {
    let mut fd = FlatDesc { width: 1.0, depth: 1.0, height: 1.0, scale: 1.0, ..Default::default() };
    let dirs = &ctx.paths.data_dirs;
    let text = crate::asset_source::resolve(dirs, &sidecar_path(dds_model))
        .and_then(|asset| crate::asset_source::read(dirs, &asset).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok());
    if let Some(text) = text {
        parse_flat_desc(&mut fd, &text);
    }
    fd
}

fn flat_quad(index: usize, vertices: Vec<[f32; 3]>, fd: &FlatDesc, diffuse: &str) -> ShapeDesc {
    let mut geometry = LodGeometry::new();
    geometry.vertices = vertices;
    geometry.uvcoords = vec![[1.0, 1.0], [0.0, 1.0], [0.0, 0.0], [1.0, 0.0]];
    geometry.vertex_colors = vec![[1.0; 4]; 4];
    geometry.triangles = vec![[0, 1, 2], [2, 3, 0]];
    geometry.update_bbox();
    let mut textures: [String; 10] = Default::default();
    textures[0] = diffuse.to_owned();
    ShapeDesc {
        name: format!("Internal Billboard {index}"),
        static_model: diffuse.to_owned(),
        geometry,
        flags: ShapeFlags::IS_BILLBOARD | ShapeFlags::HAS_VERTEX_COLOR,
        textures,
        source_materials: Vec::new(),
        textures_key: String::new(),
        texture_clamp_mode: 3,
        alpha_threshold: 0,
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
        node_transform: crate::objects::parse_nif::identity4(),
        node_scale: fd.scale,
        translation: [0.0; 3],
        rotation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        bto_translation: None,
        bto_scale: None,
    }
}

pub fn build_flat_trunk(fd: &FlatDesc, billboard_diffuse: &str) -> Vec<ShapeDesc> {
    let row = |i: usize| fd.dimensions.get(i).copied().unwrap_or([fd.width, fd.height, 0.0]);
    let ([w0, h0, a0], [w1, h1, a1]) = (row(0), row(1));
    let (sx, sy, sz) = (fd.shift_x, fd.shift_y, fd.shift_z);
    let (c, d) = (sx + a0, sy);
    let plane0 = vec![[c - w0, d, sz], [c + w0, d, sz], [c + w0, d, sz + h0], [c - w0, d, sz + h0]];
    let (c, x) = (sy + a1, -sx);
    let plane1 = vec![[x, c - w1, sz], [x, c + w1, sz], [x, c + w1, sz + h1], [x, c - w1, sz + h1]];
    vec![flat_quad(0, plane0, fd, billboard_diffuse), flat_quad(1, plane1, fd, billboard_diffuse)]
}

pub fn collect_quad_shapes(quad: &QuadDesc, ctx: &QuadCtx<'_>, atlas: &AtlasResult, trees: &[&StaticDesc]) -> Vec<ShapeDesc> {
    let mut sorted = trees.to_vec();
    sorted.sort_by(|a, b| a.ref_id.cmp(&b.ref_id));
    let slot = super::level_index(ctx.level);
    let mut kept = Vec::new();
    for stat in sorted {
        let Some(model) = stat.lod_models[slot].as_deref() else { continue };
        let shapes = if model.to_lowercase().ends_with(".dds") {
            build_flat_trunk(&load_flat_desc(model, ctx), model)
        } else {
            match crate::objects::parse_nif::parse_nif(stat, slot, ctx) {
                Ok(shapes) => shapes,
                Err(error) => {
                    eprintln!("[lodgen] tree3d::generate_quad: skipping ref {} - {error}", stat.ref_id);
                    continue;
                }
            }
        };
        for mut shape in shapes {
            if transform_shape_with_world(quad, stat, &mut shape, &atlas.list, &ctx.settings.objects, ctx.world) {
                kept.push(shape);
            }
        }
    }
    kept
}

pub fn generate_quad(quad: &QuadDesc, ctx: &QuadCtx<'_>, atlas: &AtlasResult, trees: &[&StaticDesc]) -> anyhow::Result<QuadOutputs> {
    let shapes = collect_quad_shapes(quad, ctx, atlas, trees);
    if shapes.is_empty() {
        return Ok(QuadOutputs::default());
    }
    let bto_shapes = build_bto(&mut quad.clone(), shapes, &ctx.settings.objects);
    if bto_shapes.is_empty() {
        return Ok(QuadOutputs::default());
    }
    let season = ctx.settings.global.season.as_deref().unwrap_or("");
    let relative = crate::naming::bto(&ctx.world.editor_id, ctx.level, quad.x, quad.y, season).replace('\\', "/");
    let path = ctx.paths.output_dir.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::output::bto::write_bto(&path, &bto_shapes)?;
    Ok(QuadOutputs { meshes: vec![path], ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_desc() -> FlatDesc {
        FlatDesc { width: 1.0, depth: 1.0, height: 1.0, scale: 1.0, ..Default::default() }
    }

    fn parsed(start: FlatDesc, text: &str) -> FlatDesc {
        let mut fd = start;
        parse_flat_desc(&mut fd, text);
        fd
    }

    #[test]
    fn flat_description_known_answers() {
        let fd = parsed(FlatDesc::default(), "COMPLEX=true\n");
        assert!(fd.complex);
        assert_eq!(fd.dimensions, [[0.0; 3]; 2]);

        let fd = parsed(default_desc(), "WIDTH=200\nHEIGHT=512\nSHIFTZ=8\n");
        assert_eq!((fd.width, fd.depth, fd.height, fd.shift_z, fd.shift_x, fd.shift_y, fd.scale), (100.0, 100.0, 512.0, 8.0, 0.0, 0.0, 1.0));
        assert!(!fd.complex);
        assert_eq!(fd.dimensions, [[100.0, 512.0, 0.0], [100.0, 512.0, 0.0]]);

        let fd = parsed(default_desc(), "WIDTH=200\nDEPTH=100\nWIDTH_2=50\nADJUST_2=10\nSCALE = 1.5x\n");
        assert_eq!((fd.width, fd.depth, fd.scale), (100.0, 50.0, 1.5));
        assert_eq!(fd.dimensions, [[100.0, 1.0, 0.0], [25.0, 1.0, 10.0]]);

        let fd = parsed(default_desc(), "DEPTH=100\nWIDTH=200\n");
        assert_eq!(fd.depth, 100.0);
        assert_eq!(fd.dimensions, [[100.0, 1.0, 0.0], [100.0, 1.0, 0.0]]);

        let fd = parsed(default_desc(), "ADJUST=5\n");
        assert_eq!(fd.dimensions, [[1.0, 1.0, 0.0], [1.0, 1.0, 0.0]]);
    }

    #[test]
    fn flat_description_value_rules() {
        let fd = parsed(default_desc(), "\u{feff}WIDTH=8\r\n width _x = 1\nHEIGHT=1e-3\nSHIFTX=-0\nSHIFTY=--1\nheight_0 = 6 units\nwidth_+2=1,024\n");
        assert_eq!(fd.width, 1.0);
        assert_eq!(fd.height, 1.0);
        assert!(fd.shift_x.is_sign_negative() && fd.shift_x == 0.0);
        assert_eq!(fd.shift_y, 0.0);
        assert_eq!(fd.dimensions, [[1.0, 6.0, 0.0], [512.0, 1.0, 0.0]]);
        let fd = parsed(default_desc(), "COMPLEX = TRUE \nWIDTH_4000000000=10\nSCALE=.5\n");
        assert!(fd.complex);
        assert_eq!(fd.scale, 0.5);
        assert_eq!(fd.dimensions.len(), 2);
    }

    #[test]
    fn flat_trunk_known_answers() {
        let fd = FlatDesc {
            width: 50.0,
            depth: 50.0,
            height: 512.0,
            shift_z: 8.0,
            scale: 1.0,
            dimensions: vec![[50.0, 512.0, 0.0], [50.0, 512.0, 0.0]],
            ..Default::default()
        };
        let shapes = build_flat_trunk(&fd, "textures/trees/sometree.dds");
        assert_eq!(shapes.len(), 2);
        assert_eq!(shapes[0].geometry.vertices, [[-50.0, 0.0, 8.0], [50.0, 0.0, 8.0], [50.0, 0.0, 520.0], [-50.0, 0.0, 520.0]]);
        assert_eq!(shapes[1].geometry.vertices, [[-0.0, -50.0, 8.0], [-0.0, 50.0, 8.0], [-0.0, 50.0, 520.0], [-0.0, -50.0, 520.0]]);
        assert!(shapes[1].geometry.vertices.iter().all(|v| v[0].is_sign_negative()));
        for (i, shape) in shapes.iter().enumerate() {
            assert_eq!(shape.name, format!("Internal Billboard {i}"));
            assert_eq!(shape.flags.bits(), 0x10010);
            assert_eq!(shape.textures[0], "textures/trees/sometree.dds");
            assert!(shape.textures[1..].iter().all(String::is_empty));
            assert_eq!(shape.geometry.uvcoords, [[1.0, 1.0], [0.0, 1.0], [0.0, 0.0], [1.0, 0.0]]);
            assert_eq!(shape.geometry.triangles, [[0, 1, 2], [2, 3, 0]]);
            assert_eq!(shape.node_scale, 1.0);
            assert_eq!((shape.geometry.bbox.min[2], shape.geometry.bbox.max[2]), (8.0, 520.0));
        }

        let unit = build_flat_trunk(&default_desc(), "a.dds");
        assert_eq!(unit[0].geometry.vertices, [[-1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 0.0, 1.0], [-1.0, 0.0, 1.0]]);
        assert_eq!(unit[1].geometry.vertices[1], [-0.0, 1.0, 0.0]);
    }

    #[test]
    fn missing_sidecar_gives_default_description() {
        let dir = tempfile::tempdir().unwrap();
        let world = crate::input::WorldspaceInput::from_cells("W", Vec::new());
        let settings = crate::settings::LodSettings::fo4_default();
        let game = crate::game::Game::fo4();
        let paths = super::super::test_support::paths(dir.path());
        let ctx = QuadCtx { world: &world, settings: &settings, game: &game, paths: &paths, level: 4 };
        let fd = load_flat_desc("textures/trees/missing.dds", &ctx);
        assert_eq!((fd.width, fd.depth, fd.height, fd.scale), (1.0, 1.0, 1.0, 1.0));
        assert!(fd.dimensions.is_empty());

        std::fs::create_dir_all(dir.path().join("textures/trees")).unwrap();
        std::fs::write(dir.path().join("textures/trees/testbillboard.txt"), "WIDTH=200\nHEIGHT=512\nSHIFTZ=8\n").unwrap();
        let fd = load_flat_desc("Textures/Trees/TestBillboard.dds", &ctx);
        assert_eq!(fd.dimensions, [[100.0, 512.0, 0.0], [100.0, 512.0, 0.0]]);
    }
}
