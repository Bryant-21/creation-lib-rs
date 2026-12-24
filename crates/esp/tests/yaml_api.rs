use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use esp_authoring_core::export::{
    ExportOptions, TextFormat, export_plugin_text, export_plugin_to_dir, export_record,
};
use esp_authoring_core::import::{ImportOptions, import_dir_to_plugin, import_plugin_text};
use esp_authoring_core::plugin_runtime::{plugin_handle_load_no_py, plugin_handle_save_no_py};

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
