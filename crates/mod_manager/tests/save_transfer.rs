mod common;
mod library_support;
mod retention_support;

use mod_manager::error::Error;
use mod_manager::library::Library;
use mod_manager::op::{CancelToken, NoCheckpoint};
use mod_manager::save_backups;
use mod_manager::save_transfer::{apply, review};
use mod_manager::saves;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use library_support::*;
use retention_support::*;

fn contents(path: &Path) -> BTreeMap<String, Vec<u8>> {
    files(path)
}

fn target_saves(s: &Saves, profile: &str) -> PathBuf {
    s.library
        .root()
        .join("runtime/profiles")
        .join(profile)
        .join("saves")
}

fn review_copy(s: &Saves, target: &str) -> mod_manager::save_transfer::Plan {
    review(
        &s.library,
        &inventory(&s.library, &s.profile),
        &s.path.to_string_lossy(),
        target,
        &CancelToken::new(),
    )
    .unwrap()
}

fn backup(s: &Saves) -> PathBuf {
    apply(&s.library, &review_copy(s, ""), &none()).unwrap()
}

fn failure(result: mod_manager::error::Result<PathBuf>) -> Error {
    result.unwrap_err()
}

#[test]
fn review_copy_pair_backup_repeat_and_reopen_preserve_sources() {
    let s = saves_fixture();
    let original = contents(s.path.parent().unwrap());
    let plan = review_copy(&s, &s.other);
    assert!(!target_saves(&s, &s.other).exists());
    let destination = apply(&s.library, &plan, &none()).unwrap();
    assert_eq!(contents(&destination), original);
    let error = failure(apply(&s.library, &plan, &none()));
    assert!(error.to_string().contains("already exists"), "{error}");
    let bundle = backup(&s);
    assert!(bundle.join("receipt.json").is_file());
    for (name, data) in &original {
        assert_eq!(&std::fs::read(bundle.join(name)).unwrap(), data);
    }
    assert_eq!(contents(s.path.parent().unwrap()), original);
    let (reopened, _) = Library::open(s.library.root(), false).unwrap();
    assert_eq!(inventory(&reopened, &s.other).files.len(), 1);
}

#[test]
fn failed_or_cancelled_staging_never_places_destination() {
    for fault in [
        "stale-save",
        "stale-companion",
        "collision",
        "foreign-source",
        "wrong-game",
        "cancelled",
    ] {
        let s = saves_fixture();
        let mut plan = review_copy(&s, &s.other);
        let destination = target_saves(&s, &s.other);
        let cancel = CancelToken::new();
        match fault {
            "stale-save" => std::fs::write(&s.path, b"changed after review").unwrap(),
            "stale-companion" => {
                std::fs::write(s.path.with_extension("f4se"), b"changed after review").unwrap()
            }
            "collision" => {
                std::fs::create_dir_all(&destination).unwrap();
                std::fs::write(destination.join("FIXTURE.F4SE"), b"existing companion").unwrap();
            }
            "foreign-source" => {
                plan.files[0].source = s
                    .path
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("Fixture.fos")
                    .to_string_lossy()
                    .into_owned()
            }
            "wrong-game" => plan.game = "skyrimse".into(),
            _ => {}
        }
        let stop = CancelAt(if fault == "cancelled" { "save_transfer.staged" } else { "never" }, &cancel);
        let error = failure(apply(&s.library, &plan, &op(&cancel, &stop)));
        assert_eq!(error.is_cancelled(), fault == "cancelled", "{fault}: {error}");
        assert!(
            !destination.exists()
                || entries(&destination)
                    .iter()
                    .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    == ["FIXTURE.F4SE"],
            "{fault}"
        );
        assert!(entries(&s.library.root().join(".staging")).is_empty(), "{fault}");
    }
}

