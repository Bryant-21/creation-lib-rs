mod common;
mod library_support;
mod retention_support;

use mod_manager::backup_prune as prune;
use mod_manager::error::Error;
use mod_manager::library::Library;
use mod_manager::op::CancelToken;
use mod_manager::overwrite::{self, clear, restore, review_restore};
use mod_manager::save_transfer::{apply, review};
use mod_manager::encoding;
use serde_json::{Value, json};
use std::path::PathBuf;
use library_support::*;
use retention_support::*;

const KINDS: [&str; 2] = ["save", "overwrite"];

struct Fixture {
    s: Saves,
    source: PathBuf,
    first: PathBuf,
    second: PathBuf,
}

fn fixture(kind: &str) -> Fixture {
    let s = saves_fixture();
    let (source, first, second);
    if kind == "save" {
        source = s.path.parent().unwrap().to_path_buf();
        let copy = || {
            let plan = review(
                &s.library,
                &inventory(&s.library, &s.profile),
                &s.path.to_string_lossy(),
                "",
                &CancelToken::new(),
            )
            .unwrap();
            apply(&s.library, &plan, &none()).unwrap()
        };
        first = copy();
        second = copy();
    } else {
        source = overwrite::root(&s.library, &s.profile).unwrap();
        std::fs::create_dir_all(source.join("generated/empty")).unwrap();
        std::fs::write(source.join("generated/output.txt"), b"first generated output").unwrap();
        let cleared = |source: &PathBuf| {
            let plan = overwrite::review(&s.library, &s.profile, &none()).unwrap();
            let id = clear(&s.library, &plan, &none()).unwrap();
            let _ = source;
            s.library.root().join(".overwrite-history").join(&s.profile).join(id)
        };
        first = cleared(&source);
        std::fs::write(source.join("second.txt"), b"second generated output").unwrap();
        second = cleared(&source);
        std::fs::write(source.join("keep.txt"), b"current runtime output").unwrap();
    }
    Fixture {
        s,
        source,
        first,
        second,
    }
}

fn name(path: &PathBuf) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

fn plan(f: &Fixture, kind: &str) -> prune::Review {
    prune::review(&f.s.library, kind, &f.s.profile, &name(&f.first), &none()).unwrap()
}

fn pending(f: &Fixture) -> usize {
    entries(&f.s.library.root().join(".backup-prune")).len()
}

fn markers(library: &Library) -> i64 {
    count(library, "SELECT COUNT(*) FROM backup_prunes")
}

#[test]
fn remove_one_bundle_preserves_current_output_other_backups_and_repeats() {
    for kind in KINDS {
        let f = fixture(kind);
        let (original, retained) = (files(&f.source), files(&f.second));
        let plan = plan(&f, kind);
        assert_eq!(plan.files as usize, files(&f.first).len());
        assert_eq!(
            plan.bytes as usize,
            files(&f.first).values().map(Vec::len).sum::<usize>()
        );
        assert_eq!(prune::remove(&f.s.library, &plan, &none()).unwrap(), name(&f.first));
        assert!(!f.first.exists() && files(&f.source) == original && files(&f.second) == retained);
        assert_eq!(pending(&f), 0);
        let (reopened, _) = Library::open(f.s.library.root(), false).unwrap();
        assert_eq!(markers(&reopened), 0);
        let error = prune::remove(&reopened, &plan, &none()).unwrap_err();
        assert!(error.to_string().contains("no longer exists"), "{error}");
    }
}

