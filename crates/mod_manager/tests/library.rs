mod common;
mod library_support;

use mod_manager::error::Error;
use mod_manager::library::{Library, ModChange};
use mod_manager::mo2_inspection::{ImportPreview, inspect};
use mod_manager::op::{CancelToken, NoCheckpoint, Op};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use library_support::*;

fn preview(path: &Path) -> ImportPreview {
    inspect(path, &CancelToken::new(), &BTreeMap::new()).unwrap()
}

fn imported() -> (tempfile::TempDir, PathBuf, Library) {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    let library = create(dir.path());
    library.import_mo2(&preview(&source), None, false, &none()).unwrap();
    (dir, source, library)
}

fn customize_with(
    library: &Library,
    profile: &str,
    id: &str,
    f: impl FnOnce(&mut ModChange),
) {
    let mut change = ModChange::default();
    f(&mut change);
    library.customize(profile, id, &change).unwrap();
}

#[test]
fn mo2_ini_profile_import_priority_metadata_and_source_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    let before = digest(&source);
    let preview_all = preview(&source.join("ModOrganizer.ini"));
    assert_eq!(preview_all.game, "Fallout 4");
    assert_eq!(preview_all.profiles.len(), 2);
    let names: Vec<_> = preview_all.profiles[0].mods.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["Base", "Override", "Disabled", "Visual_separator"]);
    assert_eq!(preview_all.profiles[0].mods[0].category, "Visuals");
    assert!(preview_all.profiles[0].mods.iter().all(|m| m.group == "Visual"));
    assert!(!preview_all.profiles[0].mods[2].enabled);
    let profile_only = preview(&source.join("profiles").join("Default"));
    assert_eq!(profile_only.profiles.len(), 1);
    assert_eq!(profile_only.profiles[0].name, "Default");

    let library = create(dir.path());
    let chosen = vec![preview_all.profiles[0].id.clone()];
    let outcome = library
        .import_mo2(&preview_all, Some(&chosen), false, &none())
        .unwrap();
    assert_eq!(outcome.imported, 1);
    let profile = library.profiles().unwrap().remove(0);
    assert!(profile.files["plugins.txt"].is_string() && profile.files["Fallout4.ini"].is_string());
    let rows = library.rows(&profile.id).unwrap();
    customize_with(&library, &profile.id, &rows[0].id, |c| {
        c.group = Some("My group".into());
        c.tags = Some("favorite".into());
        c.notes = Some("mine".into());
        c.enabled = Some(false);
    });
    library.reorder(&profile.id, &rows[1].id, 0).unwrap();
    assert_eq!(library.import_mo2(&preview_all, None, false, &none()).unwrap().imported, 1);
    assert_eq!(library.import_mo2(&preview_all, None, false, &none()).unwrap().imported, 0);
    let refreshed: BTreeMap<_, _> = library
        .rows(&profile.id)
        .unwrap()
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect();
    assert!(refreshed["Base"].group == "My group" && !refreshed["Base"].enabled);
    assert!(refreshed["Base"].notes == "mine" && refreshed["Base"].tags == "favorite");
    assert_eq!(refreshed["Override"].priority, 0);
    assert_eq!(digest(&source), before);
}

#[test]
fn sync_mo2_replaces_order_enabled_and_plugin_files_from_the_instance() {
    let (_dir, source, library) = imported();
    let profile = library.profiles().unwrap().into_iter().find(|p| p.name == "Default").unwrap();
    let rows = library.rows(&profile.id).unwrap();
    let base = rows.iter().find(|r| r.name == "Base").unwrap().id.clone();
    customize_with(&library, &profile.id, &base, |c| c.enabled = Some(false));
    library.reorder(&profile.id, &base, 3).unwrap();

    std::fs::create_dir_all(source.join("mods/Fresh")).unwrap();
    let folder = source.join("profiles/Default");
    std::fs::write(folder.join("modlist.txt"), "+Fresh\n-Override\n+Base\n").unwrap();
    std::fs::write(folder.join("plugins.txt"), "*Fresh.esp\n").unwrap();
    library.sync_mo2(&preview(&source), &profile.id, None, &none()).unwrap();

    let synced: Vec<(String, bool)> = library
        .rows(&profile.id)
        .unwrap()
        .into_iter()
        .map(|r| (r.name, r.enabled))
        .collect();
    assert_eq!(
        synced,
        [("Base".into(), true), ("Override".into(), false), ("Fresh".into(), true)]
    );
    let files = library.profiles().unwrap().into_iter().find(|p| p.id == profile.id).unwrap().files;
    assert_eq!(files["plugins.txt"], "*Fresh.esp\n");
    assert!(files["_modbox_instance_id"].is_string());
}

