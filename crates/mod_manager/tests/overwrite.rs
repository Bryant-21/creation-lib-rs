mod common;
mod library_support;
mod retention_support;

use mod_manager::error::Error;
use mod_manager::library::Library;
use mod_manager::mo2_inspection::inspect;
use mod_manager::op::{CancelToken, NoCheckpoint};
use mod_manager::overwrite::{self, clear, clear_files, copy_mod, history, restore, review, review_restore};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use library_support::*;
use retention_support::*;

struct Output {
    dir: tempfile::TempDir,
    library: Library,
    profile: String,
    folder: PathBuf,
    source: PathBuf,
}

fn output() -> Output {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let source = common::make_mo2(dir.path());
    let preview = inspect(&source, &CancelToken::new(), &BTreeMap::new()).unwrap();
    library.import_mo2(&preview, None, false, &none()).unwrap();
    let profile = library.profiles().unwrap().remove(0).id;
    let folder = overwrite::root(&library, &profile).unwrap();
    std::fs::create_dir_all(folder.join("generated/empty")).unwrap();
    std::fs::write(folder.join("generated/output.txt"), b"owned generated output").unwrap();
    Output {
        dir,
        library,
        profile,
        folder,
        source,
    }
}

#[test]
fn copy_mod_keeps_original_then_reviewed_clear_restore_reopen() {
    let o = output();
    let original = files(&o.source);
    let plan = review(&o.library, &o.profile, &none()).unwrap();
    let id = copy_mod(&o.library, &plan, "Generated output", &none()).unwrap();
    let rows = o.library.rows(&o.profile).unwrap();
    let row = rows.iter().find(|r| r.id == id).unwrap();
    assert_eq!(row.name, "Generated output");
    assert_eq!(
        std::fs::read(Path::new(&row.source).join("generated/output.txt")).unwrap(),
        b"owned generated output"
    );
    assert!(Path::new(&row.source).join("generated/empty").is_dir());
    assert!(o.folder.join("generated/output.txt").is_file());
    let error = copy_mod(&o.library, &plan, "Generated output", &none()).unwrap_err();
    assert!(error.to_string().contains("already has this name"), "{error}");
    let backup = clear(&o.library, &plan, &none()).unwrap();
    assert!(entries(&o.folder).is_empty());
    let (reopened, _) = Library::open(o.library.root(), false).unwrap();
    let record = history(&reopened, &o.profile).unwrap().remove(0);
    assert_eq!((record.id.as_str(), record.state.as_str()), (backup.as_str(), "complete"));
    let restore_plan = review_restore(&reopened, &o.profile, &backup, &none()).unwrap();
    restore(&reopened, &backup, &restore_plan, &none()).unwrap();
    assert_eq!(
        std::fs::read(o.folder.join("generated/output.txt")).unwrap(),
        b"owned generated output"
    );
    assert!(o.folder.join("generated/empty").is_dir());
    assert_eq!(history(&reopened, &o.profile).unwrap()[0].state, "restored");
    assert_eq!(files(&o.source), original);
}

