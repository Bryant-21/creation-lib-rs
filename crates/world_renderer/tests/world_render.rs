//! `offline::render_world_scene_offscreen` against the goldens in `$MK_PARITY_DIR/u2/cpu/world`.
//! The golden PNG and report are produced at a scratch path, so the output_path inside the report matches on both sides.

use parity::skip_unless_parity;
use std::fs;
use std::path::{Path, PathBuf};
use world_renderer_native::extract;
use world_renderer_native::fixtures;
use world_renderer_native::model::{
    CellBounds, OfflineRenderJob, RenderSettings, SupportedGame, WorldSession,
};
use world_renderer_native::offline;

const WORLDSPACE: &str = "FixtureWorld";
const CASES: [(&str, [i32; 4], u32, u32); 4] = [
    ("all_64x48", [-1, -1, 1, 1], 64, 48),
    ("all_320x200", [-1, -1, 1, 1], 320, 200),
    ("origin_64x48", [0, 0, 0, 0], 64, 48),
    ("origin_320x200", [0, 0, 0, 0], 320, 200),
];

fn world_dir(parity: &Path) -> PathBuf {
    parity.join("u2").join("cpu").join("world")
}

fn scratch_output(world: &Path, case: &str) -> PathBuf {
    world.join("scratch").join(case).join("render.png")
}

fn job(output: &Path, width: u32, height: u32) -> OfflineRenderJob {
    OfflineRenderJob {
        output_path: output.to_string_lossy().into_owned(),
        width,
        height,
        camera: None,
        settings: None,
    }
}

fn record(signature: &[u8; 4], form_id: u32, flags: u32, subrecords: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, data) in subrecords {
        body.extend(*name);
        body.extend((data.len() as u16).to_le_bytes());
        body.extend(data);
    }
    let mut out = signature.to_vec();
    out.extend((body.len() as u32).to_le_bytes());
    out.extend(flags.to_le_bytes());
    out.extend(form_id.to_le_bytes());
    out.extend([0u8; 4]);
    out.extend(131u16.to_le_bytes());
    out.extend([0u8; 2]);
    out.extend(body);
    out
}

fn group(label: &[u8; 4], group_type: i32, children: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = children.concat();
    let mut out = b"GRUP".to_vec();
    out.extend(((24 + body.len()) as u32).to_le_bytes());
    out.extend(label);
    out.extend(group_type.to_le_bytes());
    out.extend([0u8; 8]);
    out.extend(body);
    out
}

fn zstring(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    bytes
}

fn floats(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_le_bytes()).collect()
}

fn cell_grid(x: i32, y: i32) -> Vec<u8> {
    [x.to_le_bytes(), y.to_le_bytes()].concat()
}

fn placed(form_id: u32, flags: u32, base: Option<u32>, position: [f32; 3]) -> Vec<u8> {
    let mut subrecords = Vec::new();
    let base_bytes = base.map(|base| base.to_le_bytes().to_vec());
    if let Some(bytes) = &base_bytes {
        subrecords.push((b"NAME", bytes.clone()));
    }
    let data = floats(&[position[0], position[1], position[2], 0.0, 0.0, 0.0]);
    subrecords.push((b"DATA", data));
    record(b"REFR", form_id, flags, &subrecords)
}

/// A TES4 with one STAT, one WRLD holding two exterior cells (0,0) and (1,0), each with LAND, placed refs and
/// a water height on cell (0,0). The disabled ref and the marker ref exercise the flag and marker paths.
fn fixture_plugin() -> Vec<u8> {
    let header = record(
        b"TES4",
        0,
        0,
        &[(b"HEDR", [floats(&[1.0]), 0u32.to_le_bytes().to_vec(), 0x800u32.to_le_bytes().to_vec()].concat())],
    );
    let stat = record(
        b"STAT",
        0x0000_0100,
        0,
        &[(b"EDID", zstring("FixtureCrate")), (b"MODL", zstring("meshes/fixture/crate.nif"))],
    );
    let cell_a = record(
        b"CELL",
        0x0000_0300,
        0,
        &[(b"XCLC", cell_grid(0, 0)), (b"XCLW", floats(&[-16.0]))],
    );
    let cell_b = record(b"CELL", 0x0000_0310, 0, &[(b"XCLC", cell_grid(1, 0))]);
    let cell_a_children = group(
        &0x0000_0300u32.to_le_bytes(),
        6,
        &[
            record(b"LAND", 0x0000_0301, 0, &[]),
            placed(0x0000_0400, 0, Some(0x0000_0100), [128.0, 0.0, 0.0]),
            placed(0x0000_0401, 0, Some(0x0000_0100), [-128.0, 64.0, 0.0]),
            placed(0x0000_0402, 0, None, [0.0, 128.0, 0.0]),
        ],
    );
    let cell_b_children = group(
        &0x0000_0310u32.to_le_bytes(),
        6,
        &[
            record(b"LAND", 0x0000_0311, 0, &[]),
            placed(0x0000_0410, 0x0000_0800, Some(0x0000_0100), [256.0, 0.0, 0.0]),
        ],
    );
    let world_children = group(&0x0000_0200u32.to_le_bytes(), 1, &[cell_a, cell_a_children, cell_b, cell_b_children]);
    let world = group(
        b"WRLD",
        0,
        &[record(b"WRLD", 0x0000_0200, 0, &[(b"EDID", zstring(WORLDSPACE))]), world_children],
    );
    let statics = group(b"STAT", 0, &[stat]);
    [header, statics, world].concat()
}

