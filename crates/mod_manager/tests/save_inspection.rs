use mod_manager::op::{CancelToken, Op};
use mod_manager::save_inspection::{self, Inspection};
use mod_manager::saves::{self, Save};
use serde_json::json;
use std::path::{Path, PathBuf};

fn text(value: &str) -> Vec<u8> {
    let mut bytes = (value.len() as u16).to_le_bytes().to_vec();
    bytes.extend(value.as_bytes());
    bytes
}

fn save_fixture(path: &Path) {
    let mut fields = [11u32.to_le_bytes(), 7u32.to_le_bytes()].concat();
    fields.extend(text("Fixture Character"));
    fields.extend(42u32.to_le_bytes());
    fields.extend(text("Fixture Settlement"));
    fields.extend(text("01.02.03"));
    fields.extend(text("HumanRace"));
    fields.extend(0u16.to_le_bytes());
    fields.extend(1f32.to_le_bytes());
    fields.extend(2f32.to_le_bytes());
    fields.extend(133000000000000000u64.to_le_bytes());
    let mut file = b"FO4_SAVEGAME".to_vec();
    file.extend((fields.len() as u32).to_le_bytes());
    file.extend(fields);
    file.extend(b"generated inert body");
    std::fs::write(path, file).unwrap();
}

struct Layout {
    version: u32,
    form_version: u8,
    regular: Vec<&'static str>,
    light: Vec<&'static str>,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            version: 15,
            form_version: 68,
            regular: vec!["Fallout4.esm", "Fixture.esp"],
            light: vec!["Small.esl"],
            width: 2,
            height: 1,
            pixels: vec![0; 8],
        }
    }
}

fn plugin_fixture(path: &Path, layout: &Layout) -> Save {
    save_fixture(path);
    let original = std::fs::read(path).unwrap();
    let length = u32::from_le_bytes(original[12..16].try_into().unwrap()) as usize;
    let mut header = original[16..16 + length].to_vec();
    header[..4].copy_from_slice(&layout.version.to_le_bytes());
    header.extend(layout.width.to_le_bytes());
    header.extend(layout.height.to_le_bytes());
    let mut table = vec![layout.regular.len() as u8];
    for name in &layout.regular {
        table.extend(text(name));
    }
    if layout.version == 15 && layout.form_version >= 68 {
        table.extend((layout.light.len() as u16).to_le_bytes());
        for name in &layout.light {
            table.extend(text(name));
        }
    }
    let mut file = b"FO4_SAVEGAME".to_vec();
    file.extend((header.len() as u32).to_le_bytes());
    file.extend(header);
    file.extend(&layout.pixels);
    file.push(layout.form_version);
    file.extend(text("1.10.163.0"));
    file.extend((table.len() as u32).to_le_bytes());
    file.extend(table);
    file.extend(b"inert generated body");
    std::fs::write(path, file).unwrap();
    save(path)
}

fn save(path: &Path) -> Save {
    let (_, _, size, modified) = saves::stamp(path).unwrap();
    Save {
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        path: path.to_string_lossy().into_owned(),
        size,
        modified,
        companion: String::new(),
        identity: None,
    }
}