#[test]
fn selected_files_leave_the_rest_and_come_back_from_their_backup() {
    let o = output();
    let row = o.library.rows(&o.profile).unwrap().into_iter().find(|r| r.enabled && r.kind != "separator").unwrap();
    std::fs::write(Path::new(&row.source).join("Shared.esl"), b"the mod's newer plugin").unwrap();
    std::fs::write(o.folder.join("Shared.esl"), b"stale plugin").unwrap();
    std::fs::write(o.folder.join("Own.esl"), b"no mod has this one").unwrap();
    let rows = o.library.rows(&o.profile).unwrap();
    assert_eq!(overwrite::replaced(&o.folder, &rows).unwrap(), [("Shared.esl".to_owned(), row.name.clone())]);

    let mut plan = review(&o.library, &o.profile, &none()).unwrap();
    overwrite::mark_hidden(&mut plan, &rows);
    assert_eq!((plan.entries[0].path.as_str(), plan.entries[0].hides.as_str()), ("Shared.esl", row.name.as_str()));
    assert!(plan.entries[1..].iter().all(|e| e.hides.is_empty() && !e.replaces_content()));

    let before = files(&o.folder);
    let pick = |name: &str| [name.to_owned()].into();
    assert!(clear_files(&o.library, &plan, &pick("Absent.esl"), &none()).is_err());
    let backup = clear_files(&o.library, &plan, &pick("Shared.esl"), &none()).unwrap();
    assert!(!o.folder.join("Shared.esl").exists());
    assert!(o.folder.join("Own.esl").is_file() && o.folder.join("generated/output.txt").is_file());

    let restore_plan = review_restore(&o.library, &o.profile, &backup, &none()).unwrap();
    std::fs::write(o.folder.join("Shared.esl"), b"written again").unwrap();
    assert!(restore(&o.library, &backup, &restore_plan, &none()).is_err());
    assert_eq!(std::fs::read(o.folder.join("Shared.esl")).unwrap(), b"written again");
    std::fs::remove_file(o.folder.join("Shared.esl")).unwrap();
    restore(&o.library, &backup, &restore_plan, &none()).unwrap();
    assert_eq!(files(&o.folder), before);
    assert_eq!(history(&o.library, &o.profile).unwrap()[0].state, "restored");
}

#[test]
fn an_interrupted_selected_removal_keeps_every_file() {
    let o = output();
    std::fs::write(o.folder.join("Own.esl"), b"plugin").unwrap();
    let before = files(&o.folder);
    let plan = review(&o.library, &o.profile, &none()).unwrap();
    let result = with_checkpoint(&FailAt("overwrite.stored"), |op| clear_files(&o.library, &plan, &["Own.esl".to_owned()].into(), op));
    assert!(result.is_err());
    assert_eq!(files(&o.folder), before);
    let (reopened, _) = Library::open(o.library.root(), false).unwrap();
    assert_eq!(history(&reopened, &o.profile).unwrap()[0].state, "complete", "the finished backup stays listed");
}

#[test]
fn failed_clear_preserves_all_original_output() {
    for fault in ["file", "directory", "cancelled"] {
        let o = output();
        let plan = review(&o.library, &o.profile, &none()).unwrap();
        let cancel = CancelToken::new();
        match fault {
            "file" => std::fs::write(o.folder.join("generated/output.txt"), b"changed after review").unwrap(),
            "directory" => std::fs::create_dir(o.folder.join("new-empty")).unwrap(),
            _ => cancel.cancel(),
        }
        let before = files(&o.folder);
        let error = clear(&o.library, &plan, &op(&cancel, &NoCheckpoint)).unwrap_err();
        assert_eq!(error.is_cancelled(), fault == "cancelled", "{fault}: {error}");
        assert_eq!(files(&o.folder), before);
        assert!(history(&o.library, &o.profile).unwrap().is_empty());
    }
}

#[test]
fn interrupted_owned_rename_recovers_without_losing_output() {
    for moment in ["journal", "placed", "restored"] {
        let o = output();
        let backup = (moment == "restored")
            .then(|| clear(&o.library, &review(&o.library, &o.profile, &none()).unwrap(), &none()).unwrap());
        let name: &'static str = format!("overwrite.{moment}").leak();
        let fail = FailAt(name);
        let result = with_checkpoint(&fail, |op| match &backup {
            Some(id) => {
                let plan = review_restore(&o.library, &o.profile, id, &none()).unwrap();
                restore(&o.library, id, &plan, op)
            }
            None => clear(&o.library, &review(&o.library, &o.profile, &none()).unwrap(), op).map(|_| ()),
        });
        let error = result.unwrap_err();
        if moment == "journal" {
            assert!(matches!(error, Error::Io(_)), "{error}");
        } else {
            assert!(error.to_string().contains("finalization"), "{moment}: {error}");
        }
        let (reopened, _) = Library::open(o.library.root(), false).unwrap();
        assert!(entries(&o.library.root().join(".overwrite-transactions")).is_empty());
        if moment == "placed" {
            let record = history(&reopened, &o.profile).unwrap().remove(0);
            let payload = o
                .library
                .root()
                .join(".overwrite-history")
                .join(&o.profile)
                .join(&record.id)
                .join("payload");
            assert!(entries(&o.folder).is_empty());
            assert_eq!(
                std::fs::read(payload.join("generated/output.txt")).unwrap(),
                b"owned generated output"
            );
        } else {
            assert_eq!(
                std::fs::read(o.folder.join("generated/output.txt")).unwrap(),
                b"owned generated output"
            );
        }
        drop(o.dir);
    }
}