#[test]
fn precommit_cancel_and_failure_restore_the_whole_bundle() {
    for kind in KINDS {
        for checkpoint in ["receipt", "moved", "metadata"] {
            for cancel_instead in [true, false] {
                let f = fixture(kind);
                let originals = (files(&f.first), files(&f.source), files(&f.second));
                let plan = plan(&f, kind);
                let seam: &'static str = format!("backup_prune.{checkpoint}").leak();
                let cancel = CancelToken::new();
                let error = if cancel_instead {
                    let stop = CancelAt(seam, &cancel);
                    prune::remove(&f.s.library, &plan, &op(&cancel, &stop)).unwrap_err()
                } else {
                    prune::remove(&f.s.library, &plan, &op(&cancel, &FailAt(seam))).unwrap_err()
                };
                assert!(
                    if cancel_instead {
                        error.is_cancelled()
                    } else {
                        matches!(error, Error::Io(_))
                    },
                    "{kind}/{checkpoint}: {error}"
                );
                assert_eq!((files(&f.first), files(&f.source), files(&f.second)), originals);
                assert_eq!(pending(&f), 0);
            }
        }
    }
}

fn interrupted(f: &Fixture, kind: &str, seam: &'static str) {
    let plan = plan(f, kind);
    let error = with_checkpoint(&FailAt(seam), |op| {
        prune::remove(&f.s.library, &plan, op).unwrap_err()
    });
    assert!(matches!(error, Error::Committed(_)), "{error}");
    assert!(error.to_string().contains("deletion committed"), "{error}");
}

#[test]
fn committed_cleanup_interruption_finishes_on_reopen() {
    for kind in KINDS {
        for seam in [
            "backup_prune.committed",
            "backup_prune.file-removed",
            "backup_prune.receipt-removed",
        ] {
            let f = fixture(kind);
            let originals = (files(&f.source), files(&f.second));
            interrupted(&f, kind, seam);
            let (reopened, report) = Library::open(f.s.library.root(), false).unwrap();
            // the receipt is already gone after "receipt-removed": only the stale marker is swept
            assert!(seam.ends_with("receipt-removed") || !messages(&report).is_empty());
            assert!(!f.first.exists() && pending(&f) == 0, "{kind}/{seam}");
            assert_eq!((files(&f.source), files(&f.second)), originals);
            assert_eq!(markers(&reopened), 0);
        }
    }
}

#[test]
fn stale_review_preserves_bundle_and_current_payload() {
    for kind in KINDS {
        for change in ["contents", "added", "directory", "receipt"] {
            let f = fixture(kind);
            let plan = plan(&f, kind);
            let original = files(&f.source);
            match change {
                "contents" => {
                    let target = files(&f.first)
                        .into_keys()
                        .find(|n| n != "receipt.json")
                        .unwrap();
                    std::fs::write(f.first.join(target), b"changed retained bytes").unwrap();
                }
                "added" => std::fs::write(f.first.join("unexpected.txt"), b"retain new file").unwrap(),
                "directory" => std::fs::create_dir(f.first.join("unexpected-empty")).unwrap(),
                _ => {
                    let path = f.first.join("receipt.json");
                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::write(&path, format!("{text} ")).unwrap();
                }
            }
            let retained = files(&f.first);
            assert!(prune::remove(&f.s.library, &plan, &none()).is_err(), "{kind}/{change}");
            assert_eq!(files(&f.first), retained);
            assert_eq!(files(&f.source), original);
            assert!(f.second.is_dir());
        }
    }
}

