mod common;
mod controller_support;
mod library_support;
mod profile_support;
mod pe_package_support;

use mod_manager::mo2_migration::DeletedProfiles;
use mod_manager::controller::{Controller, JobState};
use mod_manager::error::{Error, Result};
use mod_manager::library::{Library, ModChange};
use mod_manager::op::Checkpoint;
use mod_manager::{target_profiles, target_sources};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use controller_support::*;
use library_support::FailAt;

const SEAM: &str = "mo2_import.before-profile-commit";

fn finish(controller: &mut Controller) {
    settle(controller);
    assert!(controller.state.error.is_empty(), "{}", controller.state.error);
}

fn outcome(controller: &mut Controller, expected: JobState) {
    settle(controller);
    assert_eq!(controller.state.job_state, expected, "{}", controller.state.error);
}

struct CancelAtSeam(&'static str);

impl Checkpoint for CancelAtSeam {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.0 { Err(Error::cancelled()) } else { Ok(()) }
    }
}

fn files_of(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(directory: &Path, into: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, into);
            } else {
                into.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(root, &mut files);
    files
}

fn entries(path: &Path) -> usize {
    std::fs::read_dir(path).unwrap().count()
}

struct Isolated {
    dir: tempfile::TempDir,
    c: Controller,
    automatic: PathBuf,
}

fn isolated() -> Isolated {
    let dir = tempfile::tempdir().unwrap();
    let mut c = controller(dir.path());
    c.inspect_mo2(&common::make_mo2(dir.path()), BTreeMap::new()).unwrap();
    finish(&mut c);
    let automatic = dir.path().join("app-data").join("mod_manager").join("library");
    Isolated { dir, c, automatic }
}

fn selected(c: &Controller) -> Vec<String> {
    c.state.reviews.import_preview.as_ref().unwrap().profiles.iter().map(|p| p.id.clone()).collect()
}

#[test]
fn first_run_automatic_import_repeat_and_unchanged_source() {
    let Isolated { dir, mut c, automatic } = isolated();
    let source = dir.path().join("fixture-mo2");
    let before = files_of(&source);
    assert_eq!(c.resolve_destination("   ").unwrap(), automatic);
    assert!(!automatic.exists());
    let ids = selected(&c);
    c.import_profiles(&ids, "", DeletedProfiles::Ask).unwrap();
    finish(&mut c);
    assert_eq!(c.library.as_ref().unwrap().root(), automatic);
    assert_eq!(c.state.profiles.len(), 2);
    for name in ["mods", ".staging", "exports", "downloads"] {
        assert!(automatic.join(name).is_dir(), "{name}");
    }
    assert_eq!(entries(&automatic.join("mods")), 0);
    let (profile, row) = (c.state.profile_id.clone(), c.state.rows[0].id.clone());
    let change = ModChange { notes: Some("keep local organization".into()), ..ModChange::default() };
    c.library.as_ref().unwrap().customize(&profile, &row, &change).unwrap();
    c.refresh().unwrap();
    c.import_profiles(&ids, "", DeletedProfiles::Ask).unwrap();
    finish(&mut c);
    assert!(c.state.status.contains("Imported 0 new profiles"), "{}", c.state.status);
    assert_eq!(c.state.rows[0].notes, "keep local organization");
    assert_eq!(files_of(&source), before);
}

#[test]
fn unexpected_destinations_are_preserved_with_no_default_fallback() {
    for kind in ["occupied", "file", "malformed_marker"] {
        let Isolated { dir, mut c, automatic } = isolated();
        let custom = dir.path().join("custom");
        let protected = if kind == "file" {
            std::fs::write(&custom, b"unexpected file").unwrap();
            custom.clone()
        } else {
            std::fs::create_dir(&custom).unwrap();
            let name = if kind == "malformed_marker" { ".modbox21-library.json" } else { "keep.txt" };
            let protected = custom.join(name);
            std::fs::write(&protected, b"unexpected file").unwrap();
            protected
        };
        let ids = selected(&c);
        c.import_profiles(&ids, custom.to_str().unwrap(), DeletedProfiles::Ask).unwrap();
        outcome(&mut c, JobState::Failed);
        assert!(c.library.is_none(), "{kind}");
        assert!(c.state.error.contains(custom.to_str().unwrap()), "{kind}: {}", c.state.error);
        assert_eq!(std::fs::read(&protected).unwrap(), b"unexpected file", "{kind}");
        assert!(!automatic.exists(), "{kind}");
        if custom.is_dir() {
            assert_eq!(entries(&custom), 1, "{kind}");
        }
    }
}

