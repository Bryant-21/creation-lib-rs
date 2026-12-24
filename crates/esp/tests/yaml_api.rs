use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use esp_authoring_core::export::{
    ExportOptions, TextFormat, export_plugin_text, export_plugin_to_dir, export_record,
};
use esp_authoring_core::import::{ImportOptions, import_dir_to_plugin, import_plugin_text};
use esp_authoring_core::plugin_runtime::{
    compiled_schema_for_game_str, plugin_handle_load_no_py, plugin_handle_save_no_py,
};

fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path.strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
    out.sort();
    out
}

fn fo4_data_dir() -> Option<PathBuf> {
    for key in ["FO4_DATA_DIR", "FO4_DIR"] {
        if let Ok(value) = std::env::var(key) {
            let root = PathBuf::from(value);
            let data = if root.join("Data").is_dir() { root.join("Data") } else { root };
            if data.join("Fallout4.esm").is_file() {
                return Some(data);
            }
        }
    }
    // MK_PARITY_DIR is <repo>/data/parity; the repo .env carries FO4_DIR.
    let env_file = PathBuf::from(std::env::var("MK_PARITY_DIR").ok()?).join("../../.env");
    let text = fs::read_to_string(env_file).ok()?;
    let line = text.lines().find_map(|l| l.strip_prefix("FO4_DIR="))?;
    let data = PathBuf::from(line.trim().trim_matches('"')).join("Data");
    data.join("Fallout4.esm").is_file().then_some(data)
}

