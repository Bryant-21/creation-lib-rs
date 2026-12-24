mod common;
#[path = "db_support/mod.rs"]
mod support;

use mod_manager::mo2_import::import_mo2;
use mod_manager::mo2_inspection::{ImportPreview, inspect, qt_string, read_ini};
use mod_manager::op::{CancelToken, Op};
use mod_manager::payload;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn message<T>(result: mod_manager::error::Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

fn preview(path: &Path) -> ImportPreview {
    inspect(path, &CancelToken::new(), &BTreeMap::new()).unwrap()
}

#[cfg(windows)]
fn junction(link: &Path, target: &Path) {
    let normalized = |path: &Path| path.components().collect::<PathBuf>();
    let output = std::process::Command::new("cmd.exe")
        .args(["/c", "mklink", "/J"])
        .arg(normalized(link))
        .arg(normalized(target))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn qt_scalar_decoding_preserves_paths_and_unicode() {
    for (raw, expected) in [
        ("  \"ordinary value\"  ", "ordinary value"),
        (r"@ByteArray(C:\\Games\\Fallout\x204)", "C:\\Games\\Fallout 4"),
        (r"@ByteArray(\xc3\x84sthetik)", "\u{c4}sthetik"),
        (r"@ByteArray(\xe9)", "\u{e9}"),
        ("@ByteArray(\u{6771}\u{4eac})", "\u{6771}\u{4eac}"),
    ] {
        assert_eq!(qt_string(raw), expected, "{raw}");
    }
}

#[test]
fn executable_metadata_filter_preserves_unicode_case_matching() {
    let directory = tempfile::tempdir().unwrap();
    let ini = directory.path().join("ModOrganizer.ini");
    std::fs::write(
        &ini,
        "[customExecutables]\n1\\title=Fixture\n1\\arguments=--ap\u{130}key fixture\n2\\title=Plain\n2\\arguments=--api-token abc\n3\\title=Keyed\n3\\arguments=--Api_Key x\n",
    )
    .unwrap();
    let config = read_ini(&ini).unwrap();
    let p = directory.path();
    let value = mod_manager::mo2_inspection::configuration(&config, p, p, p, p);
    let executables = value["executables"].as_array().unwrap();
    assert_eq!(executables[0]["arguments"], "[credential-bearing command field omitted]");
    assert_eq!(executables[1]["arguments"], "--api-token abc");
    assert_eq!(executables[2]["arguments"], "[credential-bearing command field omitted]");
}

#[test]
fn empty_profile_with_absent_mods_directory_is_valid_metadata_import() {
    fn utf16(text: &str) -> Vec<u8> {
        [vec![0xff, 0xfe], text.encode_utf16().flat_map(u16::to_le_bytes).collect()].concat()
    }
    for encoding in ["utf-8-sig", "utf-16", "cp1252"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("Empty instance");
        let profile = root.join("profiles").join("Default");
        std::fs::create_dir_all(&profile).unwrap();
        let encode = |text: &str| match encoding {
            "utf-16" => utf16(text),
            "utf-8-sig" => [b"\xef\xbb\xbf".to_vec(), text.as_bytes().to_vec()].concat(),
            _ => text.as_bytes().to_vec(),
        };
        std::fs::write(root.join("ModOrganizer.ini"), encode("[General]\ngameName=Fallout 4\n[Settings]\n")).unwrap();
        std::fs::write(profile.join("modlist.txt"), encode("# Empty MO2 profile\n")).unwrap();
        let result = preview(&root);
        assert_eq!(result.profiles.len(), 1);
        assert!(result.profiles[0].mods.is_empty(), "{encoding}");
        assert!(result.warnings.iter().any(|w| w.contains("mods directory is missing")));
        let (_library, db) = support::library();
        let value = serde_json::to_value(&result).unwrap();
        let imported = support::atomically(db.conn(), |c| import_mo2(c, &directory.path().join("library"), &value, None, false, false, &Op::none()));
        assert_eq!(imported.unwrap().0, 1);
    }
}

#[test]
fn unmanaged_display_text_is_not_a_file_path_but_managed_names_still_are() {
    let directory = tempfile::tempdir().unwrap();
    let root = common::make_mo2(directory.path());
    let modlist = root.join("profiles/Default/modlist.txt");
    std::fs::write(&modlist, "*Unmanaged: ExamplePlugin\n").unwrap();
    let result = preview(modlist.parent().unwrap());
    assert_eq!(result.profiles[0].mods[0].kind, "foreign");
    assert!(result.profiles[0].mods[0].source.is_empty());
    std::fs::write(&modlist, "+../Escape\n").unwrap();
    let error = message(inspect(modlist.parent().unwrap(), &CancelToken::new(), &BTreeMap::new()));
    assert!(error.contains("Unsafe Windows path"), "{error}");
}

#[cfg(windows)]
#[test]
fn redirected_instance_junctions_and_unmanaged_labels_import_without_reading_links() {
    let directory = tempfile::tempdir().unwrap();
    let tmp = directory.path();
    let container = tmp.join("External data");
    std::fs::create_dir(&container).unwrap();
    let base = common::make_mo2(&container);
    let instance = tmp.join("Instance name");
    std::fs::create_dir(&instance).unwrap();
    let encoded = base.to_string_lossy().replace('\\', "/").replace(' ', r"\x20");
    let ini = instance.join("ModOrganizer.ini");
    std::fs::write(
        &ini,
        format!("[General]\ngameName=Fallout 4\n[Settings]\nbase_directory=@ByteArray({encoded})\nmod_directory=%base_dir%/mods\nprofiles_directory=%BASE_DIR%/profiles\n"),
    )
    .unwrap();
    let profile = base.join("profiles/Default/modlist.txt");
    std::fs::write(&profile, "+Linked content\n*Unmanaged: ExamplePlugin\n+Base\n").unwrap();
    let target = tmp.join("Link target");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("meta.ini"), "This metadata must never be read.").unwrap();
    let links = [base.join("mods/Linked content"), base.join("mods/Unused link")];
    for link in &links {
        junction(link, &target);
    }
    let result = inspect(&ini, &CancelToken::new(), &BTreeMap::new());
    let skipped;
    let imported;
    let export = {
        let result = result.as_ref().unwrap();
        skipped = result.warnings.iter().filter(|w| w.starts_with("Skipped linked")).count();
        let default = result.profiles.iter().find(|p| p.name == "Default").unwrap();
        let by_name: BTreeMap<_, _> = default.mods.iter().map(|m| (m.name.as_str(), m)).collect();
        assert_eq!(by_name["Unmanaged: ExamplePlugin"].kind, "foreign");
        assert!(by_name["Unmanaged: ExamplePlugin"].source.is_empty());
        assert!(by_name["Linked content"].enabled && by_name["Linked content"].source.is_empty());
        let (_library, db) = support::library();
        let value = serde_json::to_value(result).unwrap();
        let selected = [default.id.clone()];
        imported = (
            support::atomically(db.conn(), |c| import_mo2(c, &tmp.join("library"), &value, Some(&selected), false, false, &Op::none())).unwrap().0,
            support::atomically(db.conn(), |c| import_mo2(c, &tmp.join("library"), &value, Some(&selected), false, false, &Op::none())).unwrap().0,
        );
        payload::export_plan(db.conn(), &default.id, &Op::none())
    };
    for link in &links {
        std::fs::remove_dir(link).unwrap();
    }
    assert_eq!(skipped, 2);
    assert_eq!(imported, (1, 0));
    let error = message(export);
    assert!(error.contains("Linked content") && error.contains("no importable"), "{error}");
    assert_eq!(std::fs::read_to_string(target.join("meta.ini")).unwrap(), "This metadata must never be read.");
}

#[cfg(windows)]
#[test]
fn linked_profile_is_skipped_but_linked_selected_root_is_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let root = common::make_mo2(directory.path());
    let link = root.join("profiles/Linked profile");
    junction(&link, &root.join("profiles/Default"));
    let outcome = (
        inspect(&root, &CancelToken::new(), &BTreeMap::new()),
        inspect(&link, &CancelToken::new(), &BTreeMap::new()),
    );
    std::fs::remove_dir(&link).unwrap();
    let first = outcome.0.unwrap();
    assert_eq!(first.profiles.len(), 2);
    assert!(first.warnings.iter().any(|w| w.contains("Skipped linked or reparse-point profile")));
    assert!(message(outcome.1).contains("Links and Windows reparse"));
}