#[test]
fn import_failure_rolls_back_profiles_and_reuses_the_created_library() {
    for cancelled in [true, false] {
        let Isolated { mut c, automatic, .. } = isolated();
        c.checkpoint = if cancelled { Arc::new(CancelAtSeam(SEAM)) } else { Arc::new(FailAt(SEAM)) };
        let ids = selected(&c);
        c.import_profiles(&ids, "", DeletedProfiles::Ask).unwrap();
        outcome(&mut c, if cancelled { JobState::Cancelled } else { JobState::Failed });
        assert!(c.library.is_none());
        assert!(Library::open(&automatic, false).unwrap().0.profiles().unwrap().is_empty());
        if !cancelled {
            let error = &c.state.error;
            assert!(error.contains("permissions and available disk space"), "{error}");
            assert!(error.contains(automatic.to_str().unwrap()), "{error}");
        }
        c.checkpoint = Arc::new(mod_manager::op::NoCheckpoint);
        c.import_profiles(&ids, "", DeletedProfiles::Ask).unwrap();
        finish(&mut c);
        assert_eq!(c.state.profiles.len(), 2);
        assert_eq!(entries(&automatic.join("mods")), 0);
    }
}

#[test]
fn a_game_inside_the_library_is_rejected_before_creation() {
    let dir = tempfile::tempdir().unwrap();
    let game = profile_support::game_fixture(dir.path());
    let mut c = controller(dir.path());
    let error = message(c.create_instance("fo4", &game, game.join("manager").to_str().unwrap(), "Default"));
    assert!(error.contains("separate"), "{error}");
    assert!(!game.join("manager").exists() && !c.busy());
}

#[test]
fn standalone_create_repeats_into_the_same_profile_and_leaves_the_game_alone() {
    let dir = tempfile::tempdir().unwrap();
    let game = profile_support::game_fixture(dir.path());
    let before = files_of(&game);
    let library = dir.path().join("library");
    let mut c = controller(dir.path());
    c.create_instance("fo4", &game, library.to_str().unwrap(), "Default").unwrap();
    finish(&mut c);
    assert_eq!(c.state.profiles.len(), 1);
    let profile = c.state.profiles[0].clone();
    assert_eq!(profile.name, "Default");
    assert_eq!(profile.files["_modbox_game"], "Fallout 4");
    assert_eq!(c.state.profile_id, profile.id);
    assert_eq!(c.state.executables.len(), 2);
    assert!(c.state.status.starts_with("Standalone instance ready"), "{}", c.state.status);
    c.create_instance("fo4", &game, "", "Default").unwrap();
    finish(&mut c);
    assert_eq!((c.state.profiles.len(), c.state.profile_id.as_str()), (1, profile.id.as_str()));
    assert_eq!(files_of(&game), before);
}

struct Full {
    _dir: tempfile::TempDir,
    c: Controller,
    root: PathBuf,
    alias: PathBuf,
}