#[test]
fn interrupted_first_placement_completes_pair_on_reopen() {
    let s = saves_fixture();
    let original = std::fs::read(&s.path).unwrap();
    let plan = review_copy(&s, &s.other);
    let error = with_checkpoint(&FailAt("save_transfer.placed"), |op| {
        failure(apply(&s.library, &plan, op))
    });
    assert!(error.to_string().contains("Reopen"), "{error}");
    let (restored, report) = Library::open(s.library.root(), false).unwrap();
    assert!(messages(&report).iter().any(|line| line.contains("owned save")));
    assert!(!inventory(&restored, &s.other).files[0].companion.is_empty());
    assert_eq!(std::fs::read(&s.path).unwrap(), original);
    assert!(entries(&s.library.root().join(".save-transfers")).is_empty());
}

#[test]
fn changed_partial_destination_stops_recovery_without_erasing_it() {
    let s = saves_fixture();
    let plan = review_copy(&s, &s.other);
    let error = with_checkpoint(&FailAt("save_transfer.placed"), |op| {
        failure(apply(&s.library, &plan, op))
    });
    assert!(error.to_string().contains("Reopen"), "{error}");
    let placed = target_saves(&s, &s.other).join("Fixture.fos");
    std::fs::write(&placed, b"user changed partial destination").unwrap();
    let error = Library::open(s.library.root(), false).err().unwrap();
    assert!(error.to_string().contains("occupied or changed"), "{error}");
    assert_eq!(std::fs::read(&placed).unwrap(), b"user changed partial destination");
    assert!(!entries(&s.library.root().join(".save-transfers")).is_empty());
}

fn bundle_fixture() -> (Saves, PathBuf) {
    let s = saves_fixture();
    let bundle = backup(&s);
    (s, bundle)
}

#[test]
fn receipt_inventory_restore_pair_repeat_and_deleted_source_profile() {
    let (s, bundle) = bundle_fixture();
    let name = bundle.file_name().unwrap().to_string_lossy().into_owned();
    let original = contents(&bundle);
    let records = save_backups::inventory(&s.library, &s.profile, &none()).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].names, ["Fixture.fos", "Fixture.f4se"]);
    let plan = save_backups::review(&s.library, &s.profile, &name, &s.other, &CancelToken::new()).unwrap();
    s.library.delete_profile(&s.profile, &none()).unwrap();
    let destination = apply(&s.library, &plan, &none()).unwrap();
    assert_eq!(
        std::fs::read(destination.join("Fixture.fos")).unwrap(),
        std::fs::read(&s.path).unwrap()
    );
    assert_eq!(
        std::fs::read(destination.join("Fixture.f4se")).unwrap(),
        b"generated extender companion"
    );
    let error = failure(apply(&s.library, &plan, &none()));
    assert!(error.to_string().contains("already exists"), "{error}");
    assert_eq!(contents(&bundle), original);
}

#[test]
fn stale_cancelled_or_failed_restore_preserves_backup_and_destinations() {
    for fault in [
        "save",
        "companion",
        "receipt",
        "unexpected",
        "wrong-source",
        "cancelled",
        "collision",
    ] {
        let (s, bundle) = bundle_fixture();
        let name = bundle.file_name().unwrap().to_string_lossy().into_owned();
        let mut plan = save_backups::review(&s.library, &s.profile, &name, &s.other, &CancelToken::new()).unwrap();
        let destination = target_saves(&s, &s.other);
        match fault {
            "save" => std::fs::write(bundle.join("Fixture.fos"), b"edited backup bytes").unwrap(),
            "companion" => std::fs::write(bundle.join("Fixture.f4se"), b"edited backup bytes").unwrap(),
            "receipt" => {
                let text = std::fs::read_to_string(bundle.join("receipt.json")).unwrap();
                std::fs::write(bundle.join("receipt.json"), format!("{text} ")).unwrap();
            }
            "unexpected" => std::fs::write(bundle.join("unexpected.txt"), "must retain this file too").unwrap(),
            "wrong-source" => {
                plan.files[0].source = bundle.parent().unwrap().join("foreign.fos").to_string_lossy().into_owned()
            }
            "collision" => {
                std::fs::create_dir_all(&destination).unwrap();
                std::fs::write(destination.join("FIXTURE.F4SE"), b"existing user companion").unwrap();
            }
            _ => {}
        }
        let snapshot = contents(&bundle);
        let cancel = CancelToken::new();
        let stop = CancelAt(if fault == "cancelled" { "save_transfer.staged" } else { "never" }, &cancel);
        let error = failure(apply(&s.library, &plan, &op(&cancel, &stop)));
        assert_eq!(error.is_cancelled(), fault == "cancelled", "{fault}: {error}");
        assert_eq!(contents(&bundle), snapshot, "{fault}");
        assert!(
            !destination.exists()
                || entries(&destination)
                    .iter()
                    .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    == ["FIXTURE.F4SE"],
            "{fault}"
        );
        assert!(entries(&s.library.root().join(".staging")).is_empty(), "{fault}");
    }
}