#[test]
fn profile_export_conflict_winners_hidden_files_and_priority() {
    let (_dir, source, library) = imported();
    let before = digest(&source);
    let profile = library.profiles().unwrap().remove(0);
    let plan = library.export_plan(&profile.id, &none()).unwrap();
    assert_eq!(plan.conflicts["textures/shared.txt"], ["Base", "Override"]);
    let output = library.export(&plan, &none()).unwrap();
    assert!(output.starts_with(library.root().join("exports")));
    assert_eq!(std::fs::read(output.join("textures/shared.txt")).unwrap(), b"override");
    assert!(!output.join("meta.ini").exists() && !output.join("hidden.mohidden").exists());
    assert!(!output.join("plugins.txt").exists());
    let row = library
        .rows(&profile.id)
        .unwrap()
        .into_iter()
        .find(|r| r.name == "Base")
        .unwrap();
    library.reorder(&profile.id, &row.id, 3).unwrap();
    let again = library.export_plan(&profile.id, &none()).unwrap();
    assert_eq!(
        std::fs::read(&again.files["textures/shared.txt"].path).unwrap(),
        b"base"
    );
    assert_eq!(digest(&source), before);
}

#[test]
fn installs_commit_once_and_never_replace() {
    let dir = tempfile::tempdir().unwrap();
    let path = common::make_package(dir.path(), true);
    let before = std::fs::read(&path).unwrap();
    let library = create(dir.path());
    let profile = library.create_profile("Main", "", "", &none()).unwrap().id;
    let package = open_package(&path);
    let plan = plain_plan(&package);
    let mod_id = library
        .install(&package, &plan, "Fixture", &profile, &Default::default(), &none())
        .unwrap();
    let destination = library.root().join("mods").join(&mod_id);
    assert_eq!(std::fs::read(destination.join("standard/shared.txt")).unwrap(), b"standard");
    assert!(library.rows(&profile).unwrap()[0].enabled);
    let error = message(library.install(&package, &plan, "FIXTURE", &profile, &Default::default(), &none()));
    assert!(error.contains("already has this name"), "{error}");
    assert_eq!(std::fs::read_dir(library.root().join("mods")).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(library.root().join(".staging")).unwrap().count(), 0);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn metadata_failure_after_file_move_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let profile = library.create_profile("Main", "", "", &none()).unwrap().id;
    execute(
        &library,
        "CREATE TRIGGER reject_mod BEFORE INSERT ON mods BEGIN SELECT RAISE(ABORT, 'fixture metadata failure'); END",
    );
    let package = open_package(&common::make_package(dir.path(), true));
    let plan = plain_plan(&package);
    let error = library
        .install(&package, &plan, "Failure", &profile, &Default::default(), &none())
        .unwrap_err();
    assert!(matches!(error, Error::Database(_)));
    assert!(error.to_string().contains("fixture metadata failure"));
    assert!(library.rows(&profile).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(library.root().join("mods")).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(library.root().join(".staging")).unwrap().count(), 0);
}

#[test]
fn failed_source_copy_and_cancelled_export_roll_back() {
    let (dir, _source, library) = imported();
    let profile = library.profiles().unwrap().remove(0).id;
    let plan = library.export_plan(&profile, &none()).unwrap();
    let cancel = CancelToken::new();
    let progress = |_: Option<f64>, _: &str| cancel.cancel();
    let op = Op { cancel: &cancel, progress: &progress, checkpoint: &NoCheckpoint };
    assert!(library.export(&plan, &op).unwrap_err().is_cancelled());
    assert_eq!(std::fs::read_dir(library.root().join("exports")).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(library.root().join(".staging")).unwrap().count(), 0);

    let folder = write_folder(&dir.path().join("vanishing"), &[("a.txt", "a")]);
    let package = open_package(&folder);
    std::fs::remove_file(folder.join("a.txt")).unwrap();
    let plan = BTreeMap::from([("safe".to_string(), "a.txt".to_string())]);
    assert!(library
        .install(&package, &plan, "Failure", &profile, &Default::default(), &none())
        .is_err());
    assert_eq!(std::fs::read_dir(library.root().join("mods")).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(library.root().join(".staging")).unwrap().count(), 0);
}