fn write_fixture(world: &Path) -> PathBuf {
    fs::create_dir_all(world).unwrap();
    let path = world.join("fixture.esm");
    fs::write(&path, fixture_plugin()).unwrap();
    path
}

#[test]
fn rendered_png_and_report_are_byte_equal_to_baseline_goldens() {
    let parity = skip_unless_parity!();
    let world = world_dir(&parity);
    let fixture = write_fixture(&world);
    let session = WorldSession {
        game: SupportedGame::Fo4,
        plugin_paths: vec![fixture.to_string_lossy().into_owned()],
        data_paths: Vec::new(),
        archive_paths: Vec::new(),
    };

    for (case, [min_x, min_y, max_x, max_y], width, height) in CASES {
        let output = scratch_output(&world, case);
        let _ = fs::remove_file(&output);
        let bounds = CellBounds { min_x, min_y, max_x, max_y };
        let scene = extract::load_worldspace(&session, WORLDSPACE, bounds, RenderSettings::default()).unwrap();

        let report = offline::render_world_scene_offscreen(&scene, &job(&output, width, height)).unwrap();

        let golden = world.join(case);
        assert_eq!(fs::read(&output).unwrap(), fs::read(golden.join("render.png")).unwrap(), "{case}: PNG");
        assert_eq!(
            offline::report_file_text(&report),
            fs::read_to_string(golden.join("report.json")).unwrap(),
            "{case}: report"
        );
        fs::remove_file(&output).unwrap();
    }
}

#[test]
fn no_plugin_renders_the_fallback_scene_like_the_baseline() {
    let parity = skip_unless_parity!();
    let world = world_dir(&parity);
    let output = scratch_output(&world, "noplugin");
    let _ = fs::remove_file(&output);
    let session = WorldSession {
        game: SupportedGame::Fo4,
        plugin_paths: Vec::new(),
        data_paths: Vec::new(),
        archive_paths: Vec::new(),
    };
    let bounds = CellBounds { min_x: -1, min_y: -1, max_x: 1, max_y: 1 };
    let scene = extract::load_worldspace(&session, WORLDSPACE, bounds, RenderSettings::default()).unwrap();

    let report = offline::render_world_scene_offscreen(&scene, &job(&output, 64, 48)).unwrap();

    let golden = world.join("noplugin");
    assert!(report.ok);
    assert_eq!(fs::read(&output).unwrap(), fs::read(golden.join("render.png")).unwrap(), "noplugin: PNG");
    assert_eq!(
        offline::report_file_text(&report),
        fs::read_to_string(golden.join("report.json")).unwrap(),
        "noplugin: report"
    );
    fs::remove_file(&output).unwrap();
}

#[test]
fn existing_output_is_not_overwritten() {
    let dir = std::env::temp_dir().join(format!("world_no_overwrite_{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let output = dir.join("render.png");
    fs::write(&output, b"sentinel").unwrap();
    let scene = fixtures::tiny_scene();

    let report = offline::render_world_scene_offscreen(&scene, &job(&output, 64, 48)).unwrap();

    assert!(report.ok);
    assert_eq!(fs::read(&output).unwrap(), b"sentinel");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn zero_dimensions_are_rejected_before_writing() {
    let dir = std::env::temp_dir().join(format!("world_zero_{}", std::process::id()));
    let output = dir.join("render.png");
    let scene = fixtures::tiny_scene();

    let err = offline::render_world_scene_offscreen(&scene, &job(&output, 0, 48)).unwrap_err();

    assert!(err.to_string().contains("width and height must be positive"));
    assert!(!output.exists());
}