#[test]
fn fixture_yaml_matches_baseline() {
    let Ok(parity) = std::env::var("MK_PARITY_DIR") else {
        eprintln!("skipping: MK_PARITY_DIR not set");
        return;
    };
    let dir = Path::new(&parity).join("f2");
    let plugin = dir.join("F2Fixture.esp");
    if !plugin.is_file() {
        eprintln!("skipping: no {}", plugin.display());
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("yaml");
    let options = ExportOptions { game: Some("fo4".into()), jobs: Some(1), ..Default::default() };
    export_plugin_to_dir(&plugin, &out, &options).unwrap();

    let expected_root = dir.join("yaml");
    assert_eq!(files_under(&expected_root), files_under(&out), "file set differs");
    for rel in files_under(&expected_root) {
        assert_eq!(
            fs::read(expected_root.join(&rel)).unwrap(),
            fs::read(out.join(&rel)).unwrap(),
            "{} differs from baseline",
            rel.display()
        );
    }

    let rebuilt = tmp.path().join("F2Fixture.esp");
    import_dir_to_plugin(&out, &rebuilt, &ImportOptions { game: Some("fo4".into()), jobs: Some(1), ..Default::default() })
        .unwrap();
    assert_eq!(fs::read(&plugin).unwrap(), fs::read(&rebuilt).unwrap(), "yaml -> esp not byte-exact");
}

#[test]
fn export_record_matches_dir_file() {
    let Ok(parity) = std::env::var("MK_PARITY_DIR") else { return };
    let dir = Path::new(&parity).join("f2");
    let plugin = dir.join("F2Fixture.esp");
    if !plugin.is_file() {
        return;
    }
    let value = export_record(&plugin, Some("fo4"), 0x000810).unwrap();
    let text = esp_authoring_core::export::value_to_text(&value, TextFormat::Yaml).unwrap();
    let expected =
        fs::read_to_string(dir.join("yaml/records/MISC/Misc1 - 000810_F2Fixture.esp.yaml")).unwrap();
    assert_eq!(text, expected);
}

/// X+, X-, Y+, Y-, Z+, Z- as red, green, blue and an unused byte. Z- is black, because YAML leaves zeros out.
const SIX_COLOURS: [u8; 24] =
    [1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0, 13, 14, 15, 0, 0, 0, 0, 0];

fn chunk(signature: &[u8; 4], header: &[u32], size: usize, body: &[u8]) -> Vec<u8> {
    let mut out = signature.to_vec();
    out.extend_from_slice(&(size as u32).to_le_bytes());
    header.iter().for_each(|word| out.extend_from_slice(&word.to_le_bytes()));
    out.extend_from_slice(body);
    out
}

fn record(signature: &[u8; 4], form_id: u32, body: &[u8]) -> Vec<u8> {
    chunk(signature, &[0, form_id, 0, 131], body.len(), body)
}

fn group(label: u32, kind: u32, body: &[u8]) -> Vec<u8> {
    chunk(b"GRUP", &[label, kind, 0, 0], body.len() + 24, body)
}

fn subrecord(signature: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = signature.to_vec();
    out.extend_from_slice(&(data.len() as u16).to_le_bytes());
    out.extend_from_slice(data);
    out
}

/// The subrecord at its full size, all zero but for the six colours.
fn light_data(record: &str, signature: &str, colours: &[u8; 24]) -> Vec<u8> {
    let schema = compiled_schema_for_game_str("fo4").unwrap();
    let spec = schema.record_def(record).unwrap().subrecords.iter().find(|sub| sub.id == signature).unwrap();
    let tokens = spec.codec.as_deref().unwrap().strip_prefix("struct:").unwrap();
    let mut data = vec![0u8; tokens.split(',').map(|token| if token == "B" { 1 } else { 4 }).sum()];
    let offset = if signature == "DALC" { 0 } else { 40 };
    data[offset..offset + 24].copy_from_slice(colours);
    subrecord(signature.as_bytes().try_into().unwrap(), &data)
}

fn plugin_with_light_data(path: &Path) {
    let mut header = 1.0f32.to_le_bytes().to_vec();
    header.extend_from_slice(&3u32.to_le_bytes());
    header.extend_from_slice(&0x900u32.to_le_bytes());
    let cell = [subrecord(b"DATA", &1u16.to_le_bytes()), light_data("CELL", "XCLL", &SIX_COLOURS)].concat();
    let template = [light_data("LGTM", "DATA", &SIX_COLOURS), light_data("LGTM", "DALC", &SIX_COLOURS)].concat();
    let top = |signature: &[u8; 4], body: &[u8]| group(u32::from_le_bytes(*signature), 0, body);
    let plugin = [
        chunk(b"TES4", &[0, 0, 0, 131], 18, &subrecord(b"HEDR", &header)),
        top(b"LGTM", &record(b"LGTM", 0x801, &template)),
        top(b"WTHR", &record(b"WTHR", 0x802, &light_data("WTHR", "DALC", &SIX_COLOURS))),
        top(b"CELL", &group(8, 2, &group(4, 3, &record(b"CELL", 0x800, &cell)))),
    ];
    fs::write(path, plugin.concat()).unwrap();
}

fn export_light_yaml(root: &Path) -> PathBuf {
    let plugin = root.join("Light.esp");
    plugin_with_light_data(&plugin);
    let yaml = root.join("yaml");
    let options = ExportOptions { game: Some("fo4".into()), jobs: Some(1), ..Default::default() };
    export_plugin_to_dir(&plugin, &yaml, &options).unwrap();
    yaml
}

fn assert_builds_colours(yaml: &Path, colours: &[u8; 24]) {
    let rebuilt = yaml.with_file_name("Rebuilt.esp");
    let options = ImportOptions { game: Some("fo4".into()), jobs: Some(1), ..Default::default() };
    import_dir_to_plugin(yaml, &rebuilt, &options).unwrap();
    let built = fs::read(&rebuilt).unwrap();
    for (record, signature) in [("CELL", "XCLL"), ("LGTM", "DATA"), ("LGTM", "DALC"), ("WTHR", "DALC")] {
        let expected = light_data(record, signature, colours);
        assert!(built.windows(expected.len()).any(|window| window == expected), "{record}.{signature} has other colours");
    }
}

#[test]
fn six_directional_ambient_colours_survive_the_authoring_dir() {
    let tmp = tempfile::tempdir().unwrap();
    assert_builds_colours(&export_light_yaml(tmp.path()), &SIX_COLOURS);
}

/// YAML written before the signs had names of their own: one value per axis, the minus side's.
#[test]
fn old_directional_ambient_names_set_both_sides() {
    let tmp = tempfile::tempdir().unwrap();
    let yaml = export_light_yaml(tmp.path());
    for file in files_under(&yaml) {
        let path = yaml.join(file);
        let text = fs::read_to_string(&path).unwrap();
        let old: Vec<String> =
            text.lines().filter(|line| !line.contains("Plus")).map(|line| line.replace("Minus", "")).collect();
        fs::write(&path, old.join("\n")).unwrap();
    }
    let both = [4, 5, 6, 0, 4, 5, 6, 0, 10, 11, 12, 0, 10, 11, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert_builds_colours(&yaml, &both);
}

/// The subrecord at its full size, all zero but for `values` (field id, little-endian bits).
fn struct_data(game: &str, record: &str, signature: &str, values: [(&str, u32); 2]) -> Vec<u8> {
    let schema = compiled_schema_for_game_str(game).unwrap();
    let spec = schema.record_def(record).unwrap().subrecords.iter().find(|sub| sub.id == signature).unwrap();
    let tokens = spec.codec.as_deref().unwrap().strip_prefix("struct:").unwrap().split(',');
    let mut data = Vec::new();
    for (token, field) in tokens.zip(&spec.fields) {
        let bits = values.iter().find(|(id, _)| *id == field.id).map_or(0, |(_, bits)| *bits);
        let size = match token { "B" => 1, "H" => 2, _ => 4 };
        data.extend_from_slice(&bits.to_le_bytes()[..size]);
    }
    subrecord(signature.as_bytes().try_into().unwrap(), &data)
}

/// xEdit gives both fields of each pair one name, so they once shared a YAML key and a value.
#[test]
fn fields_xedit_names_alike_keep_their_own_values() {
    let (walk, run) = (1.5f32.to_bits(), 2.5f32.to_bits());
    for (game, form_version, record_type, signature, values) in [
        ("fo4", 131, "MGEF", "DATA", [("actor_value", 0x801), ("actor_value_1", 0x802)]),
        ("fo76", 208, "MGEF", "DATA", [("actor_value", 0x801), ("actor_value_1", 0x802)]),
        ("skyrimse", 44, "RACE", "SPED", [("rotate_walk", walk), ("rotate_walk_1", run)]),
    ] {
        let data = struct_data(game, record_type, signature, values);
        let mut header = 1.0f32.to_le_bytes().to_vec();
        header.extend_from_slice(&1u32.to_le_bytes());
        header.extend_from_slice(&0x900u32.to_le_bytes());
        let four_cc: &[u8; 4] = record_type.as_bytes().try_into().unwrap();
        let plugin = [
            chunk(b"TES4", &[0, 0, 0, 131], 18, &subrecord(b"HEDR", &header)),
            group(u32::from_le_bytes(*four_cc), 0, &chunk(four_cc, &[0, 0x800, 0, form_version], data.len(), &data)),
        ];
        let tmp = tempfile::tempdir().unwrap();
        let (source, yaml, rebuilt) = (tmp.path().join("Twin.esp"), tmp.path().join("yaml"), tmp.path().join("Rebuilt.esp"));
        fs::write(&source, plugin.concat()).unwrap();
        let options = ExportOptions { game: Some(game.into()), jobs: Some(1), ..Default::default() };
        export_plugin_to_dir(&source, &yaml, &options).unwrap();
        let options = ImportOptions { game: Some(game.into()), jobs: Some(1), ..Default::default() };
        import_dir_to_plugin(&yaml, &rebuilt, &options).unwrap();
        let built = fs::read(&rebuilt).unwrap();
        assert!(built.windows(data.len()).any(|window| window == data), "{game} {record_type}.{signature} has other values");
    }
}

const DEFAULT_MASTERS: [&str; 6] = [
    "DLCworkshop01.esm",
    "DLCworkshop02.esm",
    "DLCworkshop03.esm",
    "DLCRobot.esm",
    "DLCCoast.esm",
    "DLCNukaWorld.esm",
];

/// Reads each official master and checks three paths against the original bytes:
/// binary load/save and the single-file lossless YAML export/import must be
/// byte-exact. The authoring-dir path is a mod-authoring format (records sorted
/// by filename, deleted/duplicate placeholders dropped), so it is only reported.
#[test]
fn fo4_official_masters_round_trip() {
    let Some(data) = fo4_data_dir() else {
        eprintln!("skipping: FO4 data dir not found (set FO4_DIR)");
        return;
    };
    let names: Vec<String> = match std::env::var("MK_YAML_API_MASTERS") {
        Ok(list) => list.split(',').map(str::to_string).collect(),
        Err(_) => DEFAULT_MASTERS.map(String::from).to_vec(),
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    for name in names {
        let original_path = data.join(&name);
        if !original_path.is_file() {
            eprintln!("skip {name}: not installed");
            continue;
        }
        let original = fs::read(&original_path).unwrap();
        let src = original_path.to_string_lossy().into_owned();

        let start = Instant::now();
        let binary_out = tmp.path().join(format!("{name}.bin"));
        let handle = plugin_handle_load_no_py(&src, Some("fo4"), None, None, true).unwrap();
        plugin_handle_save_no_py(handle, &binary_out.to_string_lossy()).unwrap();
        let binary_ok = fs::read(&binary_out).unwrap() == original;
        let binary_time = start.elapsed();

        let start = Instant::now();
        let text = tmp.path().join(format!("{name}.lossless.yaml"));
        export_plugin_text(&src, &text.to_string_lossy(), Some("fo4"), "lossless", "yaml").unwrap();
        let lossless_out = tmp.path().join(format!("{name}.lossless"));
        import_plugin_text(&text.to_string_lossy(), &lossless_out.to_string_lossy(), Some("fo4"), None).unwrap();
        let lossless_ok = fs::read(&lossless_out).unwrap() == original;
        let lossless_time = start.elapsed();

        let start = Instant::now();
        let dir_note = if original.len() > 4_000_000 && std::env::var("MK_YAML_API_AUTHORING_DIR").is_err() {
            "skipped (large; set MK_YAML_API_AUTHORING_DIR=1)".to_string()
        } else {
            let yaml_dir = tmp.path().join(format!("{name}.dir"));
            export_plugin_to_dir(&original_path, &yaml_dir, &ExportOptions { game: Some("fo4".into()), ..Default::default() })
                .unwrap();
            let dir_out = tmp.path().join(format!("{name}.dirbuilt"));
            let dir_result = import_dir_to_plugin(
                &yaml_dir,
                &dir_out,
                &ImportOptions { game: Some("fo4".into()), master_esm_paths: vec![data.join("Fallout4.esm").to_string_lossy().into_owned()], ..Default::default() },
            );
            let note = match dir_result {
                Ok(()) => format!("{} vs {} bytes", original.len(), fs::metadata(&dir_out).unwrap().len()),
                Err(err) => format!("import error: {err}"),
            };
            fs::remove_file(&dir_out).ok();
            fs::remove_dir_all(&yaml_dir).ok();
            note
        };
        eprintln!(
            "{name} ({} bytes): binary exact={binary_ok} ({binary_time:.1?}); lossless yaml exact={lossless_ok} ({lossless_time:.1?}); authoring dir [info] {dir_note} ({:.1?})",
            original.len(),
            start.elapsed()
        );
        if !binary_ok {
            failures.push(format!("{name}: binary round trip differs"));
        }
        if !lossless_ok {
            failures.push(format!("{name}: lossless yaml round trip differs"));
        }
        for path in [&binary_out, &text, &lossless_out] {
            fs::remove_file(path).ok();
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
