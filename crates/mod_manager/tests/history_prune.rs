mod common;
mod library_support;
mod retention_support;

use mod_manager::db::records;
use mod_manager::error::Error;
use mod_manager::history_prune as prune;
use mod_manager::library::Library;
use mod_manager::op::CancelToken;
use mod_manager::{encoding, package, transactions};
use serde_json::{Value, json};
use std::path::Path;
use library_support::*;
use retention_support::*;

#[test]
fn removes_one_reviewed_backup_keeps_installed_and_quarantine_content() {
    let (o, entry) = history_fixture();
    let parent = Path::new(&entry.path).parent().unwrap().to_path_buf();
    std::fs::create_dir_all(parent.join("uncommitted-new")).unwrap();
    std::fs::write(parent.join("uncommitted-new/keep.txt"), "keep").unwrap();
    let plan = prune::review(&o.library, &entry.id, &none()).unwrap();
    assert_eq!((plan.files, plan.bytes), (1, 8));
    assert_eq!(prune::remove(&o.library, &plan, &none()).unwrap(), entry.id);
    assert!(!Path::new(&entry.path).exists() && o.library.history().unwrap().is_empty());
    let installed = o.library.root().join("mods").join(&o.mod_id).join("file.txt");
    assert_eq!(std::fs::read_to_string(installed).unwrap(), "replacement");
    assert_eq!(
        std::fs::read_to_string(parent.join("uncommitted-new/keep.txt")).unwrap(),
        "keep"
    );
    assert_eq!(o.library.rows(&o.profile).unwrap()[0].id, o.mod_id);
    assert!(entries(&o.library.root().join(".history-prune")).is_empty());
    let error = prune::remove(&o.library, &plan, &none()).unwrap_err();
    assert!(error.to_string().contains("no longer"), "{error}");
}

#[test]
fn changed_review_preserves_every_backup() {
    for change in ["contents", "added", "empty-directory", "metadata"] {
        let (o, entry) = history_fixture();
        let plan = prune::review(&o.library, &entry.id, &none()).unwrap();
        let path = Path::new(&entry.path);
        match change {
            "contents" => std::fs::write(path.join("file.txt"), "modified").unwrap(),
            "added" => std::fs::write(path.join("new.txt"), "new").unwrap(),
            "empty-directory" => std::fs::create_dir(path.join("new empty")).unwrap(),
            _ => execute(
                &o.library,
                &format!("UPDATE operations SET created='changed' WHERE id='{}'", entry.id),
            ),
        }
        let error = prune::remove(&o.library, &plan, &none()).unwrap_err();
        assert!(error.to_string().contains("changed after review"), "{change}: {error}");
        assert!(path.is_dir() && o.library.history().unwrap().len() == 1);
        assert!(o.library.root().join("mods").join(&o.mod_id).is_dir());
    }
}

#[test]
fn precommit_cancel_and_failures_restore_complete_backup() {
    for checkpoint in ["receipt", "moved", "metadata"] {
        for cancel_instead in [true, false] {
            let (o, entry) = history_fixture();
            let plan = prune::review(&o.library, &entry.id, &none()).unwrap();
            let name: &'static str = format!("history_prune.{checkpoint}").leak();
            let cancel = CancelToken::new();
            let error = if cancel_instead {
                let stop = CancelAt(name, &cancel);
                prune::remove(&o.library, &plan, &op(&cancel, &stop)).unwrap_err()
            } else {
                prune::remove(&o.library, &plan, &op(&cancel, &FailAt(name))).unwrap_err()
            };
            assert!(
                if cancel_instead {
                    matches!(error, Error::Cancelled(_))
                } else {
                    matches!(error, Error::Io(_))
                },
                "{checkpoint}: {error}"
            );
            let payload = Path::new(&entry.path);
            assert_eq!(std::fs::read_to_string(payload.join("file.txt")).unwrap(), "original");
            assert!(payload.join("empty/nested").is_dir());
            assert_eq!(o.library.history().unwrap().len(), 1);
            assert!(entries(&o.library.root().join(".history-prune")).is_empty());
        }
    }
}