impl Drop for Full {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.alias);
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn full() -> Full {
    let dir = tempfile::tempdir().unwrap();
    let root = common::make_mo2(dir.path());
    let base = dir.path().join("redirected base");
    std::fs::create_dir(&base).unwrap();
    std::fs::rename(root.join("mods"), base.join("mods")).unwrap();
    std::fs::rename(root.join("profiles"), base.join("profiles")).unwrap();
    write(
        &root.join("ModOrganizer.ini"),
        &format!(
            "[General]\ngameName=Fallout4\nselected_profile=Default\n[Settings]\nbase_directory={}\n",
            base.to_string_lossy().replace('\\', "/")
        ),
    );
    write(&base.join("mods/Unassigned example/orphan.txt"), "independent orphan data");
    write(
        &base.join("mods/Unassigned example/meta.ini"),
        "[General]\nversion=7\nmodid=42\nfileid=99\nnotes=orphan notes\ntags=fixture\n",
    );
    let target = dir.path().join("ordinary linked target");
    std::fs::create_dir_all(target.join("empty/nested")).unwrap();
    write(&target.join("linked.txt"), "shared linked content");
    let alias = base.join("mods/Linked fixture");
    library_support::junction(&alias, &target);
    for profile in std::fs::read_dir(base.join("profiles")).unwrap() {
        let file = profile.unwrap().path().join("modlist.txt");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("+Linked fixture\n{text}")).unwrap();
    }
    write(&base.join("overwrite/generated.txt"), "highest priority generated output");
    write(&base.join("downloads/archive.7z"), "not a decoder fixture; inventory only");
    write(
        &base.join("downloads/archive.7z.meta"),
        "[General]\nmodID=42\nfileID=99\nversion=7\naccess_token=never retain\nurl=https://invalid/?token=secret\n",
    );
    let c = controller(dir.path());
    Full { _dir: dir, c, root, alias }
}

#[test]
fn one_action_imports_every_profile_and_a_repeat_keeps_local_organization() {
    let mut f = full();
    let root = f.root.clone();
    let m = &mut f.c;
    let root = &root;
    m.migrate_mo2(root, "", BTreeMap::new(), DeletedProfiles::Ask).unwrap();
    finish(m);
    let result = m.state.reviews.instance_migration.clone().unwrap();
    assert_eq!(result.state, "complete", "{:?}", result.issues);
    assert_eq!((result.original_profiles, result.referenced.len(), result.downloads), (2, 5, 1));
    assert_eq!(m.state.profiles.len(), 2);
    assert!(
        result.warnings.iter().any(|w| w.starts_with("MO2 overwrite (1 file, ") && w.contains("redirected base")),
        "{:?}",
        result.warnings
    );
    assert_eq!(m.state.profiles.iter().find(|p| p.id == m.state.profile_id).unwrap().name, "Default");
    assert!(m.state.status.starts_with("Import complete: 2 source profiles, 5 mod-folder references"), "{}", m.state.status);
    let library = m.library.clone().unwrap();
    assert_eq!(entries(&library.root().join("mods")), 0);
    let linked = m.state.rows.iter().find(|row| row.name == "Linked fixture").unwrap().id.clone();
    let change = ModChange { notes: Some("local change".into()), group: Some("Local".into()), ..ModChange::default() };
    library.customize(&m.state.profile_id.clone(), &linked, &change).unwrap();
    m.refresh().unwrap();
    let library_id = library.id().to_owned();
    m.migrate_mo2(root, "", BTreeMap::new(), DeletedProfiles::Ask).unwrap();
    finish(m);
    let again = m.state.reviews.instance_migration.clone().unwrap();
    assert_eq!((again.new_profiles, again.referenced.len()), (0, 5));
    assert_eq!(m.library.as_ref().unwrap().id(), library_id);
    assert_eq!(m.state.rows[m.state.rows_by_id[&linked]].notes, "local change");
}