fn message<T>(result: mod_manager::error::Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

fn inspect(save: &Save) -> mod_manager::error::Result<Inspection> {
    save_inspection::inspect(save, &CancelToken::new())
}

#[test]
fn owned_inventory_companion_and_basic_header_preserve_source_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("saves");
    std::fs::create_dir(&root).unwrap();
    let path = root.join("Fixture.fos");
    save_fixture(&path);
    std::fs::write(root.join("Fixture.f4se"), b"generated extender companion").unwrap();
    std::fs::write(root.join("ignored.tmp"), b"not a save").unwrap();
    let before = std::fs::read(&path).unwrap();
    let index = saves::inventory("profile", "fallout4", &root, false, &Op::none()).unwrap();
    assert_eq!(index.files.len(), 1);
    assert!(index.files[0].companion.ends_with("Fixture.f4se"));
    let data = saves::header(&index.files[0], &CancelToken::new()).unwrap();
    assert_eq!(data.player, "Fixture Character");
    assert_eq!((data.level, data.number, data.header_version), (42, 7, 11));
    assert_eq!(data.location, "Fixture Settlement");
    assert!(data.created.starts_with("2022-"), "{}", data.created);
    assert!(data.created.ends_with("+00:00"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(data.coverage.contains("unverified"));
    let mut changed = before;
    changed.extend(b"changed");
    std::fs::write(&path, changed).unwrap();
    assert!(message(saves::header(&index.files[0], &CancelToken::new())).contains("changed after"));
}

#[test]
fn malformed_basic_headers_are_rejected_without_changing_the_save() {
    for (fault, expected) in [
        ("oversized-text", "4 KiB field limit"),
        ("oversized-header", "unsupported basic header size"),
        ("undersized-header", "beyond the declared basic header"),
        ("invalid-utf8", "invalid UTF-8"),
        ("control-text", "control characters"),
        ("invalid-filetime", "invalid creation timestamp"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("Fixture.fos");
        save_fixture(&path);
        let mut data = std::fs::read(&path).unwrap();
        match fault {
            "oversized-text" => data[24..26].copy_from_slice(&4097u16.to_le_bytes()),
            "oversized-header" => data[12..16].copy_from_slice(&65537u32.to_le_bytes()),
            "undersized-header" => data[12..16].copy_from_slice(&8u32.to_le_bytes()),
            "invalid-utf8" => data[26] = 0xff,
            "control-text" => data[26] = 1,
            _ => {
                let end = 16 + u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
                data[end - 8..end].copy_from_slice(&u64::MAX.to_le_bytes());
            }
        }
        std::fs::write(&path, &data).unwrap();
        let listed = saves::inventory("p", "fallout4", directory.path(), false, &Op::none()).unwrap();
        let error = message(saves::header(&listed.files[0], &CancelToken::new()));
        assert!(error.contains(expected), "{fault}: {error}");
        assert_eq!(std::fs::read(&path).unwrap(), data);
    }
}

#[test]
fn generated_versions_and_light_tables_read_only() {
    for (version, form, light) in [
        (11, 60, vec![]),
        (12, 61, vec![]),
        (13, 67, vec![]),
        (15, 67, vec![]),
        (15, 68, vec!["Small.esl"]),
        (15, 100, vec!["Small.esl"]),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("generated.fos");
        let source = plugin_fixture(
            &path,
            &Layout {
                version,
                form_version: form,
                light: light.clone(),
                ..Layout::default()
            },
        );
        let before = std::fs::read(&path).unwrap();
        let result = inspect(&source).unwrap();
        assert_eq!(result.regular, ["Fallout4.esm", "Fixture.esp"]);
        assert_eq!(result.light, light);
        assert_eq!((result.width, result.height), (2, 1));
        assert_eq!(result.basic.player, "Fixture Character");
        assert_eq!((result.game_version.as_str(), result.form_version), ("1.10.163.0", form));
        assert!(result.basic.coverage.contains("body"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn corrupt_or_unsupported_metadata_fails_without_writes() {
    for fault in [
        "version", "combination", "image", "table", "truncated-image", "truncated-table",
        "trailing-table", "duplicate", "unsafe-name", "light-count",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("generated.fos");
        plugin_fixture(&path, &Layout::default());
        let mut data = std::fs::read(&path).unwrap();
        let header_end = 16 + u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
        let table_size_at = header_end + 8 + 1 + 2 + "1.10.163.0".len();
        match fault {
            "version" => data[16..20].copy_from_slice(&16u32.to_le_bytes()),
            "combination" => data[16..20].copy_from_slice(&13u32.to_le_bytes()),
            "image" => {
                data[header_end - 8..header_end - 4].copy_from_slice(&8192u32.to_le_bytes());
                data[header_end - 4..header_end].copy_from_slice(&8192u32.to_le_bytes());
            }
            "table" => data[table_size_at..table_size_at + 4]
                .copy_from_slice(&(8 * 1024 * 1024 + 1u32).to_le_bytes()),
            "truncated-image" => data.truncate(header_end + 7),
            "truncated-table" => data.truncate(table_size_at + 6),
            "trailing-table" => {
                let size = u32::from_le_bytes(data[table_size_at..table_size_at + 4].try_into().unwrap());
                data[table_size_at..table_size_at + 4].copy_from_slice(&(size + 1).to_le_bytes());
            }
            "duplicate" => {
                plugin_fixture(&path, &Layout { regular: vec!["Fixture.esp", "fixture.ESP"], ..Layout::default() });
                data = std::fs::read(&path).unwrap();
            }
            "unsafe-name" => {
                plugin_fixture(&path, &Layout { regular: vec!["../escape.esp"], ..Layout::default() });
                data = std::fs::read(&path).unwrap();
            }
            _ => {
                plugin_fixture(&path, &Layout { regular: vec![], ..Layout::default() });
                data = std::fs::read(&path).unwrap();
                data[table_size_at + 5..table_size_at + 7].copy_from_slice(&4097u16.to_le_bytes());
            }
        }
        std::fs::write(&path, &data).unwrap();
        assert!(inspect(&save(&path)).is_err(), "{fault}");
        assert_eq!(std::fs::read(&path).unwrap(), data);
    }
}

#[test]
fn comparison_of_two_saves_reports_indices_types_case_and_add_remove() {
    let directory = tempfile::tempdir().unwrap();
    let left = inspect(&plugin_fixture(
        &directory.path().join("left.fos"),
        &Layout { regular: vec!["Base.esm", "A.esp", "Move.esp"], light: vec!["Small.esl"], ..Layout::default() },
    ))
    .unwrap();
    let right = inspect(&plugin_fixture(
        &directory.path().join("right.fos"),
        &Layout { regular: vec!["base.ESM", "New.esp", "Small.esl"], light: vec!["Move.esp"], ..Layout::default() },
    ))
    .unwrap();
    let cancel = CancelToken::new();
    let result = save_inspection::compare_saved(&left, &right, &cancel).unwrap();
    assert_eq!(result.missing, ["A.esp"]);
    assert_eq!(result.added, ["New.esp"]);
    assert_eq!(result.type_changed, ["Move.esp", "Small.esl"]);
    assert_eq!(
        result.moved,
        [
            ("Move.esp".into(), "02".into(), "FE:000".into()),
            ("Small.esl".into(), "FE:000".into(), "02".into())
        ]
    );
    assert!(!result.same_plugins);
    let mut upper = left.clone();
    upper.regular = left.regular.iter().map(|n| n.to_uppercase()).collect();
    assert!(save_inspection::compare_saved(&left, &upper, &cancel).unwrap().same_plugins);
}

fn catalog_plugin(name: &str, enabled: bool, path: &str, light: bool, priority: i64, known: bool) -> serde_json::Value {
    json!({"name": name, "path": path, "enabled": enabled, "priority": priority,
           "header": if known { json!({"flags": {"esl": light}}) } else { json!(null) }})
}

#[test]
fn profile_comparison_reports_missing_disabled_added_unknown_and_order() {
    let directory = tempfile::tempdir().unwrap();
    let source = inspect(&plugin_fixture(
        &directory.path().join("generated.fos"),
        &Layout { regular: vec!["Base.esm", "Disabled.esp", "Missing.esp"], light: vec!["Small.esl"], ..Layout::default() },
    ))
    .unwrap();
    let mut plugins = vec![
        catalog_plugin("Base.esm", true, "generated", false, 0, true),
        catalog_plugin("Disabled.esp", false, "generated", false, 0, true),
        catalog_plugin("Missing.esp", true, "", false, 0, true),
        catalog_plugin("New.esp", true, "generated", false, 1, true),
        catalog_plugin("Small.esl", true, "generated", true, 2, true),
    ];
    let mut catalog = json!({"game": "fo4", "plugins": plugins, "issues": []});
    let cancel = CancelToken::new();
    let result = save_inspection::compare_profile(&source, &catalog, &cancel).unwrap();
    assert_eq!(result.missing, ["Missing.esp"]);
    assert_eq!(result.disabled, ["Disabled.esp"]);
    assert_eq!(result.added, ["New.esp"]);
    assert!(!result.same_plugins);
    plugins.push(catalog_plugin("Unknown.esp", true, "generated", false, 3, false));
    catalog["plugins"] = json!(plugins);
    let result = save_inspection::compare_profile(&source, &catalog, &cancel).unwrap();
    assert_eq!(result.unknown, ["Unknown.esp"]);
    assert!(result.moved.is_empty());
    catalog["game"] = json!("skyrimse");
    assert!(message(save_inspection::compare_profile(&source, &catalog, &cancel)).contains("Fallout 4"));
}

#[test]
fn selected_source_identity_blocks_same_size_timestamp_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("selected source saves");
    std::fs::create_dir(&root).unwrap();
    plugin_fixture(&root.join("generated.fos"), &Layout::default());
    let indexed = saves::inventory("p", "fallout4", &root, true, &Op::none()).unwrap();
    assert!(indexed.external && indexed.files[0].identity.is_some());
    let original = PathBuf::from(&indexed.files[0].path);
    let before = std::fs::read(&original).unwrap();
    let modified = std::fs::metadata(&original).unwrap().modified().unwrap();
    std::fs::rename(&original, root.join("moved.fos")).unwrap();
    std::fs::write(&original, &before).unwrap();
    std::fs::File::options().write(true).open(&original).unwrap().set_modified(modified).unwrap();
    assert!(message(inspect(&indexed.files[0])).contains("changed after"));
    assert_eq!(std::fs::read(&original).unwrap(), before);
    assert_eq!(std::fs::read(root.join("moved.fos")).unwrap(), before);
}

#[test]
fn screenshot_converts_premultiplied_pixels_and_keeps_source_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("colors.fos");
    let source = plugin_fixture(
        &path,
        &Layout { width: 3, height: 1, pixels: vec![255, 0, 0, 255, 0, 255, 0, 255, 64, 0, 0, 128], ..Layout::default() },
    );
    let before = std::fs::read(&path).unwrap();
    let image = save_inspection::screenshot(&inspect(&source).unwrap(), &CancelToken::new()).unwrap();
    assert_eq!(image.dimensions(), (3, 1));
    assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0]);
    assert_eq!(image.get_pixel(1, 0).0, [0, 255, 0]);
    assert!((126..=128).contains(&image.get_pixel(2, 0).0[0]));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn screenshot_thumbnail_cancel_and_stale_bounds() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("wide.fos");
    let source = plugin_fixture(
        &path,
        &Layout { width: 2048, height: 1, pixels: [0u8, 0, 255, 255].repeat(2048), ..Layout::default() },
    );
    let saved = inspect(&source).unwrap();
    let image = save_inspection::screenshot(&saved, &CancelToken::new()).unwrap();
    assert_eq!(image.dimensions(), (1024, 1));
    assert_eq!(image.get_pixel(0, 0).0, [0, 0, 255]);
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(save_inspection::screenshot(&saved, &cancel).unwrap_err().is_cancelled());

    let directory = tempfile::tempdir().unwrap();
    for fault in ["size", "offset", "dimensions", "stale"] {
        let path = directory.path().join(format!("{fault}.fos"));
        let mut saved = inspect(&plugin_fixture(&path, &Layout::default())).unwrap();
        match fault {
            "size" => (saved.width, saved.height) = (8192, 8192),
            "offset" => saved.image_offset = 0,
            "dimensions" => (saved.width, saved.height) = (1, 1),
            _ => {
                let mut bytes = std::fs::read(&path).unwrap();
                bytes.extend(b"generated changed fixture");
                std::fs::write(&path, bytes).unwrap();
            }
        }
        assert!(save_inspection::screenshot(&saved, &CancelToken::new()).is_err(), "{fault}");
    }
}

fn documents_fixture(directory: &Path) -> (PathBuf, PathBuf) {
    let documents = directory.join("redirected Documents");
    let source = documents.join("My Games").join("Fallout4").join("Saves");
    std::fs::create_dir_all(&source).unwrap();
    save_fixture(&source.join("Global.fos"));
    std::fs::write(source.join("Global.f4se"), b"generated global companion").unwrap();
    (documents, source)
}

#[test]
fn invalid_discovery_keeps_source_intact() {
    let directory = tempfile::tempdir().unwrap();
    let (documents, _) = documents_fixture(directory.path());
    let fallout = || Ok("fallout4".to_string());
    assert!(saves::global_inventory("p", &fallout, Path::new("relative/Documents"), &Op::none()).is_err());
    let other = || Ok("starfield".to_string());
    assert!(message(saves::global_inventory("p", &other, &documents, &Op::none())).contains("Fallout 4"));
    let calls = std::cell::Cell::new(0);
    let switching = || {
        calls.set(calls.get() + 1);
        Ok(if calls.get() >= 3 { "starfield" } else { "fallout4" }.to_string())
    };
    assert!(message(saves::global_inventory("p", &switching, &documents, &Op::none())).contains("game changed"));
    assert_eq!(saves::game(&json!({"_modbox_game": "fo4"})), "fallout4");
}

#[cfg(windows)]
#[test]
fn global_directory_junction_is_rejected_without_following() {
    let directory = tempfile::tempdir().unwrap();
    let (documents, source) = documents_fixture(directory.path());
    let retained = source.with_file_name("retained fixture");
    std::fs::rename(&source, &retained).unwrap();
    let output = std::process::Command::new("cmd.exe")
        .args(["/c", "mklink", "/J"])
        .arg(source.components().collect::<PathBuf>())
        .arg(retained.components().collect::<PathBuf>())
        .output()
        .unwrap();
    assert!(output.status.success());
    let game = || Ok("fallout4".to_string());
    let error = message(saves::global_inventory("p", &game, &documents, &Op::none()));
    std::fs::remove_dir(&source).unwrap();
    assert!(error.contains("reparse"), "{error}");
}