fn interrupted(checkpoint: &'static str) -> (Owned, transactions::HistoryEntry) {
    let (o, entry) = history_fixture();
    let plan = prune::review(&o.library, &entry.id, &none()).unwrap();
    let error = with_checkpoint(&FailAt(checkpoint), |op| {
        prune::remove(&o.library, &plan, op).unwrap_err()
    });
    assert!(matches!(error, Error::Committed(_)), "{error}");
    assert!(error.to_string().contains("deletion committed"), "{error}");
    (o, entry)
}

#[test]
fn committed_interruption_finishes_on_reopen() {
    for checkpoint in ["history_prune.committed", "history_prune.file-removed"] {
        let (o, _) = interrupted(checkpoint);
        assert!(o.library.history().unwrap().is_empty());
        let base = o.library.root().join(".history-prune");
        assert!(entries(&base).iter().any(|p| p.extension().is_some_and(|e| e == "json")));
        let report = reopen_report(&o.library);
        assert!(
            report.last().unwrap().contains("Finished a committed deletion"),
            "{report:?}"
        );
        assert!(entries(&base).is_empty());
        let installed = o.library.root().join("mods").join(&o.mod_id).join("file.txt");
        assert_eq!(std::fs::read_to_string(installed).unwrap(), "replacement");
    }
}

#[test]
fn pending_cleanup_preserves_changed_or_unexpected_content() {
    for change in ["changed", "added", "directory", "receipt"] {
        let (o, entry) = interrupted("history_prune.committed");
        let payload = o
            .library
            .root()
            .join(".history-prune")
            .join(&entry.id)
            .join("payload");
        match change {
            "changed" => std::fs::write(payload.join("file.txt"), "changed").unwrap(),
            "added" => std::fs::write(payload.join("added.txt"), "preserve").unwrap(),
            "directory" => std::fs::create_dir(payload.join("unexpected")).unwrap(),
            _ => {
                let receipt = payload.parent().unwrap().with_extension("json");
                let text = std::fs::read_to_string(&receipt).unwrap();
                std::fs::write(&receipt, text.replace("\"version\": 1", "\"version\": 999")).unwrap();
            }
        }
        assert!(Library::open(o.library.root(), false).is_err(), "{change}");
        assert!(payload.is_dir() && payload.join("file.txt").is_file());
        assert!(o.library.root().join("mods").join(&o.mod_id).is_dir());
    }
}

fn journal(o: &Owned, entry: &transactions::HistoryEntry) -> (std::path::PathBuf, Value) {
    let operation = o
        .library
        .db(|db| {
            Ok(records(
                db.conn(),
                "SELECT * FROM operations WHERE id=?",
                [entry.id.as_str()],
            )?
            .remove(0))
        })
        .unwrap();
    let manifest = transactions::manifest(Path::new(&entry.path), &none()).unwrap();
    let directories: Vec<String> = package::directory(Path::new(&entry.path), &CancelToken::new())
        .unwrap()
        .directories
        .into_iter()
        .collect();
    let token = encoding::digest(&json!([operation, manifest, directories]), true, false);
    let record = json!({"version":1,"library":o.library.id(),"operation":operation,
        "manifest":manifest,"directories":directories,"token":token});
    let path = o
        .library
        .root()
        .join(".history-prune")
        .join(format!("{}.json", entry.id));
    (path, record)
}

#[test]
fn reopen_uncommitted_receipt_restores_intact_backup() {
    for moved in [false, true] {
        let (o, entry) = history_fixture();
        let (path, record) = journal(&o, &entry);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, encoding::encode(&record, true, true)).unwrap();
        if moved {
            let trash = path.parent().unwrap().join(&entry.id).join("payload");
            std::fs::create_dir_all(trash.parent().unwrap()).unwrap();
            std::fs::rename(&entry.path, trash).unwrap();
        }
        let report = reopen_report(&o.library);
        assert!(
            report
                .last()
                .unwrap()
                .contains("uncommitted recovery-backup deletion"),
            "{report:?}"
        );
        assert_eq!(
            std::fs::read_to_string(Path::new(&entry.path).join("file.txt")).unwrap(),
            "original"
        );
        assert_eq!(o.library.history().unwrap().len(), 1);
        assert!(entries(path.parent().unwrap()).is_empty());
    }
}

