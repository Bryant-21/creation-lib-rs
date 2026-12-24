//! Writes the return values of the API the dependents call directly as text lines, so two builds of
//! lodgen can be compared byte for byte. Each case is a replay `case.json` whose replay has run: its
//! `mod_root/replay.json` names the worlds, settings and asset roots, and the source LOD settings reader is
//! pointed at the `LODSettings` that replay wrote under `mod_root/data`.
//!
//! Every world's `RefInput` lines go to `<out.txt>.refs.txt`.
//!
//! `cargo run --release -p lodgen_native --features real-esp,archive-assets --example golden_api -- <out.txt> <case.json>...`

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use lodgen_native::LodWorldSource;
use lodgen_native::descriptors::{OutDesc, QuadDesc};
use lodgen_native::game::Game;
use lodgen_native::input::{StaticDesc, WorldspaceInput};
use lodgen_native::progress::{LodPaths, Progress, QuadCtx};
use lodgen_native::settings::LodSettings;

struct Quiet;

impl Progress for Quiet {
    fn report(&mut self, _: &str, _: f32) {}
}

fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex()[..16].to_owned()
}

fn hash_f32(values: impl IntoIterator<Item = f32>) -> String {
    let bytes: Vec<u8> = values.into_iter().flat_map(f32::to_le_bytes).collect();
    hash_bytes(&bytes)
}

fn hash_u32(values: impl IntoIterator<Item = u32>) -> String {
    let bytes: Vec<u8> = values.into_iter().flat_map(u32::to_le_bytes).collect();
    hash_bytes(&bytes)
}

fn world_lines(out: &mut String, refs_out: &mut String, world: &WorldspaceInput) {
    writeln!(
        out,
        "world\t{}\tsw={:?}\tne={:?}\twater={:?}\tno_lod_water={}\tdiffuse={}\tnormal={}\tcells={}\trefs={}",
        world.editor_id,
        world.sw_cell,
        world.ne_cell,
        world.water_height,
        world.no_lod_water,
        world.default_diffuse,
        world.default_normal,
        world.cells().len(),
        world.refs.len()
    )
    .unwrap();
    for cell in world.cells() {
        let layers: Vec<String> = cell
            .layers
            .iter()
            .map(|l| format!("{}|{}|{}|{}", l.diffuse, l.normal, l.quadrant, hash_f32(l.alpha.iter().copied())))
            .collect();
        writeln!(
            out,
            "cell\t{}\t{}\t{}\t{}\t{}\t{:?}\t{:?}\t{}",
            cell.x,
            cell.y,
            cell.heights.len(),
            hash_f32(cell.heights.iter().copied()),
            hash_bytes(&cell.vertex_colors.iter().flatten().copied().collect::<Vec<u8>>()),
            cell.hidden_quadrants,
            cell.water_height,
            layers.join(";")
        )
        .unwrap();
    }
    writeln!(refs_out, "world\t{}", world.editor_id).unwrap();
    for r in &world.refs {
        writeln!(
            refs_out,
            "ref\t{}\t{}\t{}\t{:?}\t{:?}\t{:?}\t{:?}\t{:?}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:?}\t{:?}\t{:?}\t{:?}",
            r.ref_id,
            r.ref_flags,
            r.enable_parent,
            r.cell,
            r.pos,
            r.rot,
            r.scale,
            r.color,
            r.alpha_threshold,
            r.is_billboard,
            r.is_grass,
            r.base_name,
            r.base_flags,
            r.material_name,
            r.full_model,
            r.hideable_by_id,
            r.lod_models,
            r.part_transform,
            r.part_scale,
            r.material_swap,
        )
        .unwrap();
    }
}

fn shape_lines(out: &mut String, tag: &str, model: &str, level: usize, shapes: &anyhow::Result<Vec<lodgen_native::objects::static_desc::ShapeDesc>>) {
    let shapes = match shapes {
        Ok(shapes) => shapes,
        Err(error) => {
            writeln!(out, "shapes\t{tag}\t{model}\t{level}\terror\t{error}").unwrap();
            return;
        }
    };
    writeln!(out, "shapes\t{tag}\t{model}\t{level}\t{}", shapes.len()).unwrap();
    for s in shapes {
        let g = &s.geometry;
        writeln!(
            out,
            "shape\t{}\t{}\tflags={:#x}\ttex={}\tclamp={}\talpha={}/{:#x}\tshader={:?}\tscale={:?}\tnode={:?}\ttr={:?}\trot={:?}\tspec={:?}\tsmooth={:?}\tv={}:{}\tuv={}:{}\tn={}:{}\tc={}:{}\tt={}:{}",
            s.name,
            s.static_model,
            s.flags.bits(),
            s.textures.join("|"),
            s.texture_clamp_mode,
            s.alpha_threshold,
            s.alpha_flags,
            s.shader_type,
            s.node_scale,
            s.node_transform,
            s.translation,
            s.rotation,
            s.specular_strength,
            s.smoothness,
            g.vertices.len(),
            hash_f32(g.vertices.iter().flatten().copied()),
            g.uvcoords.len(),
            hash_f32(g.uvcoords.iter().flatten().copied()),
            g.normals.len(),
            hash_f32(g.normals.iter().flatten().copied()),
            g.vertex_colors.len(),
            hash_f32(g.vertex_colors.iter().flatten().copied()),
            g.triangles.len(),
            hash_u32(g.triangles.iter().flatten().copied()),
        )
        .unwrap();
    }
}

