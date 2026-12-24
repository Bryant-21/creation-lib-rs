//! Small LOD runs over windows of a real world, each with settings the two conversions never use, so
//! goldens reach the output paths they miss. Each variant writes `<out>/<variant>/data` (the LOD),
//! `<out>/<variant>/stats.txt` and `<out>/<variant>/outputs.tsv` (path, size, blake3 per file, as the replay writes).
//!
//! `cargo run --release -p lodgen_native --features real-esp,archive-assets --example golden_synth -- <out dir> <case.json> [variant...]`

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use lodgen_native::LodWorldSource;
use lodgen_native::input::WorldspaceInput;
use lodgen_native::progress::{LodPaths, Progress};
use lodgen_native::settings::LodSettings;
use serde_json::{Value, json};

struct Quiet;

impl Progress for Quiet {
    fn report(&mut self, _: &str, _: f32) {}
}

fn cell_of(pos: f32) -> i32 {
    (pos / 4096.0).floor() as i32
}

/// The `align`-aligned cell block holding the most refs that pass `keep` (ties: lowest x, then y).
fn busiest_window(world: &WorldspaceInput, align: i32, keep: impl Fn(&lodgen_native::input::StaticDesc) -> bool) -> (i32, i32) {
    let mut counts = std::collections::BTreeMap::<(i32, i32), usize>::new();
    for r in world.refs.iter().filter(|r| keep(r)) {
        let (cx, cy) = (cell_of(r.pos[0]), cell_of(r.pos[1]));
        *counts.entry((cx.div_euclid(align) * align, cy.div_euclid(align) * align)).or_default() += 1;
    }
    let mut best = ((0, 0), 0);
    for (&key, &count) in &counts {
        if count > best.1 {
            best = (key, count);
        }
    }
    best.0
}

fn window(world: &WorldspaceInput, x0: i32, y0: i32, size: i32, keep_cells: bool) -> WorldspaceInput {
    let inside = |x: i32, y: i32| x >= x0 && x < x0 + size && y >= y0 && y < y0 + size;
    let cells = if keep_cells { world.cells().iter().filter(|c| inside(c.x, c.y)).cloned().collect() } else { Vec::new() };
    let mut out = WorldspaceInput::from_cells(world.editor_id.clone(), cells);
    if !keep_cells {
        out.sw_cell = (x0, y0);
        out.ne_cell = (x0 + size - 1, y0 + size - 1);
    }
    out.water_height = world.water_height;
    out.no_lod_water = world.no_lod_water;
    out.default_diffuse = world.default_diffuse.clone();
    out.default_normal = world.default_normal.clone();
    out.refs = world.refs.iter().filter(|r| inside(cell_of(r.pos[0]), cell_of(r.pos[1]))).cloned().collect();
    out
}

fn patch(base: &Value, edits: &[(&str, Value)]) -> Value {
    let mut value = base.clone();
    for (path, v) in edits {
        let mut node = &mut value;
        let keys: Vec<&str> = path.split('.').collect();
        for key in &keys[..keys.len() - 1] {
            node = match key.parse::<usize>() {
                Ok(i) => &mut node[i],
                Err(_) => &mut node[*key],
            };
        }
        node[*keys.last().unwrap()] = v.clone();
    }
    value
}

fn billboard_manifest(world: &WorldspaceInput, dir: &Path) {
    let mut models = std::collections::BTreeSet::new();
    for r in world.refs.iter().filter(|r| lodgen_native::trees::is_tree(r)) {
        if let Some(model) = r.lod_models.iter().flatten().next() {
            models.insert(model.to_lowercase());
        } else if !r.full_model.is_empty() {
            models.insert(r.full_model.to_lowercase());
        }
    }
    let entries: Vec<Value> = models
        .iter()
        .enumerate()
        .map(|(i, model)| {
            json!({
                "model": model,
                "index": i as i32,
                "width": 150.0 + 25.0 * i as f32,
                "height": 400.0 + 50.0 * i as f32,
                "shift_z": if i % 2 == 0 { 8.0 } else { 0.0 },
                "uv_min_x": (i % 4) as f32 * 0.25,
                "uv_max_x": (i % 4) as f32 * 0.25 + 0.25,
                "uv_min_y": 0.0,
                "uv_max_y": 1.0,
            })
        })
        .collect();
    let world_id = &world.editor_id;
    let manifest = json!({
        "atlas": format!("Textures\\Terrain\\LODGen\\{world_id}\\{world_id}TreeLod.dds"),
        "atlas_normal": format!("Textures\\Terrain\\LODGen\\{world_id}\\{world_id}TreeLod_n.dds"),
        "atlas_w": 1024,
        "atlas_h": 512,
        "entries": entries,
    });
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(lodgen_native::naming::billboard_manifest(world_id)), serde_json::to_vec_pretty(&manifest).unwrap())
        .unwrap();
}