#[test]
fn refuse_nonempty_library_and_overlapping_mo2() {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    assert!(message(Library::open(&source, true)).contains("empty folder"));
    let overview = preview(&source);
    let nested = Library::open(source.join("new-library"), true).unwrap().0;
    assert!(message(nested.import_mo2(&overview, None, false, &none())).contains("separate"));
}

#[test]
fn source_changed_after_preview_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let folder = write_folder(&dir.path().join("package"), &[("a.txt", "before")]);
    let package = open_package(&folder);
    let file = folder.join("a.txt");
    let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
    std::fs::write(&file, "after!").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified + std::time::Duration::from_secs(1))
        .unwrap();
    let library = create(dir.path());
    let profile = library.create_profile("Main", "", "", &none()).unwrap().id;
    let plan = BTreeMap::from([("a.txt".to_string(), "a.txt".to_string())]);
    let error = message(library.install(&package, &plan, "Changed", &profile, &Default::default(), &none()));
    assert!(error.contains("changed"), "{error}");
    assert!(library.rows(&profile).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(library.root().join(".staging")).unwrap().count(), 0);
}

#[test]
fn bad_archive_crc_rolls_back_install() {
    let dir = tempfile::tempdir().unwrap();
    let archive_path = dir.path().join("Stored.zip");
    {
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&archive_path).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        archive.start_file("base.txt", options).unwrap();
        archive.write_all(b"base").unwrap();
        archive.finish().unwrap();
    }
    let mut content = std::fs::read(&archive_path).unwrap();
    let offset = {
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&archive_path).unwrap()).unwrap();
        let entry = archive.by_name("base.txt").unwrap();
        entry.data_start() as usize
    };
    content[offset] ^= 1;
    std::fs::write(&archive_path, content).unwrap();
    let package = open_package(&archive_path);
    let library = create(dir.path());
    let profile = library.create_profile("Main", "", "", &none()).unwrap().id;
    let plan = BTreeMap::from([("base.txt".to_string(), "base.txt".to_string())]);
    let error = message(library.install(&package, &plan, "Corrupt", &profile, &Default::default(), &none()));
    assert!(error.to_lowercase().contains("crc") || error.to_lowercase().contains("checksum"), "{error}");
    assert!(library.rows(&profile).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(library.root().join("mods")).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(library.root().join(".staging")).unwrap().count(), 0);
    let _ = std::io::stdout().flush();
}

#[test]
fn foreign_and_missing_enabled_mods_block_partial_export() {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    std::fs::write(
        source.join("profiles/Default/modlist.txt"),
        "*GameContent\n+MissingMod\n+Base\n",
    )
    .unwrap();
    let library = create(dir.path());
    let overview = preview(&source.join("profiles").join("Default"));
    assert!(overview.warnings.iter().any(|w| w.contains("missing mod folder")));
    library.import_mo2(&overview, None, false, &none()).unwrap();
    let profile = library.profiles().unwrap().remove(0).id;
    assert!(message(library.export_plan(&profile, &none())).contains("no importable"));
}

fn lifecycle() -> (tempfile::TempDir, PathBuf, Library, mod_manager::library::Profile) {
    let (dir, source, library) = imported();
    let profile = library.profiles().unwrap().remove(0);
    (dir, source, library, profile)
}

#[test]
fn delete_restore_retains_shared_mods_organization_sources_and_restart() {
    let (_dir, source, library, profile) = lifecycle();
    let before = digest(&source.join("profiles"));
    let row = library.rows(&profile.id).unwrap().remove(1);
    customize_with(&library, &profile.id, &row.id, |c| {
        c.enabled = Some(false);
        c.group = Some("Local/Textures".into());
        c.notes = Some("shared note".into());
    });
    let rows = library.rows(&profile.id).unwrap();
    let expected_files = library
        .profiles()
        .unwrap()
        .into_iter()
        .find(|p| p.id == profile.id)
        .unwrap()
        .files;
    let other = library.profiles().unwrap().remove(1);
    let other_rows = library.rows(&other.id).unwrap();
    library.delete_profile(&profile.id, &none()).unwrap();
    let (reopened, _) = Library::open(library.root(), false).unwrap();
    assert_eq!(reopened.profiles().unwrap().len(), 1);
    assert_eq!(reopened.rows(&other.id).unwrap(), other_rows);
    assert_eq!(reopened.deleted_profiles().unwrap()[0].id, profile.id);
    let outcome = reopened
        .import_mo2(&preview(&source), None, true, &none())
        .unwrap();
    assert_eq!(outcome.imported, 0);
    reopened.restore_profile(&profile.id, &none()).unwrap();
    assert_eq!(reopened.rows(&profile.id).unwrap(), rows);
    let restored = reopened
        .profiles()
        .unwrap()
        .into_iter()
        .find(|p| p.id == profile.id)
        .unwrap();
    assert_eq!(restored.files, expected_files);
    assert_eq!(digest(&source.join("profiles")), before);
}