#[test]
fn pending_receipt_path_traversal_is_rejected() {
    let (o, entry) = interrupted("history_prune.committed");
    let journal = o
        .library
        .root()
        .join(".history-prune")
        .join(format!("{}.json", entry.id));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    let moved = record["manifest"].as_object_mut().unwrap().remove("file.txt").unwrap();
    record["manifest"]["../outside.txt"] = moved;
    record["token"] = json!(encoding::digest(
        &json!([record["operation"], record["manifest"], record["directories"]]),
        true,
        false
    ));
    std::fs::write(&journal, record.to_string()).unwrap();
    let outside = o
        .library
        .root()
        .join(".history-prune")
        .join(&entry.id)
        .join("outside.txt");
    std::fs::write(&outside, "must remain").unwrap();
    let error = prune::recover(&o.library, &none()).unwrap_err();
    assert!(
        error.to_string().contains("Invalid recovery deletion receipt"),
        "{error}"
    );
    assert_eq!(std::fs::read_to_string(outside).unwrap(), "must remain");
}

#[cfg(windows)]
#[test]
fn backup_nested_link_is_never_followed() {
    let (o, entry) = history_fixture();
    let target = o.dir.path().join("disposable outside");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("keep.txt"), "do not follow").unwrap();
    let link = Path::new(&entry.path).join("linked");
    junction(&link, &target);
    let error = prune::review(&o.library, &entry.id, &none()).unwrap_err();
    assert!(error.to_string().contains("Links and Windows reparse"), "{error}");
    assert_eq!(std::fs::read_to_string(target.join("keep.txt")).unwrap(), "do not follow");
    std::fs::remove_dir(link).unwrap();
}

/// Terminates the worker at the named seam.
struct ExitAt(String);

impl mod_manager::op::Checkpoint for ExitAt {
    fn hit(&self, name: &str) -> mod_manager::error::Result<()> {
        if name == self.0 {
            std::process::exit(83);
        }
        Ok(())
    }
}

#[test]
#[ignore = "worker for the process-exit test"]
fn history_prune_crash_worker() {
    let Ok(request) = std::env::var("HISTORY_PRUNE_CRASH") else {
        return;
    };
    let args: Value = serde_json::from_str(&request).unwrap();
    let (library, _) = Library::open(args["library"].as_str().unwrap(), false).unwrap();
    let plan = prune::review(&library, args["id"].as_str().unwrap(), &none()).unwrap();
    let exit = ExitAt(format!("history_prune.{}", args["checkpoint"].as_str().unwrap()));
    with_checkpoint(&exit, |op| prune::remove(&library, &plan, op)).unwrap();
}

#[test]
#[ignore = "spawns the test binary and terminates it; run with --ignored"]
fn real_process_exit_recovers_according_to_the_operations_row() {
    for checkpoint in ["receipt", "moved", "metadata", "committed"] {
        let (o, entry) = history_fixture();
        let request = json!({"library": o.library.root(), "id": entry.id, "checkpoint": checkpoint});
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "history_prune_crash_worker", "--test-threads=1"])
            .env("HISTORY_PRUNE_CRASH", request.to_string())
            .output()
            .unwrap();
        assert_eq!(
            status.status.code(),
            Some(83),
            "{checkpoint}: {}",
            String::from_utf8_lossy(&status.stdout)
        );
        let report = reopen_report(&o.library);
        assert!(!report.is_empty(), "{checkpoint}");
        assert_eq!(Path::new(&entry.path).exists(), checkpoint != "committed", "{checkpoint}");
        assert!(entries(&o.library.root().join(".history-prune")).is_empty());
    }
}