fn output_manifest(root: &Path) -> String {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    let relative = |p: &PathBuf| p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
    files.sort_by_key(|p| relative(p).to_lowercase());
    files
        .iter()
        .map(|p| {
            let bytes = source_vfs::read(p).unwrap();
            format!("{}\t{}\t{}\n", relative(p), bytes.len(), blake3::hash(&bytes).to_hex())
        })
        .collect()
}

fn run_variant(out_root: &Path, name: &str, world: &WorldspaceInput, settings: &Value, asset_dirs: &[PathBuf], manifest: bool) {
    let variant_dir = out_root.join(name);
    let output_dir = variant_dir.join("data");
    if output_dir.exists() {
        std::fs::remove_dir_all(&output_dir).unwrap();
    }
    std::fs::create_dir_all(&output_dir).unwrap();
    if manifest {
        billboard_manifest(world, &output_dir);
    }
    let settings: LodSettings = serde_json::from_value(settings.clone()).expect("settings");
    let paths = LodPaths {
        data_dirs: std::iter::once(output_dir.clone()).chain(asset_dirs.iter().cloned()).collect(),
        output_dir: output_dir.clone(),
        source_data_dir: None,
    };
    let started = std::time::Instant::now();
    let result = lodgen_native::run_with_world(world, &settings, &paths, &mut Quiet);
    let out_prefix = output_dir.to_string_lossy().replace('\\', "/");
    let normalize = |text: &str| text.replace('\\', "/").replace(&out_prefix, "<out>");
    let mut stats = String::new();
    match result {
        Ok(s) => {
            writeln!(stats, "btr={} bto={} btt={} dds={} lod_written={}", s.btr, s.bto, s.btt, s.dds, s.lod_written).unwrap();
            for warning in &s.warnings {
                writeln!(stats, "warning\t{}", normalize(warning)).unwrap();
            }
        }
        Err(error) => writeln!(stats, "error\t{}", normalize(&error.to_string())).unwrap(),
    }
    std::fs::write(variant_dir.join("stats.txt"), &stats).unwrap();
    std::fs::write(variant_dir.join("outputs.tsv"), output_manifest(&output_dir)).unwrap();
    eprintln!("{name}: {:.1}s {}", started.elapsed().as_secs_f64(), stats.lines().next().unwrap_or(""));
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out_root = PathBuf::from(&args[0]);
    let case_path = PathBuf::from(&args[1]);
    let only: Vec<&str> = args[2..].iter().map(String::as_str).collect();
    let case: Value = serde_json::from_slice(&std::fs::read(&case_path)?)?;
    let path = |key: &str| case[key].as_str().map(PathBuf::from);
    let mod_root = path("mod_root").expect("mod_root");
    let esm = path("working_esm").expect("working_esm");
    let overlay = path("object_lod_overlay");
    let replay: Value = serde_json::from_slice(&std::fs::read(mod_root.join("replay.json"))?)?;
    let asset_dirs: Vec<PathBuf> =
        replay["asset_dirs"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).map(PathBuf::from).collect();
    let world_id = "WastelandNV";
    let base = patch(
        &replay["settings"],
        &[("global.worldspaces", json!([world_id])), ("global.workers", json!(6)), ("global.use_source_lodsettings", json!(false))],
    );
    let base_settings: LodSettings = serde_json::from_value(base.clone())?;
    let source = lodgen_native::BuiltPlugin { esm: &esm, overlay: overlay.as_deref(), master_dirs: &[] };
    let world = source.world(world_id, &base_settings, &mut Quiet)?;

    let (x8, y8) = busiest_window(&world, 8, |_| true);
    let window8 = window(&world, x8, y8, 8, true);
    let (x4, y4) = busiest_window(&world, 4, |_| true);
    let window4 = window(&world, x4, y4, 4, true);
    let landless = window(&world, x8, y8, 8, false);
    // The conversions place no trees, so every third ref with a NIF LOD model becomes one (tree flag 0x1000).
    let mut trees8 = window(&world, x8, y8, 8, true);
    for r in trees8.refs.iter_mut().step_by(3) {
        if r.lod_models.iter().flatten().any(|m| m.to_lowercase().ends_with(".nif")) {
            r.base_flags |= 0x1000;
        }
    }
    eprintln!(
        "window8=({x8},{y8}) cells={} refs={}; window4=({x4},{y4}) refs={}; trees8 trees={}",
        window8.cells().len(),
        window8.refs.len(),
        window4.refs.len(),
        trees8.refs.iter().filter(|r| lodgen_native::trees::is_tree(r)).count()
    );
    let fo4_default = patch(&serde_json::to_value(LodSettings::fo4_default())?, &[("global.workers", json!(6)), ("global.worldspaces", json!([world_id]))]);
    let terrain_only = |edits: &[(&str, Value)]| {
        let mut all: Vec<(&str, Value)> = vec![("global.generate_objects", json!(false)), ("global.generate_trees", json!(false))];
        all.extend(edits.iter().cloned());
        patch(&base, &all)
    };
    let objects_only = |edits: &[(&str, Value)]| {
        let mut all: Vec<(&str, Value)> = vec![("global.generate_terrain", json!(false)), ("global.write_lodsettings", json!(false))];
        all.extend(edits.iter().cloned());
        patch(&base, &all)
    };
    let empty = WorldspaceInput::from_cells(world_id, Vec::new());

    let variants: Vec<(&str, &WorldspaceInput, Value, bool)> = vec![
        ("base", &window8, base.clone(), false),
        ("fo4_default", &window8, fo4_default.clone(), false),
        (
            "terrain_options",
            &window8,
            terrain_only(&[
                ("terrain.protect_cell_borders", json!(false)),
                ("terrain.skirts", json!(0)),
                ("terrain.levels.0.max_vertices", json!(600)),
                ("terrain.levels.1.max_vertices", json!(400)),
                ("terrain.emit_water", json!(false)),
                ("global.season", json!("Winter")),
            ]),
            false,
        ),
        (
            "terrain_textures",
            &window8,
            terrain_only(&[
                ("terrain.skirts", json!(-200)),
                ("terrain.levels.0.normal_rise", json!(2.0)),
                ("terrain.levels.0.normal_mipmap", json!(true)),
                ("terrain.levels.1.diffuse_size", json!(128)),
                ("terrain.levels.1.diffuse_format", json!("Bc3")),
                ("terrain.levels.2.diffuse_format", json!("Rgba8")),
                ("terrain.levels.3.normal_format", json!("Bgr565")),
                ("terrain.default_diffuse_size", json!(64)),
                ("terrain.brightness", json!(0.1)),
                ("terrain.contrast", json!(1.2)),
                ("terrain.gamma", json!([1.1, 1.0, 0.9])),
                ("terrain.vertex_color_intensity", json!(0.5)),
            ]),
            false,
        ),
        ("lod_align", &window8, terrain_only(&[("global.align", json!(3))]), false),
        ("lod_southwest_stride", &window8, terrain_only(&[("global.southwest_cell", json!([x8 - 5, y8 - 3])), ("global.stride", json!(48))]), false),
        ("lod_bounds", &window8, terrain_only(&[("global.bounds", json!({"w": x8 - 2, "s": y8 - 1, "e": x8 + 9, "n": y8 + 12}))]), false),
        ("lod_stride_only", &window8, terrain_only(&[("global.stride", json!(40))]), false),
        ("lod_chunk", &window8, terrain_only(&[("global.chunk", json!({"level": 4, "w": x8, "s": y8, "e": x8 + 3, "n": y8 + 3}))]), false),
        (
            "object_options",
            &window8,
            objects_only(&[
                ("objects.fo76_bto_multibound_mode", json!("tile")),
                ("objects.use_backlight", json!(true)),
                ("objects.no_vertex_colors", json!(true)),
                ("objects.use_alpha_threshold", json!(false)),
                ("objects.remove_unseen_faces", json!(false)),
                ("objects.atlas_mip_flooding", json!(false)),
                ("objects.max_tile_size", json!(256)),
                ("global.season", json!("Winter")),
            ]),
            false,
        ),
        ("object_no_atlas", &window8, objects_only(&[("objects.build_atlas", json!(false))]), false),
        ("instance_records", &window4, objects_only(&[("objects.instance_records", json!(true)), ("global.workers", json!(1))]), false),
        (
            "billboards",
            &trees8,
            objects_only(&[("global.generate_trees", json!(true)), ("trees.trees_3d", json!(false))]),
            true,
        ),
        ("trees_3d", &trees8, objects_only(&[("global.generate_trees", json!(true)), ("trees.trees_3d", json!(true))]), false),
        ("billboards_no_manifest", &trees8, objects_only(&[("global.generate_trees", json!(true)), ("trees.trees_3d", json!(false))]), false),
        ("landless_objects", &landless, base.clone(), false),
        ("empty_world", &empty, fo4_default, false),
    ];
    for (name, world, settings, manifest) in variants {
        if only.is_empty() || only.contains(&name) {
            run_variant(&out_root, name, world, &settings, &asset_dirs, manifest);
        }
    }
    Ok(())
}