#[test]
fn committed_recovery_preserves_unexpected_content() {
    for kind in KINDS {
        for change in ["contents", "added", "directory", "receipt", "original", "marker"] {
            let f = fixture(kind);
            interrupted(&f, kind, "backup_prune.committed");
            let base = f.s.library.root().join(".backup-prune");
            let journal = entries(&base)
                .into_iter()
                .find(|p| p.extension().is_some_and(|e| e == "json"))
                .unwrap();
            let mut record: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
            let id = record["id"].as_str().unwrap().to_string();
            let bundle = base.join(&id).join("bundle");
            match change {
                "contents" => {
                    let target = files(&bundle).into_keys().next().unwrap();
                    std::fs::write(bundle.join(target), b"changed retained bytes").unwrap();
                }
                "added" => std::fs::write(bundle.join("unexpected.txt"), b"keep new file").unwrap(),
                "directory" => std::fs::create_dir(bundle.join("unexpected-empty")).unwrap(),
                "receipt" => {
                    let moved = record["manifest"].as_object_mut().unwrap().remove("receipt.json").unwrap();
                    record["manifest"]["../outside.txt"] = moved;
                    record["token"] = json!(encoding::digest(
                        &json!([record["library"], record["kind"], record["profile"], record["backup"],
                            record["manifest"], record["directories"], record["identity"]]),
                        true,
                        false
                    ));
                    std::fs::write(&journal, record.to_string()).unwrap();
                }
                "original" => {
                    std::fs::create_dir_all(&f.first).unwrap();
                    std::fs::write(f.first.join("keep.txt"), b"unrelated replacement").unwrap();
                }
                _ => execute(
                    &f.s.library,
                    &format!("UPDATE backup_prunes SET token='{}' WHERE id='{id}'", "0".repeat(64)),
                ),
            }
            let retained = (files(&bundle), files(&f.source), files(&f.second));
            assert!(prune::recover(&f.s.library, &none()).is_err(), "{kind}/{change}");
            assert!(bundle.is_dir(), "{kind}/{change}");
            assert_eq!((files(&bundle), files(&f.source), files(&f.second)), retained);
            assert!(journal.is_file());
        }
    }
}

#[test]
fn restored_overwrite_receipt_removal_keeps_restored_output() {
    let f = fixture("overwrite");
    std::fs::remove_file(f.source.join("keep.txt")).unwrap();
    let id = name(&f.first);
    let plan = review_restore(&f.s.library, &f.s.profile, &id, &none()).unwrap();
    restore(&f.s.library, &id, &plan, &none()).unwrap();
    let original = files(&f.source);
    let plan = plan_for(&f);
    assert_eq!(plan.files, 1);
    prune::remove(&f.s.library, &plan, &none()).unwrap();
    assert_eq!(files(&f.source), original);
    assert!(!f.first.exists());
}

fn plan_for(f: &Fixture) -> prune::Review {
    plan(f, "overwrite")
}

#[test]
fn mid_staging_mutation_rolls_back_and_preserves_new_content() {
    for kind in KINDS {
        for moment in ["receipt", "moved"] {
            let f = fixture(kind);
            let plan = plan(&f, kind);
            let original = files(&f.source);
            let seam: &'static str = format!("backup_prune.{moment}").leak();
            let first = f.first.clone();
            let base = f.s.library.root().join(".backup-prune");
            let mutate = At(seam, move || {
                let location = if moment == "receipt" {
                    first.clone()
                } else {
                    std::fs::read_dir(&base)
                        .unwrap()
                        .map(|e| e.unwrap().path().join("bundle"))
                        .find(|p| p.is_dir())
                        .unwrap()
                };
                std::fs::write(location.join("unexpected.txt"), b"new content after review").unwrap();
            });
            let error = with_checkpoint(&mutate, |op| {
                prune::remove(&f.s.library, &plan, op).unwrap_err()
            });
            assert!(error.to_string().contains("changed while staging"), "{kind}/{moment}: {error}");
            assert_eq!(
                std::fs::read(f.first.join("unexpected.txt")).unwrap(),
                b"new content after review"
            );
            assert_eq!(files(&f.source), original);
            assert_eq!(markers(&f.s.library), 0);
        }
    }
}

#[cfg(windows)]
#[test]
fn nested_junction_is_never_followed_or_removed() {
    for kind in KINDS {
        let f = fixture(kind);
        let outside = f.s.dir.path().join("unrelated fixture");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), b"never follow this").unwrap();
        let link = f.first.join("linked");
        junction(&link, &outside);
        assert!(prune::review(&f.s.library, kind, &f.s.profile, &name(&f.first), &none()).is_err());
        assert_eq!(std::fs::read(outside.join("keep.txt")).unwrap(), b"never follow this");
        assert!(f.source.is_dir());
        std::fs::remove_dir(link).unwrap();
    }
}
