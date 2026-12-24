mod common;
mod runtime_support;
mod library_support;

use mod_manager::error::Error;
use mod_manager::library::{Library, ModRow};
use mod_manager::mo2_inspection::ImportPreview;
use mod_manager::op::CancelToken;
use mod_manager::organization;
use mod_manager::reference_removal::{Review, apply, review};
use std::collections::BTreeMap;
use std::path::PathBuf;
use library_support::*;
use runtime_support::*;

struct Fixture {
    _dir: tempfile::TempDir,
    source: PathBuf,
    library: Library,
    preview: ImportPreview,
    profile: String,
    original: Vec<ModRow>,
    selected: ModRow,
}

fn setup() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    let library = create(dir.path());
    let preview = preview(&source);
    library.import_mo2(&preview, None, false, &none()).unwrap();
    let profile = first_profile(&library);
    let original = library.rows(&profile).unwrap();
    let selected = original
        .iter()
        .find(|r| r.kind == "external")
        .unwrap()
        .clone();
    Fixture {
        _dir: dir,
        source,
        library,
        preview,
        profile,
        original,
        selected,
    }
}

fn ids(rows: &[ModRow]) -> Vec<&str> {
    rows.iter().map(|r| r.id.as_str()).collect()
}

fn tree_bytes(root: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
    digest(root)
        .keys()
        .map(|name| (name.clone(), std::fs::read(root.join(name)).unwrap()))
        .collect()
}

fn undo(library: &Library, profile: &str) -> mod_manager::error::Result<()> {
    library.db(|db| db.immediate(|tx| organization::undo(tx, profile, &none())))
}

fn separator(library: &Library, profile: &str) -> String {
    library
        .db(|db| {
            db.immediate(|tx| {
                organization::separator(
                    tx,
                    profile,
                    "Generated separator",
                    "Generated separator",
                    &none(),
                )
            })
        })
        .unwrap()
}

fn remove(f: &Fixture, targets: &[&str]) -> mod_manager::error::Result<Review> {
    let selected: Vec<String> = targets.iter().map(|s| s.to_string()).collect();
    review(&f.library, &f.profile, &selected, &none())
}

#[test]
fn reviewed_bulk_reference_separator_remove_repeat_reopen_and_undo_preserve_sources() {
    let f = setup();
    let other = f
        .library
        .create_profile("Other", &f.profile, "", &none())
        .unwrap()
        .id;
    let other_before = f.library.rows(&other).unwrap();
    let group = separator(&f.library, &f.profile);
    let before = f.library.rows(&f.profile).unwrap();
    let payloads = tree_bytes(&f.source);
    let plan = remove(&f, &[&f.selected.id, &group]).unwrap();
    apply(&f.library, &plan, &none()).unwrap();
    let after = f.library.rows(&f.profile).unwrap();
    assert_eq!(after.len(), before.len() - 2);
    assert_eq!(f.library.rows(&other).unwrap(), other_before);
    assert_eq!(
        after.iter().map(|r| r.priority).collect::<Vec<_>>(),
        (0..after.len() as i64).collect::<Vec<_>>()
    );
    let (reopened, _) = Library::open(f.library.root(), false).unwrap();
    reopened
        .import_mo2(&f.preview, None, true, &none())
        .unwrap();
    assert!(!ids(&reopened.rows(&f.profile).unwrap()).contains(&f.selected.id.as_str()));
    undo(&reopened, &f.profile).unwrap();
    assert_eq!(reopened.rows(&f.profile).unwrap(), before);
    reopened
        .import_mo2(&f.preview, None, true, &none())
        .unwrap();
    assert_eq!(reopened.rows(&f.profile).unwrap(), before);
    assert_eq!(tree_bytes(&f.source), payloads);
}