#[test]
fn invalid_bundle_inventory_is_bounded_and_fails_explicitly() {
    for fault in ["oversized", "bad-json", "bad-companion", "missing", "bad-id"] {
        let (s, bundle) = bundle_fixture();
        let receipt = bundle.join("receipt.json");
        match fault {
            "oversized" => std::fs::write(&receipt, vec![b'x'; 65537]).unwrap(),
            "bad-json" => std::fs::write(&receipt, b"[]").unwrap(),
            "bad-companion" => {
                let mut record: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
                record["files"][1]["name"] = "Foreign.f4se".into();
                std::fs::write(&receipt, record.to_string()).unwrap();
            }
            "missing" => std::fs::remove_file(bundle.join("Fixture.f4se")).unwrap(),
            _ => std::fs::rename(&bundle, bundle.with_file_name("foreign")).unwrap(),
        }
        assert!(
            save_backups::inventory(&s.library, &s.profile, &none()).is_err(),
            "{fault}"
        );
    }
}

struct Source {
    s: Saves,
    folder: PathBuf,
    path: PathBuf,
}

fn source_fixture() -> Source {
    let s = saves_fixture();
    let folder = s.dir.path().join("source global saves fixture");
    std::fs::create_dir(&folder).unwrap();
    let path = folder.join("Source.fos");
    save_fixture(&path);
    std::fs::write(path.with_extension("f4se"), b"generated source companion").unwrap();
    std::fs::write(folder.join("ignored.txt"), "read-only ordinary unrelated fixture").unwrap();
    Source { s, folder, path }
}

fn external(source: &Source) -> saves::Index {
    let root = saves::external_root(&source.folder).unwrap();
    saves::inventory(&source.s.profile, "fallout4", &root, true, &none()).unwrap()
}

#[test]
fn explicit_inventory_copy_current_profile_backup_restore_and_repeat() {
    let source = source_fixture();
    let s = &source.s;
    let original = contents(&source.folder);
    let index = external(&source);
    assert!(index.external && index.files.len() == 1 && index.root == source.folder.to_string_lossy());
    let cancel = CancelToken::new();
    let path = source.path.to_string_lossy().into_owned();
    let plan = review(&s.library, &index, &path, &s.profile, &cancel).unwrap();
    let destination = apply(&s.library, &plan, &none()).unwrap();
    assert_eq!(std::fs::read(destination.join("Source.fos")).unwrap(), original["Source.fos"]);
    assert_eq!(std::fs::read(destination.join("Source.f4se")).unwrap(), original["Source.f4se"]);
    assert_eq!(inventory(&s.library, &s.profile).files.len(), 2);
    let error = failure(apply(&s.library, &plan, &none()));
    assert!(error.to_string().contains("already exists"), "{error}");
    let bundle = apply(&s.library, &review(&s.library, &index, &path, "", &cancel).unwrap(), &none()).unwrap();
    let name = bundle.file_name().unwrap().to_string_lossy().into_owned();
    let restore = save_backups::review(&s.library, &s.profile, &name, &s.other, &cancel).unwrap();
    let restored = apply(&s.library, &restore, &none()).unwrap();
    assert_eq!(std::fs::read(restored.join("Source.fos")).unwrap(), original["Source.fos"]);
    assert_eq!(contents(&source.folder), original);
}