fn case_lines(out: &mut String, refs_out: &mut String, case_path: &Path) -> anyhow::Result<()> {
    let case: serde_json::Value = serde_json::from_slice(&std::fs::read(case_path)?)?;
    let path = |key: &str| case[key].as_str().map(PathBuf::from);
    let mod_root = path("mod_root").expect("mod_root");
    let esm = path("working_esm").expect("working_esm");
    let overlay = path("object_lod_overlay");
    let replay: serde_json::Value = serde_json::from_slice(&std::fs::read(mod_root.join("replay.json"))?)?;
    let data_dirs: Vec<PathBuf> =
        replay["asset_dirs"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).map(PathBuf::from).collect();
    let _assets = lodgen_native::asset_source::prepare(&data_dirs)?;
    let name = case["name"].as_str().unwrap_or("case");
    writeln!(out, "case\t{name}").unwrap();
    writeln!(refs_out, "case\t{name}").unwrap();
    writeln!(out, "worldspaces\t{:?}", lodgen_native::input::discover_worldspaces(&esm, "fo4")?).unwrap();

    let source = lodgen_native::BuiltPlugin { esm: &esm, overlay: overlay.as_deref(), master_dirs: &[] };
    let worlds: Vec<String> =
        replay["worldspaces"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect();
    for world_id in &worlds {
        let mut settings_value = replay["settings"].clone();
        settings_value["global"]["worldspaces"] = serde_json::json!([world_id]);
        let settings: LodSettings = serde_json::from_value(settings_value)?;
        let world = match source.world(world_id, &settings, &mut Quiet) {
            Ok(world) => world,
            Err(error) => {
                writeln!(out, "world\t{world_id}\terror\t{error}").unwrap();
                continue;
            }
        };
        world_lines(out, refs_out, &world);

        let paths = LodPaths { data_dirs: data_dirs.clone(), output_dir: mod_root.join("data"), source_data_dir: None };
        let game = Game::fo4();
        let mut seen = std::collections::BTreeSet::new();
        let mut picked: Vec<(StaticDesc, usize)> = Vec::new();
        for r in &world.refs {
            for (level, model) in r.lod_models.iter().enumerate() {
                if let Some(model) = model
                    && model.to_lowercase().ends_with(".nif")
                    && picked.len() < 40
                    && seen.insert((model.to_lowercase(), level))
                {
                    picked.push((r.clone(), level));
                }
            }
        }
        for (stat, level) in &picked {
            let ctx = QuadCtx { world: &world, settings: &settings, game: &game, paths: &paths, level: 4 << level };
            let model = stat.lod_models[*level].clone().unwrap_or_default();
            shape_lines(out, "lod", &model, *level, &lodgen_native::objects::parse_nif::parse_nif(stat, *level, &ctx));
        }
        lodgen_native::objects::parse_nif::clear_nif_cache();
        let mut full_seen = std::collections::BTreeSet::new();
        let fulls: Vec<StaticDesc> = world
            .refs
            .iter()
            .filter(|r| !r.full_model.is_empty() && full_seen.insert(r.full_model.to_lowercase()))
            .take(20)
            .map(|r| {
                let mut stat = r.clone();
                stat.lod_models = [Some(r.full_model.clone()), None, None, None];
                stat
            })
            .collect();
        let mut textures = std::collections::BTreeSet::new();
        for stat in &fulls {
            let ctx = QuadCtx { world: &world, settings: &settings, game: &game, paths: &paths, level: 0 };
            let shapes = lodgen_native::objects::parse_nif::parse_nif_unretained(stat, 0, &ctx);
            if let Ok(list) = &shapes {
                textures.extend(list.iter().map(|s| s.textures[0].clone()).filter(|t| !t.is_empty()));
            }
            shape_lines(out, "full", &stat.full_model, 0, &shapes);
        }

        lodgen_native::terrain::textures::clear_texture_cache();
        for texture in textures.iter().take(30) {
            match lodgen_native::terrain::textures::load_texture_scaled(texture, "", &data_dirs, 64) {
                None => writeln!(out, "texture\t{texture}\tnone").unwrap(),
                Some(t) => {
                    let samples: Vec<u8> = (0..8)
                        .flat_map(|y| (0..8).map(move |x| ((x as f32 + 0.5) / 8.0, (y as f32 + 0.5) / 8.0)))
                        .flat_map(|(u, v)| t.sample_wrapped(u, v))
                        .collect();
                    writeln!(out, "texture\t{texture}\t{}", hash_bytes(&samples)).unwrap();
                }
            }
        }

        let (sx, sy) = world.cells().first().map(|c| (c.x, c.y)).unwrap_or((0, 0));
        for (bx, by, block, size) in [(sx, sy, 1, 32u32), (sx - sx.rem_euclid(4), sy - sy.rem_euclid(4), 4, 64), (sx - sx.rem_euclid(8), sy - sy.rem_euclid(8), 8, 64)] {
            let quad = QuadDesc {
                z_order: 0,
                x: bx,
                y: by,
                quad_level: block,
                quad_index: 0,
                quad_offset: 0.0,
                static_indices: Vec::new(),
                statics: Vec::new(),
                out_values: OutDesc::default(),
            };
            match lodgen_native::terrain::textures::composite_quad_at(&world, &quad, &settings, &paths, size, 1) {
                Err(error) => writeln!(out, "composite\t{bx}\t{by}\t{block}\terror\t{error}").unwrap(),
                Ok(tile) => writeln!(
                    out,
                    "composite\t{bx}\t{by}\t{block}\t{}x{}\t{}\t{}x{}\t{}\t{:?}",
                    tile.width,
                    tile.height,
                    hash_bytes(&tile.diffuse_rgba),
                    tile.normal_width,
                    tile.normal_height,
                    hash_bytes(&tile.normal_rgba),
                    tile.warnings
                )
                .unwrap(),
            }
        }
        lodgen_native::terrain::textures::clear_texture_cache();

        match lodgen_native::output::lodsettings::read_source(&mod_root.join("data"), world_id) {
            Ok(Some(s)) => writeln!(
                out,
                "lodsettings\t{world_id}\tsw={:?}\tne={:?}\tstride={}\tlevels={:?}\tobject={:?}\tstarfield={}",
                s.southwest, s.northeast, s.stride, s.levels, s.object_level, s.starfield_cell_grid
            )
            .unwrap(),
            Ok(None) => writeln!(out, "lodsettings\t{world_id}\tnone").unwrap(),
            Err(error) => writeln!(out, "lodsettings\t{world_id}\terror\t{error}").unwrap(),
        }
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (out_path, cases) = args.split_first().expect("usage: golden_api <out.txt> <case.json>...");
    let mut out = String::new();
    let mut refs_out = String::new();
    writeln!(out, "default_settings_json\t{}", lodgen_native::settings::default_settings_json()).unwrap();
    for flags in [-1, 0, 1, 2, 3, 4, 5, 8, 15, 16, 31, 0x7fff_ffff] {
        writeln!(out, "hidden_quadrants\t{flags}\t{:?}", lodgen_native::input::decode_hidden_quadrants(flags)).unwrap();
    }
    let swaps: [&[(&str, &[u8])]; 4] = [
        &[("BNAM", b"Data\\Materials\\Foo\\Bar.bgsm\0"), ("SNAM", b"materials/foo/baz.BGSM\0")],
        &[("BNAM", b"Architecture\\A.bgsm\0"), ("SNAM", b"Architecture\\B.bgsm\0"), ("BNAM", b"x.bgsm\0")],
        &[("SNAM", b"orphan.bgsm\0"), ("BNAM", b"C:\\Games\\Data\\materials\\Q.bgsm"), ("CNAM", b"\0"), ("SNAM", b"R.bgsm\0")],
        &[],
    ];
    for (i, subrecords) in swaps.iter().enumerate() {
        let decoded = lodgen_native::input::decode_material_swap(subrecords.iter().map(|(sig, data)| (sig.as_bytes(), *data)));
        writeln!(out, "material_swap\t{i}\t{decoded:?}").unwrap();
    }
    writeln!(out, "identity_part_transform\t{:?}", lodgen_native::input::identity_part_transform()).unwrap();
    for case in cases {
        case_lines(&mut out, &mut refs_out, Path::new(case))?;
    }
    std::fs::write(out_path, out)?;
    std::fs::write(format!("{out_path}.refs.txt"), refs_out)?;
    Ok(())
}