#[test]
fn removal_cancel_or_failure_rolls_back_membership_exclusions_and_undo() {
    for fault in ["cancel-before", "cancel-after", "failure-after"] {
        let f = setup();
        let plan = remove(&f, &[&f.selected.id]).unwrap();
        let cancel = CancelToken::new();
        if fault == "cancel-before" {
            cancel.cancel();
        }
        let cancelling = CancelAt("reference_removal", &cancel);
        let failing = FailAt("reference_removal");
        let checkpoint: &dyn mod_manager::op::Checkpoint = if fault == "failure-after" {
            &failing
        } else {
            &cancelling
        };
        let result = apply(&f.library, &plan, &op(&cancel, checkpoint));
        let stopped = match &result {
            Err(Error::Cancelled(_)) => fault.starts_with("cancel"),
            Err(Error::Io(_)) => fault == "failure-after",
            _ => false,
        };
        assert!(stopped, "{fault}: {result:?}");
        assert_eq!(f.library.rows(&f.profile).unwrap(), f.original);
        assert_eq!(
            count(&f.library, "SELECT count(*) FROM reference_exclusions"),
            0
        );
        assert_eq!(
            count(&f.library, "SELECT count(*) FROM organization_history"),
            0
        );
    }
}

#[test]
fn stale_review_preserves_changed_metadata() {
    for changed in ["name", "priority", "source", "membership"] {
        let f = setup();
        let plan = remove(&f, &[&f.selected.id]).unwrap();
        let id = &f.selected.id;
        let sql = match changed {
            "name" => format!("UPDATE mods SET name='Changed' WHERE id='{id}'"),
            "source" => {
                format!("UPDATE mods SET source='Unavailable changed fixture' WHERE id='{id}'")
            }
            "priority" => format!(
                "UPDATE entries SET priority=900 WHERE profile_id='{}' AND mod_id='{id}'",
                f.profile
            ),
            _ => format!(
                "DELETE FROM entries WHERE profile_id='{}' AND mod_id='{id}'",
                f.profile
            ),
        };
        execute(&f.library, &sql);
        let before = f.library.rows(&f.profile).unwrap();
        let text = message(apply(&f.library, &plan, &none()));
        assert!(
            text.contains("changed") || text.contains("no longer"),
            "{changed}: {text}"
        );
        assert_eq!(f.library.rows(&f.profile).unwrap(), before);
    }
}

#[test]
fn undo_preserves_earlier_exclusions_and_later_edit_blocks_stale_undo() {
    let f = setup();
    let second = f
        .original
        .iter()
        .find(|r| r.kind == "external" && r.id != f.selected.id)
        .unwrap()
        .clone();
    apply(&f.library, &remove(&f, &[&f.selected.id]).unwrap(), &none()).unwrap();
    apply(&f.library, &remove(&f, &[&second.id]).unwrap(), &none()).unwrap();
    undo(&f.library, &f.profile).unwrap();
    f.library
        .import_mo2(&f.preview, None, true, &none())
        .unwrap();
    let rows = f.library.rows(&f.profile).unwrap();
    assert!(
        !ids(&rows).contains(&f.selected.id.as_str()) && ids(&rows).contains(&second.id.as_str())
    );
    f.library
        .db(|db| {
            db.immediate(|tx| {
                organization::bulk(
                    tx,
                    &f.profile,
                    vec![second.id.clone()],
                    Some(false),
                    None,
                    None,
                    None,
                    &none(),
                )
            })
        })
        .unwrap();
    execute(
        &f.library,
        &format!(
            "UPDATE entries SET group_name='Later independent edit' WHERE profile_id='{}' AND mod_id='{}'",
            f.profile, second.id
        ),
    );
    assert!(message(undo(&f.library, &f.profile)).contains("changed after"));
}

#[test]
fn owned_invalid_empty_and_runtime_locked_targets_fail() {
    let f = setup();
    for targets in [&[][..], &["unknown"][..]] {
        assert!(matches!(remove(&f, targets), Err(Error::Invalid(_))));
    }
    let plan = remove(&f, &[&f.selected.id]).unwrap();
    let session = running_session(f.library.root(), "generated-running-fixture");
    assert!(message(apply(&f.library, &plan, &none())).contains("runtime"));
    std::fs::remove_dir_all(session).unwrap();
    assert_eq!(f.library.rows(&f.profile).unwrap(), f.original);
    execute(
        &f.library,
        &format!("UPDATE mods SET kind='owned' WHERE id='{}'", f.selected.id),
    );
    assert!(message(remove(&f, &[&f.selected.id])).contains("Owned mods"));
}