#[cfg(windows)]
#[test]
fn approved_mapping_provides_source_without_changing_the_link() {
    let directory = tempfile::tempdir().unwrap();
    let tmp = directory.path();
    let root = common::make_mo2(tmp);
    let alias = root.join("mods/Linked content");
    let target = tmp.join("target");
    std::fs::create_dir_all(target.join("textures")).unwrap();
    std::fs::write(target.join("textures/linked.txt"), b"synthetic linked payload").unwrap();
    std::fs::write(target.join("meta.ini"), "[General]\nversion=1\n").unwrap();
    std::fs::write(root.join("profiles/Default/modlist.txt"), "+Linked content\n+Base\n").unwrap();
    junction(&alias, &target);
    (|| {
        let first = preview(&root);
        let link = first.linked_sources[0].clone();
        assert!(link.can_use_target && link.source.is_empty());
        assert_eq!(link.status, "Source approval required");
        let mappings = BTreeMap::from([(link.alias.clone(), link.target.clone())]);
        let approved = inspect(&root, &CancelToken::new(), &mappings).unwrap();
        let resolved = mod_manager::executables::resolve(&target).unwrap();
        assert_eq!(approved.linked_sources[0].source, resolved.to_string_lossy());
        assert_eq!(approved.linked_sources[0].status, "Approved read-only source mapping");
        assert_eq!(approved.configuration["source_mappings"][&link.alias], resolved.to_string_lossy().as_ref());

        let (_library, db) = support::library();
        let selected = [first.profiles.iter().find(|p| p.name == "Default").unwrap().id.clone()];
        let import = |value: &ImportPreview| {
            support::atomically(db.conn(), |c| import_mo2(c, &tmp.join("library"), &serde_json::to_value(value).unwrap(), Some(&selected), false, false, &Op::none())).unwrap()
        };
        assert_eq!(import(&first).0, 1);
        assert_eq!(import(&approved), (0, 1), "approval repairs the existing import");
        assert_eq!(import(&approved), (0, 0));
        let plan = payload::export_plan(db.conn(), &selected[0], &Op::none()).unwrap();
        assert!(plan.files.contains_key("textures/linked.txt"));
        std::fs::create_dir_all(tmp.join("library/.staging")).unwrap();
        let staged = payload::export(&tmp.join("library"), &plan, &Op::none()).unwrap();
        assert_eq!(std::fs::read(staged.join("textures/linked.txt")).unwrap(), b"synthetic linked payload");
        assert!(std::fs::symlink_metadata(&alias).is_ok());
    })();
    std::fs::remove_dir(&alias).unwrap();
}
