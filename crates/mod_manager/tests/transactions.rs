mod common;
mod library_support;

use mod_manager::error::Error;
use mod_manager::library::{Library, ModChange};
use mod_manager::mo2_inspection::inspect;
use mod_manager::op::{CancelToken, NoCheckpoint, Op};
use mod_manager::transactions::OwnedReview;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use library_support::*;

fn reinstall(o: &Owned, review: &OwnedReview, op: &Op) -> mod_manager::error::Result<String> {
    let package = open_package(&o.replacement);
    let plan = plain_plan(&package);
    o.library
        .reinstall(review, &package, &plan, &Default::default(), op)
}

fn source_of(o: &Owned, profile: &str) -> PathBuf {
    PathBuf::from(&o.library.rows(profile).unwrap()[0].source)
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn uninstall(o: &Owned) -> String {
    o.library
        .uninstall(&o.library.review_owned(&o.mod_id, &none()).unwrap(), &none())
        .unwrap()
}

#[test]
fn reinstall_preserves_all_profile_customization_and_modified_payload() {
    let o = setup_owned();
    let clone = o.library.create_profile("Clone", &o.profile, "", &none()).unwrap().id;
    o.library
        .customize(
            &clone,
            &o.mod_id,
            &ModChange {
                enabled: Some(false),
                group: Some("Custom/Sub".into()),
                tags: Some("favorite".into()),
                notes: Some("keep notes".into()),
            },
        )
        .unwrap();
    let owned = source_of(&o, &o.profile);
    std::fs::write(owned.join("file.txt"), "user edit").unwrap();
    std::fs::write(owned.join("added.ini"), "user data").unwrap();
    let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
    assert_eq!((review.profiles.len(), review.changed.len()), (2, 2));
    let before: Vec<_> = [&o.profile, &clone]
        .iter()
        .map(|p| o.library.rows(p).unwrap().remove(0))
        .collect();
    assert_eq!(reinstall(&o, &review, &none()).unwrap(), o.mod_id);
    assert_eq!(read(owned.join("file.txt")), "replacement");
    assert!(!owned.join("added.ini").exists());
    for (profile, old) in [&o.profile, &clone].into_iter().zip(&before) {
        let current = o.library.rows(profile).unwrap().remove(0);
        assert_eq!(
            (&current.id, current.enabled, &current.group, current.priority),
            (&o.mod_id, old.enabled, &old.group, old.priority)
        );
        assert_eq!(
            (current.tags.as_str(), current.notes.as_str()),
            ("favorite", "keep notes")
        );
    }
    let history = o.library.history().unwrap().remove(0);
    assert_eq!(read(Path::new(&history.path).join("added.ini")), "user data");
    let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
    o.library
        .restore(&history.id, Some(&review), None, &none())
        .unwrap();
    assert_eq!(read(owned.join("file.txt")), "user edit");
    assert_eq!(read(owned.join("added.ini")), "user data");
    assert_eq!(o.library.history().unwrap().len(), 2);
}

#[test]
fn uninstall_restore_profile_references_and_relative_order() {
    let o = setup_owned();
    let clone = o.library.create_profile("Clone", &o.profile, "", &none()).unwrap().id;
    o.library
        .customize(
            &clone,
            &o.mod_id,
            &ModChange {
                enabled: Some(false),
                group: Some("Folder".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let other = install_folder(&o.library, &o.replacement, "Other", &o.profile);
    let operation = uninstall(&o);
    let ids = |profile: &str| -> Vec<String> {
        o.library
            .rows(profile)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect()
    };
    assert_eq!(ids(&o.profile), vec![other.clone()]);
    assert!(ids(&clone).is_empty());
    assert!(!o.library.root().join("mods").join(&o.mod_id).exists());
    assert!(Path::new(&o.library.history().unwrap()[0].path).is_dir());
    assert_eq!(
        o.library.restore(&operation, None, None, &none()).unwrap(),
        o.mod_id
    );
    assert_eq!(ids(&o.profile), vec![o.mod_id.clone(), other]);
    let restored = o.library.rows(&clone).unwrap().remove(0);
    assert!(!restored.enabled && restored.group == "Folder");
    assert!(
        message(o.library.restore(&operation, None, None, &none()))
            .contains("Review the current")
    );
}

#[test]
fn stale_owned_review_refuses_uninstall_without_changing_content() {
    for change in [
        "content",
        "same_size_restored_mtime",
        "add",
        "remove",
        "profile",
        "notes",
    ] {
        let o = setup_owned();
        let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
        let owned = o.library.root().join("mods").join(&o.mod_id);
        let file = owned.join("file.txt");
        match change {
            "content" => std::fs::write(&file, "different content").unwrap(),
            "same_size_restored_mtime" => {
                let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
                std::fs::write(&file, "modified").unwrap();
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&file)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
            }
            "add" => std::fs::write(owned.join("added.txt"), "user data").unwrap(),
            "remove" => std::fs::remove_file(&file).unwrap(),
            "profile" => {
                o.library
                    .create_profile("New reference", &o.profile, "", &none())
                    .unwrap();
            }
            _ => o
                .library
                .customize(
                    &o.profile,
                    &o.mod_id,
                    &ModChange {
                        notes: Some("changed after review".into()),
                        ..Default::default()
                    },
                )
                .unwrap(),
        }
        let before = digest(&owned);
        assert!(
            message(o.library.uninstall(&review, &none())).contains("changed after review"),
            "{change}"
        );
        assert_eq!(digest(&owned), before, "{change}");
        assert_eq!(o.library.rows(&o.profile).unwrap()[0].id, o.mod_id);
        assert_eq!(
            std::fs::read_dir(o.library.root().join(".transactions"))
                .unwrap()
                .count(),
            0
        );
    }
}

#[test]
fn cancelled_reinstall_and_metadata_failure_restore_original() {
    let o = setup_owned();
    let owned = o.library.root().join("mods").join(&o.mod_id);
    let before = digest(&owned);
    let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
    let cancel = CancelToken::new();
    let progress = |_: Option<f64>, _: &str| cancel.cancel();
    let cancelled = Op {
        cancel: &cancel,
        progress: &progress,
        checkpoint: &NoCheckpoint,
    };
    let error = reinstall(&o, &review, &cancelled).unwrap_err();
    assert!(error.is_cancelled(), "{error}");
    assert_eq!(digest(&owned), before);
    execute(
        &o.library,
        "CREATE TRIGGER reject_reinstall BEFORE UPDATE ON mods BEGIN SELECT RAISE(FAIL,'fixture failure'); END",
    );
    let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
    let error = reinstall(&o, &review, &none()).unwrap_err();
    assert!(matches!(error, Error::Database(_)) && error.to_string().contains("fixture failure"));
    assert_eq!(digest(&owned), before);
    assert_eq!(o.library.rows(&o.profile).unwrap()[0].id, o.mod_id);
    assert_eq!(
        std::fs::read_dir(o.library.root().join(".staging"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn imported_sources_and_forged_owned_paths_are_never_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    let before = digest(&source);
    let library = create(dir.path());
    let preview = inspect(&source, &CancelToken::new(), &BTreeMap::new()).unwrap();
    library.import_mo2(&preview, None, false, &none()).unwrap();
    let profile = library.profiles().unwrap().remove(0).id;
    let row = library.rows(&profile).unwrap().remove(1);
    assert!(message(library.review_owned(&row.id, &none())).contains("read-only"));
    let fake = OwnedReview {
        mod_id: row.id.clone(),
        name: row.name.clone(),
        token: "fake".into(),
        profiles: vec![],
        changed: vec![],
        file_count: 0,
        bytes: 0,
    };
    assert!(message(library.uninstall(&fake, &none())).contains("read-only"));
    execute(
        &library,
        &format!("UPDATE mods SET kind='owned' WHERE id='{}'", row.id),
    );
    assert!(message(library.review_owned(&row.id, &none())).contains("path does not match"));
    assert_eq!(digest(&source), before);
}

#[test]
fn uncertain_post_commit_error_preserves_committed_payload() {
    let o = setup_owned();
    let package = open_package(&o.replacement);
    let plan = plain_plan(&package);
    let failing = FailAt("transactions.committed");
    let error = with_checkpoint(&failing, |op| {
        o.library.install(
            &package,
            &plan,
            "Committed",
            &o.profile,
            &Default::default(),
            op,
        )
    })
    .unwrap_err();
    assert!(matches!(error, Error::Committed(_)), "{error}");
    assert!(error.to_string().contains("change committed"));
    let (reopened, report) = Library::open(o.library.root(), false).unwrap();
    assert!(!report.is_empty());
    let rows = reopened.rows(&o.profile).unwrap();
    assert_eq!(rows.len(), 2);
    let row = rows.iter().find(|r| r.name == "Committed").unwrap();
    assert_eq!(read(Path::new(&row.source).join("file.txt")), "replacement");
}

#[test]
fn cancellation_immediately_before_commit_rolls_back() {
    for operation in ["reinstall", "uninstall"] {
        let o = setup_owned();
        let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
        let cancel = CancelToken::new();
        let checkpoint = CancelAt("transactions.before-commit", &cancel);
        let op = op(&cancel, &checkpoint);
        let error = if operation == "uninstall" {
            o.library.uninstall(&review, &op).unwrap_err()
        } else {
            reinstall(&o, &review, &op).unwrap_err()
        };
        assert!(error.is_cancelled(), "{operation}: {error}");
        assert_eq!(o.library.rows(&o.profile).unwrap()[0].id, o.mod_id);
        assert_eq!(
            read(o.library.root().join("mods").join(&o.mod_id).join("file.txt")),
            "original"
        );
    }
}

#[cfg(windows)]
#[test]
fn restore_rejects_reparse_payload_without_following_it() {
    let o = setup_owned();
    let operation = uninstall(&o);
    let payload = PathBuf::from(&o.library.history().unwrap()[0].path);
    let preserved = payload.with_file_name("preserved-payload");
    std::fs::rename(&payload, &preserved).unwrap();
    junction(&payload, &preserved);
    assert!(message(o.library.restore(&operation, None, None, &none())).contains("reparse"));
    assert!(o.library.rows(&o.profile).unwrap().is_empty());
    assert_eq!(read(preserved.join("file.txt")), "original");
}

#[test]
fn changed_backup_after_restore_review_is_preserved_and_refused() {
    let o = setup_owned();
    let operation = uninstall(&o);
    let (entry, review) = o.library.review_restore(&operation, &none()).unwrap();
    let file = Path::new(&entry.path).join("file.txt");
    std::fs::write(&file, "modified backup").unwrap();
    let error = message(o.library.restore(
        &operation,
        review.as_ref(),
        Some(&entry.backup_token),
        &none(),
    ));
    assert!(error.contains("backup changed after review"), "{error}");
    assert!(o.library.rows(&o.profile).unwrap().is_empty());
    assert_eq!(read(file), "modified backup");
}

#[test]
fn restore_preserves_empty_directories_and_empty_owned_mods() {
    let o = setup_owned();
    let owned = o.library.root().join("mods").join(&o.mod_id);
    std::fs::remove_file(owned.join("file.txt")).unwrap();
    std::fs::create_dir_all(owned.join("user-empty/nested")).unwrap();
    let operation = uninstall(&o);
    let (entry, review) = o.library.review_restore(&operation, &none()).unwrap();
    o.library
        .restore(&operation, review.as_ref(), Some(&entry.backup_token), &none())
        .unwrap();
    assert!(owned.join("user-empty/nested").is_dir());
    assert_eq!(o.library.rows(&o.profile).unwrap()[0].id, o.mod_id);
}

#[test]
fn restore_detects_same_size_and_timestamp_change_during_copy() {
    let o = setup_owned();
    let operation = uninstall(&o);
    let (entry, review) = o.library.review_restore(&operation, &none()).unwrap();
    let file = Path::new(&entry.path).join("file.txt");
    let alter = At("transactions.journal", || {
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::fs::write(&file, "modified").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    });
    let cancel = CancelToken::new();
    let error = message(o.library.restore(
        &operation,
        review.as_ref(),
        Some(&entry.backup_token),
        &op(&cancel, &alter),
    ));
    assert!(error.contains("changed while copying"), "{error}");
    assert!(o.library.rows(&o.profile).unwrap().is_empty());
    assert_eq!(read(file), "modified");
}

#[test]
fn changed_content_after_move_rolls_back_without_losing_edits() {
    for operation in ["uninstall", "reinstall"] {
        let o = setup_owned();
        let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
        let history = o.library.root().join(".history");
        let edit = At("transactions.old-moved", || {
            let directory = std::fs::read_dir(&history)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            std::fs::write(
                directory.join("payload/file.txt"),
                "edit made during transaction",
            )
            .unwrap();
        });
        let cancel = CancelToken::new();
        let op = op(&cancel, &edit);
        let error = if operation == "uninstall" {
            o.library.uninstall(&review, &op).unwrap_err()
        } else {
            reinstall(&o, &review, &op).unwrap_err()
        };
        assert!(
            error.to_string().contains("changed during"),
            "{operation}: {error}"
        );
        assert_eq!(o.library.rows(&o.profile).unwrap()[0].id, o.mod_id);
        assert_eq!(
            read(o.library.root().join("mods").join(&o.mod_id).join("file.txt")),
            "edit made during transaction"
        );
    }
}

#[test]
fn malformed_or_escaping_journal_leaves_user_data_untouched() {
    for change in ["mod_id", "library", "kind", "identity", "oversized"] {
        let o = setup_owned();
        let mut record = serde_json::json!({"format": 1, "library": o.library.id(), "id": "a".repeat(32),
            "mod_id": o.mod_id, "kind": "reinstall", "old_present": true});
        match change {
            "mod_id" => record["mod_id"] = "../../outside".into(),
            "library" | "kind" => record[change] = "foreign".into(),
            "identity" => record["id"] = "b".repeat(32).into(),
            _ => (),
        }
        let journal = o
            .library
            .root()
            .join(".transactions")
            .join(format!("{}.json", "a".repeat(32)));
        let text = if change == "oversized" {
            " ".repeat(5000)
        } else {
            record.to_string()
        };
        std::fs::write(journal, text).unwrap();
        let before = digest(&o.library.root().join("mods"));
        assert!(Library::open(o.library.root(), false).is_err(), "{change}");
        assert_eq!(digest(&o.library.root().join("mods")), before, "{change}");
        assert_eq!(o.library.rows(&o.profile).unwrap()[0].id, o.mod_id);
    }
}

fn imported_library() -> (tempfile::TempDir, Library, String) {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    let library = create(dir.path());
    let preview = inspect(&source, &CancelToken::new(), &BTreeMap::new()).unwrap();
    library.import_mo2(&preview, None, false, &none()).unwrap();
    let profile = library.profiles().unwrap().remove(0).id;
    (dir, library, profile)
}

#[test]
fn empty_mod_is_inserted_after_its_anchor_and_survives_reopen() {
    let (_dir, library, profile) = imported_library();
    let before = library.rows(&profile).unwrap();
    let anchor = &before[0];
    let identifier = library
        .empty_mod(&profile, "My empty mod", &anchor.id, &none())
        .unwrap();
    let (reopened, _) = Library::open(library.root(), false).unwrap();
    let rows = reopened.rows(&profile).unwrap();
    let created = rows.iter().find(|r| r.id == identifier).unwrap();
    assert!(rows[1] == *created && created.group == anchor.group && created.enabled);
    assert!(created.kind == "owned" && Path::new(&created.source).is_dir());
    assert_eq!(std::fs::read_dir(&created.source).unwrap().count(), 0);
    for (name, after) in [("my EMPTY mod", ""), ("Stale insertion", "missing-id")] {
        assert!(library.empty_mod(&profile, name, after, &none()).is_err());
    }
    assert_eq!(reopened.rows(&profile).unwrap(), rows);
    assert_eq!(
        std::fs::read_dir(library.root().join("mods")).unwrap().count(),
        1
    );
}

#[test]
fn empty_mod_failure_restores_folder_and_profile() {
    for seam in [
        "transactions.prepared",
        "transactions.placed",
        "transactions.before-commit",
    ] {
        let (_dir, library, profile) = imported_library();
        let before = library.rows(&profile).unwrap();
        let failing = FailAt(seam);
        let error = with_checkpoint(&failing, |op| {
            library.empty_mod(&profile, "Never published", &before[0].id, op)
        })
        .unwrap_err();
        assert!(error.to_string().contains("fixture failure"), "{seam}: {error}");
        let (reopened, _) = Library::open(library.root(), false).unwrap();
        assert_eq!(reopened.rows(&profile).unwrap(), before, "{seam}");
        assert_eq!(
            std::fs::read_dir(library.root().join("mods")).unwrap().count(),
            0
        );
    }
}

/// Terminates a disposable worker process at a transaction seam.
struct ExitAt(String);

impl mod_manager::op::Checkpoint for ExitAt {
    fn hit(&self, name: &str) -> mod_manager::error::Result<()> {
        if name == self.0 {
            std::process::exit(91);
        }
        Ok(())
    }
}

/// Re-spawned by `actual_process_termination_recovers_owned_transactions`; `TRANSACTION_CRASH` holds
/// the request.
#[test]
#[ignore = "worker for the process-termination test"]
fn transaction_crash_worker() {
    let Ok(request) = std::env::var("TRANSACTION_CRASH") else {
        return;
    };
    let args: serde_json::Value = serde_json::from_str(&request).unwrap();
    let text = |key: &str| args[key].as_str().unwrap().to_string();
    let (library, _) = Library::open(text("library"), false).unwrap();
    let exit = ExitAt(format!("transactions.{}", text("checkpoint")));
    let cancel = CancelToken::new();
    let op = op(&cancel, &exit);
    match text("operation").as_str() {
        "migrate" => {
            let review = library.review_migration(&[text("mod_id")], &none()).unwrap();
            library.migrate(&review, &op).unwrap();
        }
        "uninstall" => {
            let review = library.review_owned(&text("mod_id"), &none()).unwrap();
            library.uninstall(&review, &op).unwrap();
        }
        "restore" => {
            library.restore(&text("history"), None, None, &op).unwrap();
        }
        operation => {
            let package = open_package(Path::new(&text("package")));
            let plan = plain_plan(&package);
            if operation == "reinstall" {
                let review = library.review_owned(&text("mod_id"), &none()).unwrap();
                library
                    .reinstall(&review, &package, &plan, &Default::default(), &op)
                    .unwrap();
            } else {
                library
                    .install(
                        &package,
                        &plan,
                        "Fixture",
                        &text("profile"),
                        &Default::default(),
                        &op,
                    )
                    .unwrap();
            }
        }
    }
}

#[test]
#[ignore = "spawns the test binary and terminates it; run with --ignored"]
fn actual_process_termination_recovers_owned_transactions() {
    let matrix: Vec<(&str, &str)> = [
        (
            "install",
            vec!["journal", "prepared", "placed", "before-commit", "committed"],
        ),
        (
            "reinstall",
            vec![
                "journal",
                "prepared",
                "old-moved",
                "placed",
                "before-commit",
                "committed",
            ],
        ),
        (
            "uninstall",
            vec!["journal", "old-moved", "before-commit", "committed"],
        ),
        (
            "restore",
            vec!["journal", "prepared", "placed", "before-commit", "committed"],
        ),
    ]
    .into_iter()
    .flat_map(|(operation, stages)| stages.into_iter().map(move |stage| (operation, stage)))
    .collect();
    for (operation, checkpoint) in matrix {
        let o = setup_owned();
        let mut history = String::new();
        if operation == "install" {
            uninstall(&o);
        } else if operation == "restore" {
            history = uninstall(&o);
        }
        let request = serde_json::json!({"library": o.library.root(), "operation": operation,
            "checkpoint": checkpoint, "profile": o.profile, "mod_id": o.mod_id,
            "package": o.replacement, "history": history});
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "transaction_crash_worker", "--test-threads=1"])
            .env("TRANSACTION_CRASH", request.to_string())
            .output()
            .unwrap();
        assert_eq!(
            status.status.code(),
            Some(91),
            "{operation}/{checkpoint}: {}",
            String::from_utf8_lossy(&status.stdout)
        );
        let (reopened, report) = Library::open(o.library.root(), false).unwrap();
        assert!(!report.is_empty(), "{operation}/{checkpoint}");
        assert!(
            std::fs::read_dir(reopened.root().join(".transactions"))
                .unwrap()
                .next()
                .is_none()
        );
        assert!(
            std::fs::read_dir(reopened.root().join(".staging"))
                .unwrap()
                .next()
                .is_none()
        );
        let rows = reopened.rows(&o.profile).unwrap();
        let committed = checkpoint == "committed";
        match operation {
            "install" => {
                assert_eq!(rows.len(), usize::from(committed));
                if committed {
                    assert_eq!(
                        read(Path::new(&rows[0].source).join("file.txt")),
                        "replacement"
                    );
                }
            }
            "reinstall" => {
                assert!(rows.len() == 1 && rows[0].id == o.mod_id);
                let expected = if committed { "replacement" } else { "original" };
                assert_eq!(read(Path::new(&rows[0].source).join("file.txt")), expected);
            }
            "uninstall" => {
                assert_eq!(rows.len(), usize::from(!committed));
                if let Some(row) = rows.first() {
                    assert_eq!(read(Path::new(&row.source).join("file.txt")), "original");
                }
            }
            _ => {
                assert_eq!(rows.len(), usize::from(committed));
                if committed {
                    assert_eq!(rows[0].id, o.mod_id);
                    assert_eq!(read(Path::new(&rows[0].source).join("file.txt")), "original");
                }
            }
        }
        assert!(
            Library::open(o.library.root(), false)
                .unwrap()
                .1
                .is_empty(),
            "{operation}/{checkpoint}"
        );
    }
}