#[test]
fn legacy_unmanaged_rows_stay_outside_managed_lists_and_exports() {
    let (_dir, source, library, profile) = lifecycle();
    execute(
        &library,
        "INSERT INTO mods(id,name,source,kind) VALUES ('legacy-game','Unmanaged fixture','','foreign')",
    );
    execute(
        &library,
        &format!("INSERT INTO entries VALUES ('{}', 'legacy-game',99,1,'')", profile.id),
    );
    let (reopened, _) = Library::open(library.root(), false).unwrap();
    reopened
        .import_mo2(&preview(&source), None, true, &none())
        .unwrap();
    assert!(reopened
        .rows(&profile.id)
        .unwrap()
        .iter()
        .all(|r| r.kind != "foreign"));
    assert!(!reopened.export_plan(&profile.id, &none()).unwrap().files.is_empty());
    assert!(reopened
        .unmanaged_names(&profile.id)
        .unwrap()
        .contains(&"Unmanaged fixture".to_string()));
}

#[test]
fn restore_profile_requires_removed_mod_first_and_preserves_snapshot() {
    let (dir, _source, library, profile) = lifecycle();
    let package_dir = write_folder(&dir.path().join("generated"), &[("file.txt", "x")]);
    let identifier = install_folder(&library, &package_dir, "Generated owned fixture", &profile.id);
    customize_with(&library, &profile.id, &identifier, |c| {
        c.enabled = Some(false);
        c.group = Some("Before/Restore".into());
    });
    library.delete_profile(&profile.id, &none()).unwrap();
    let backup = library
        .uninstall(&library.review_owned(&identifier, &none()).unwrap(), &none())
        .unwrap();
    assert!(message(library.restore_profile(&profile.id, &none())).contains("Restore removed mod content"));
    assert!(!library.deleted_profiles().unwrap().is_empty());
    assert!(library.profiles().unwrap().iter().all(|p| p.id != profile.id));
    let (entry, current) = library.review_restore(&backup, &none()).unwrap();
    library
        .restore(&backup, current.as_ref(), Some(&entry.backup_token), &none())
        .unwrap();
    library.restore_profile(&profile.id, &none()).unwrap();
    let row = library
        .rows(&profile.id)
        .unwrap()
        .into_iter()
        .find(|r| r.id == identifier)
        .unwrap();
    assert!(!row.enabled && row.group == "Before/Restore");
}

#[test]
fn running_runtime_blocks_payload_writes_and_reports_a_readonly_database() {
    let o = setup_owned();
    let session = o.library.root().join("runtime/sessions/fixture");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("status.json"), r#"{"state":"running"}"#).unwrap();
    assert!(o.library.runtime_active().unwrap());
    let review = o.library.review_owned(&o.mod_id, &none());
    let package = open_package(&o.replacement);
    let plan = plain_plan(&package);
    let guard = "running runtime before changing installed payloads";
    assert!(message(o.library.install(&package, &plan, "Blocked", &o.profile, &Default::default(), &none())).contains(guard));
    assert!(message(o.library.uninstall(&review.unwrap(), &none())).contains(guard));
    let error = message(o.library.customize(
        &o.profile,
        &o.mod_id,
        &ModChange { notes: Some("later".into()), ..Default::default() },
    ));
    assert!(error.contains("running native runtime"), "{error}");
    let (reopened, report) = Library::open(o.library.root(), false).unwrap();
    assert!(report.is_empty());
    assert_eq!(reopened.rows(&o.profile).unwrap()[0].id, o.mod_id);
}
