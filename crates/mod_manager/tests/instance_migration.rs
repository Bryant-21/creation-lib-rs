#![cfg(windows)]

mod common;
mod library_support;
mod retention_support;

use mod_manager::error::{Error, Result};
use mod_manager::library::Library;
use mod_manager::mo2_migration::{DeletedProfiles, MigrationResult, discover, migrate};
use mod_manager::op::{CancelToken, Checkpoint, NoCheckpoint, Op};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use library_support::*;

struct Full {
    _dir: tempfile::TempDir,
    root: PathBuf,
    base: PathBuf,
    alias: PathBuf,
    target: PathBuf,
    destination: PathBuf,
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
    write(&target.join("fomod/script.cs"), "inert source script, never executed");
    write(&target.join("hidden.txt.mohidden"), "hidden fixture");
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
    let destination = dir.path().join("app data").join("library");
    Full {
        _dir: dir,
        root,
        base,
        alias,
        target,
        destination,
    }
}

fn run(f: &Full, root: &Path, op: &Op) -> Result<MigrationResult> {
    migrate(
        root,
        &f.destination,
        &|_, _| Ok(()),
        &|path| Ok(Library::open(path, true)?.0),
        &BTreeMap::new(),
        DeletedProfiles::Keep,
        op,
    )
}

fn failed(error: Error) -> Box<MigrationResult> {
    match error {
        Error::Mo2MigrationFailed { result, .. } | Error::Mo2MigrationStopped { result, .. } => result,
        other => panic!("not a migration failure: {other}"),
    }
}

#[test]
fn one_action_imports_all_redirected_profiles_as_unchanged_original_references() {
    let f = full();
    let (preview, auto, issues) =
        discover(&f.root, &f.destination, &CancelToken::new(), &BTreeMap::new()).unwrap();
    assert!(auto.len() == 1 && issues.is_empty() && preview.profiles.len() == 2);
    let before = retention_support::files(&f.base.join("mods/Base"));
    let result = run(&f, &f.root, &none()).unwrap();
    assert_eq!(result.state, "complete", "{:?}", result.issues);
    assert_eq!((result.original_profiles, result.referenced.len(), result.downloads), (2, 5, 1));
    let library = result.library.clone().unwrap();
    let profiles = library.profiles().unwrap();
    assert_eq!(profiles.len(), 2);
    let target = std::fs::canonicalize(&f.target).unwrap();
    for profile in &profiles {
        let rows = library.rows(&profile.id).unwrap();
        for row in rows.iter().filter(|r| r.kind != "separator") {
            assert_eq!(row.kind, "external");
            assert!(!Path::new(&row.source).starts_with(library.root()));
            assert_ne!(Path::new(&row.source), f.base.join("overwrite"));
        }
        {
            let row = rows.iter().find(|r| r.name == "Unassigned example").unwrap();
            assert!(!row.enabled);
            assert_eq!(
                (row.version.as_str(), row.nexus_file_id, row.tags.as_str(), row.notes.as_str()),
                ("7", 99, "fixture", "orphan notes")
            );
        }
        if let Some(linked) = rows.iter().find(|r| r.name == "Linked fixture") {
            assert_eq!(std::fs::canonicalize(&linked.source).unwrap(), target);
        }
    }
    assert!(entries_of(&library.root().join("mods")).is_empty() && library.origins().unwrap().is_empty());
    let configuration = &library.configurations().unwrap()[0].configuration;
    let inventory = &configuration["download_inventory"];
    assert_eq!(inventory[0]["metadata"]["fileid"], "99");
    assert!(!inventory.to_string().contains("token"));
    assert_eq!(retention_support::files(&f.base.join("mods/Base")), before);
    assert!(f.target.join("empty/nested").is_dir());

    let again = run(&f, &f.root, &none()).unwrap();
    assert_eq!((again.new_profiles, again.referenced.len()), (0, 5));
    assert_eq!(
        std::fs::read(f.base.join("overwrite/generated.txt")).unwrap(),
        b"highest priority generated output"
    );
}

fn entries_of(path: &Path) -> Vec<PathBuf> {
    retention_support::entries(path)
}

#[test]
fn missing_original_source_is_reported_without_replacement() {
    let f = full();
    run(&f, &f.root, &none()).unwrap();
    std::fs::rename(f.base.join("mods/Base"), f.base.join("Moved Base")).unwrap();
    let result = run(&f, &f.root, &none()).unwrap();
    assert_eq!(result.state, "partial");
    assert!(result.unavailable.iter().any(|n| n == "Base"));
    assert!(!f.base.join("mods/Base").exists());
    assert!(entries_of(&result.library.unwrap().root().join("mods")).is_empty());
}

/// Raises the cancellation error at the named seam, as a UI cancel would.
struct CancelAtSeam(&'static str);

impl Checkpoint for CancelAtSeam {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.0 {
            return Err(Error::cancelled());
        }
        Ok(())
    }
}

#[test]
fn cancelled_failed_metadata_transaction_rolls_back_and_retries() {
    for cancelled in [true, false] {
        let f = full();
        let seam = "mo2_import.before-profile-commit";
        let cancel = CancelToken::new();
        let error = if cancelled {
            run(&f, &f.root, &op(&cancel, &CancelAtSeam(seam))).unwrap_err()
        } else {
            run(&f, &f.root, &op(&cancel, &FailAt(seam))).unwrap_err()
        };
        assert_eq!(error.is_cancelled(), cancelled, "{error}");
        let result = failed(error);
        assert_eq!(result.state, if cancelled { "cancelled" } else { "failed" });
        let library = result.library.unwrap();
        assert!(library.profiles().unwrap().is_empty());
        assert!(entries_of(&library.root().join("mods")).is_empty());
        let retried = run(&f, &f.root, &op(&cancel, &NoCheckpoint)).unwrap();
        assert_eq!(retried.library.unwrap().profiles().unwrap().len(), 2);
    }
}

fn run_with(f: &Full, deleted: DeletedProfiles) -> MigrationResult {
    migrate(&f.root, &f.destination, &|_, _| Ok(()), &|path| Ok(Library::open(path, true)?.0), &BTreeMap::new(), deleted, &none()).unwrap()
}

#[test]
fn deleted_profile_asks_before_import_and_replace_reimports_it() {
    let f = full();
    let library = run(&f, &f.root, &none()).unwrap().library.unwrap();
    let deleted = library.profiles().unwrap().into_iter().find(|p| p.name == "Default").unwrap().id;
    library.delete_profile(&deleted, &none()).unwrap();

    let asked = run_with(&f, DeletedProfiles::Ask);
    assert_eq!((asked.state.as_str(), asked.new_profiles), ("needs_confirmation", 0));
    assert_eq!(asked.retired_profiles, ["Default"]);
    assert!(library.profiles().unwrap().iter().all(|p| p.id != deleted));
    assert_eq!(library.deleted_profiles().unwrap().len(), 1);

    let replaced = run_with(&f, DeletedProfiles::Replace);
    assert_eq!((replaced.state.as_str(), replaced.new_profiles), ("complete", 1));
    assert!(replaced.retired_profiles.is_empty());
    assert!(library.deleted_profiles().unwrap().is_empty());
    let profile = library.profiles().unwrap().into_iter().find(|p| p.id == deleted).unwrap();
    assert!(!library.rows(&profile.id).unwrap().is_empty());
}