#[test]
fn source_stale_cancelled_or_failed_copy_places_no_files_and_keeps_sources() {
    for fault in [
        "save",
        "companion",
        "missing-companion",
        "identity",
        "new-companion",
        "foreign-file",
        "wrong-game",
        "cancelled",
        "staging-cancel",
    ] {
        let source = source_fixture();
        let s = &source.s;
        let companion = source.path.with_extension("f4se");
        if fault == "new-companion" {
            std::fs::remove_file(&companion).unwrap();
        }
        let index = external(&source);
        let mut plan = review(
            &s.library,
            &index,
            &source.path.to_string_lossy(),
            &s.other,
            &CancelToken::new(),
        )
        .unwrap();
        let cancel = CancelToken::new();
        match fault {
            "save" => std::fs::write(&source.path, b"changed after review").unwrap(),
            "companion" | "new-companion" => std::fs::write(&companion, b"changed after review").unwrap(),
            "missing-companion" => std::fs::remove_file(&companion).unwrap(),
            "identity" => {
                std::fs::rename(&source.folder, s.dir.path().join("retained original source")).unwrap();
                std::fs::create_dir(&source.folder).unwrap();
                save_fixture(&source.path);
            }
            "foreign-file" => {
                plan.files[0].source = source
                    .folder
                    .parent()
                    .unwrap()
                    .join("Source.fos")
                    .to_string_lossy()
                    .into_owned()
            }
            "wrong-game" => plan.game = "skyrimse".into(),
            "cancelled" => cancel.cancel(),
            _ => {}
        }
        let before = contents(&source.folder);
        let stop = CancelAt(if fault == "staging-cancel" { "save_transfer.staged" } else { "never" }, &cancel);
        let error = failure(apply(&s.library, &plan, &op(&cancel, &stop)));
        assert_eq!(error.is_cancelled(), fault.contains("cancel"), "{fault}: {error}");
        assert_eq!(contents(&source.folder), before, "{fault}");
        assert!(!target_saves(s, &s.other).exists(), "{fault}");
        assert!(entries(&s.library.root().join(".staging")).is_empty(), "{fault}");
    }
}

#[test]
fn interrupted_source_pair_copy_recovers_from_owned_stage_without_rereading_source() {
    let source = source_fixture();
    let s = &source.s;
    let index = external(&source);
    let plan = review(
        &s.library,
        &index,
        &source.path.to_string_lossy(),
        &s.other,
        &CancelToken::new(),
    )
    .unwrap();
    let original = std::fs::read(&source.path).unwrap();
    let error = with_checkpoint(&FailAt("save_transfer.placed"), |op| {
        failure(apply(&s.library, &plan, op))
    });
    assert!(error.to_string().contains("Reopen"), "{error}");
    std::fs::write(&source.path, b"source edited independently after interrupted copy").unwrap();
    let (recovered, _) = Library::open(s.library.root(), false).unwrap();
    assert!(!inventory(&recovered, &s.other).files[0].companion.is_empty());
    assert_eq!(
        std::fs::read(target_saves(s, &s.other).join("Source.fos")).unwrap(),
        original
    );
    assert_eq!(
        std::fs::read(&source.path).unwrap(),
        b"source edited independently after interrupted copy"
    );
}

#[cfg(windows)]
#[test]
fn source_inventory_rejects_links_missing_roots_and_cancel() {
    let source = source_fixture();
    let linked = source.s.dir.path().join("linked save folder");
    junction(&linked, &source.folder);
    let error = saves::external_root(&linked).unwrap_err();
    assert!(error.to_string().contains("Links"), "{error}");
    std::fs::remove_dir(&linked).unwrap();
    let error = saves::external_root(&source.s.dir.path().join("missing")).unwrap_err();
    assert!(error.to_string().contains("folder"), "{error}");
    let cancel = CancelToken::new();
    cancel.cancel();
    let root = saves::external_root(&source.folder).unwrap();
    let error = saves::inventory(&source.s.profile, "fallout4", &root, true, &op(&cancel, &NoCheckpoint))
        .unwrap_err();
    assert!(error.is_cancelled());
}