#[test]
fn sync_takes_mo2_plugin_and_mod_states_into_the_selected_launch_target() {
    let mut f = full();
    let root = f.root.clone();
    let m = &mut f.c;
    m.migrate_mo2(&root, "", BTreeMap::new(), DeletedProfiles::Ask).unwrap();
    finish(m);
    let library = m.library.clone().unwrap();
    let profile = m.state.profile_id.clone();
    let parent = root.parent().unwrap();
    let [selected, other] = ["OG", "AE"].map(|name| {
        let game = pe_package_support::make_game(parent, name, [1, 10, 163, 0]);
        pe_package_support::add_target(&library, name, &game)
    });
    // What the Plugins pane saves for a target: a copy of the plugin files that hides the profile's.
    let stale = serde_json::json!({
        "Fallout4.ini": "[Local]\nkept=1\n",
        "plugins.txt": "Fixture.esp\n",
        "loadorder.txt": "Fixture.esp\n",
        "lockedorder.txt": "Fixture.esp|0\n",
        "_modbox_plugin_validation": "{}",
    });
    for target in [&selected, &other] {
        library.db(|db| target_profiles::write_files(db.conn(), target, &profile, &stale)).unwrap();
    }
    m.refresh().unwrap();
    m.select_target(&selected).unwrap();
    // A mod without plugins, so switching it leaves the plugin files alone.
    let linked = m.state.rows.iter().find(|row| row.name == "Linked fixture").unwrap().clone();
    let shown = |m: &Controller| m.state.rows.iter().find(|row| row.id == linked.id).unwrap().enabled;
    let switches = |target: &str| library.db(|db| target_sources::switches(db.conn(), target, &profile)).unwrap();
    let switched = serde_json::json!({ linked.id.clone(): !linked.enabled });
    for target in [&other, &selected] {
        m.select_target(target).unwrap();
        m.set_target_enabled(vec![linked.id.clone()], !linked.enabled).unwrap();
        finish(m);
        assert_eq!(switches(target), switched);
    }

    let folder = parent.join("redirected base/profiles/Default");
    std::fs::write(folder.join("plugins.txt"), "*Fixture.esp\n*Fresh.esp\n").unwrap();
    std::fs::write(folder.join("loadorder.txt"), "Fixture.esp\nFresh.esp\n").unwrap();
    m.sync_mo2_profile(BTreeMap::new()).unwrap();
    finish(m);

    let base = serde_json::to_value(&library.profiles().unwrap().into_iter().find(|p| p.id == profile).unwrap().files).unwrap();
    let files = |target: &str| library.db(|db| target_profiles::files(db.conn(), target, &profile, &base)).unwrap();
    let synced = files(&selected);
    assert_eq!(synced["plugins.txt"], "*Fixture.esp\n*Fresh.esp\n");
    assert_eq!(synced["loadorder.txt"], "Fixture.esp\nFresh.esp\n");
    assert!(synced.get("lockedorder.txt").is_none() && synced.get("_modbox_plugin_validation").is_none());
    assert_eq!(synced["Fallout4.ini"], "[Local]\nkept=1\n");
    // Only the selected target is in the backup, so only it may lose its own order.
    assert_eq!(files(&other)["plugins.txt"], "Fixture.esp\n");
    assert_eq!(shown(m), linked.enabled);
    assert_eq!((switches(&selected), switches(&other)), (serde_json::json!({}), switched.clone()));
    let backup: String = library
        .db(|db| Ok(db.conn().query_row("SELECT json_extract(snapshot,'$.files.\"plugins.txt\"') FROM profile_backups", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(backup, "Fixture.esp\n");

    let backup = m.state.profile_backups[0]["id"].as_str().unwrap().to_owned();
    m.review_profile_backup(&backup).unwrap();
    finish(m);
    m.restore_profile_backup().unwrap();
    finish(m);
    assert_eq!(shown(m), !linked.enabled);
    assert_eq!(switches(&selected), switched);
}

#[test]
fn import_of_a_deleted_profile_prompts_then_honours_the_answer() {
    let Isolated { dir: _dir, mut c, .. } = isolated();
    let ids = selected(&c);
    c.import_profiles(&ids, "", DeletedProfiles::Ask).unwrap();
    finish(&mut c);
    let removed = c.state.profile_id.clone();
    c.library.as_ref().unwrap().delete_profile(&removed, &mod_manager::op::Op::none()).unwrap();

    c.import_profiles(&ids, "", DeletedProfiles::Ask).unwrap();
    finish(&mut c);
    let prompt = c.state.reviews.deleted_reimport.clone().expect("prompt");
    assert!(!prompt.migrate && prompt.profiles.len() == 1);
    assert!(c.state.status.starts_with("Nothing imported"), "{}", c.state.status);

    c.import_profiles(&ids, "", DeletedProfiles::Keep).unwrap();
    finish(&mut c);
    assert!(c.state.reviews.deleted_reimport.is_none());
    assert!(c.state.status.contains("Left deleted as chosen"), "{}", c.state.status);
    assert!(c.library.as_ref().unwrap().profiles().unwrap().iter().all(|p| p.id != removed));

    c.import_profiles(&ids, "", DeletedProfiles::Replace).unwrap();
    finish(&mut c);
    let library = c.library.as_ref().unwrap();
    assert!(library.profiles().unwrap().iter().any(|p| p.id == removed));
    assert!(library.deleted_profiles().unwrap().is_empty());
}