#[test]
fn restore_collision_and_changed_backup_never_merge_or_replace() {
    let o = output();
    let backup = clear(&o.library, &review(&o.library, &o.profile, &none()).unwrap(), &none()).unwrap();
    let plan = review_restore(&o.library, &o.profile, &backup, &none()).unwrap();
    let new = o.folder.join("new.txt");
    std::fs::write(&new, b"new output must survive").unwrap();
    let error = restore(&o.library, &backup, &plan, &none()).unwrap_err();
    assert!(error.to_string().contains("must be empty"), "{error}");
    assert_eq!(std::fs::read(&new).unwrap(), b"new output must survive");
    std::fs::remove_file(&new).unwrap();
    let payload = o
        .library
        .root()
        .join(".overwrite-history")
        .join(&o.profile)
        .join(&backup)
        .join("payload");
    std::fs::write(payload.join("generated/output.txt"), b"changed backup").unwrap();
    let error = restore(&o.library, &backup, &plan, &none()).unwrap_err();
    assert!(error.to_string().contains("changed"), "{error}");
    assert!(entries(&o.folder).is_empty());
    assert_eq!(
        std::fs::read(payload.join("generated/output.txt")).unwrap(),
        b"changed backup"
    );
}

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
fn overwrite_crash_worker() {
    let Ok(request) = std::env::var("OVERWRITE_CRASH") else {
        return;
    };
    let args: serde_json::Value = serde_json::from_str(&request).unwrap();
    let (library, _) = Library::open(args["library"].as_str().unwrap(), false).unwrap();
    let profile = args["profile"].as_str().unwrap();
    let plan = review(&library, profile, &none()).unwrap();
    let exit = ExitAt(format!("overwrite.{}", args["checkpoint"].as_str().unwrap()));
    with_checkpoint(&exit, |op| clear(&library, &plan, op)).unwrap();
}

#[test]
#[ignore = "spawns the test binary and terminates it; run with --ignored"]
fn real_process_exit_during_clear_recovers_on_reopen() {
    for checkpoint in ["journal", "placed"] {
        let o = output();
        let request = serde_json::json!({"library": o.library.root(), "profile": o.profile,
            "checkpoint": checkpoint});
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "overwrite_crash_worker", "--test-threads=1"])
            .env("OVERWRITE_CRASH", request.to_string())
            .output()
            .unwrap();
        assert_eq!(status.status.code(), Some(83), "{checkpoint}");
        let (reopened, report) = Library::open(o.library.root(), false).unwrap();
        assert!(!messages(&report).is_empty(), "{checkpoint}");
        assert!(entries(&o.library.root().join(".overwrite-transactions")).is_empty());
        let records = history(&reopened, &o.profile).unwrap();
        if checkpoint == "journal" {
            assert!(records.iter().all(|r| r.state != "complete") || !entries(&o.folder).is_empty());
            assert!(o.folder.join("generated/output.txt").is_file());
        } else {
            assert_eq!(records[0].state, "complete");
            assert!(entries(&o.folder).is_empty());
        }
    }
}
