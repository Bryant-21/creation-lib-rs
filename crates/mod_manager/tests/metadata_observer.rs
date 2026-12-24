mod common;
mod runtime_support;
mod library_support;

use mod_manager::error::Error;
use mod_manager::library::Library;
use mod_manager::metadata_observer::{FILE_LIMIT, ScanRequest, dismiss, fingerprint_target, scan};
use mod_manager::op::{CancelToken, Op};
use std::path::PathBuf;
use library_support::*;
use runtime_support::*;

struct Observed {
    _dir: tempfile::TempDir,
    library: Library,
    source: PathBuf,
    path: PathBuf,
}

fn observed() -> Observed {
    let dir = tempfile::tempdir().unwrap();
    let source = common::make_mo2(dir.path());
    let library = create(dir.path());
    library
        .import_mo2(&preview(&source), None, false, &none())
        .unwrap();
    let path = source.join("mods").join("Base").join("meta.ini");
    Observed {
        _dir: dir,
        library,
        source,
        path,
    }
}

fn scan_all(library: &Library) -> mod_manager::metadata_observer::Index {
    scan(library, &ScanRequest::default(), &none()).unwrap()
}

#[test]
fn persistent_changes_repeat_import_stale_dismiss_and_return_to_baseline() {
    let o = observed();
    let profile = first_profile(&o.library);
    let before = o.library.rows(&profile).unwrap();
    let original = std::fs::read(&o.path).unwrap();
    assert_eq!(scan_all(&o.library).count, 0);
    let mut changed_bytes = original.clone();
    changed_bytes.extend(b"\nversion=changed\n");
    std::fs::write(&o.path, &changed_bytes).unwrap();
    let changed = scan_all(&o.library);
    let path = o.path.to_string_lossy().into_owned();
    let notice = changed
        .notices
        .iter()
        .find(|n| n.path == path)
        .unwrap()
        .clone();
    assert_eq!(notice.change, "changed");
    assert!(changed.changed_paths.contains(&path));
    o.library
        .import_mo2(&preview(&o.source), None, true, &none())
        .unwrap();
    let (reopened, _) = Library::open(o.library.root(), false).unwrap();
    assert_eq!(scan_all(&reopened).count, 1);
    assert_eq!(reopened.rows(&profile).unwrap(), before);
    let mut again = original.clone();
    again.extend(b"\nnotes=changed again\n");
    std::fs::write(&o.path, &again).unwrap();
    assert!(message(dismiss(&reopened, &notice)).contains("changed again"));
    let latest = scan_all(&reopened).notices[0].clone();
    dismiss(&reopened, &latest).unwrap();
    assert_eq!(scan_all(&reopened).count, 0);
    assert_eq!(std::fs::read(&o.path).unwrap(), again);
}

#[test]
fn missing_categories_oversized_cancel_and_relink_skip() {
    let o = observed();
    let initial = scan_all(&o.library);
    std::fs::remove_file(o.source.join("categories.dat")).unwrap();
    let removed = scan_all(&o.library);
    assert!(
        removed
            .notices
            .iter()
            .any(|n| n.kind == "categories" && n.change == "removed")
    );
    std::fs::write(&o.path, vec![b'x'; FILE_LIMIT as usize + 1]).unwrap();
    let oversized = scan_all(&o.library);
    assert!(
        oversized
            .notices
            .iter()
            .any(|n| !n.issue.is_empty() && n.change == "unavailable")
    );
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancelled = Op {
        cancel: &cancel,
        ..Op::none()
    };
    assert!(matches!(
        scan(&o.library, &ScanRequest::default(), &cancelled),
        Err(Error::Cancelled(_))
    ));
    let old = initial
        .targets
        .iter()
        .find(|t| t.path == o.path.to_string_lossy())
        .unwrap()
        .clone();
    execute(
        &o.library,
        &format!(
            "UPDATE mods SET source='{}' WHERE id='{}'",
            o.source.join("other").to_string_lossy().replace('\'', "''"),
            old.owner_id
        ),
    );
    std::fs::write(&o.path, b"outside later reference").unwrap();
    let request = ScanRequest {
        watched: Some(std::slice::from_ref(&old)),
        ..ScanRequest::default()
    };
    assert!(
        scan(&o.library, &request, &none())
            .unwrap()
            .changed_paths
            .is_empty()
    );
}

#[test]
fn rotating_batch_bound_and_strong_digest_same_size_time() {
    let o = observed();
    let mut index: Option<mod_manager::metadata_observer::Index> = None;
    for _ in 0..4 {
        let request = ScanRequest {
            watched: index.as_ref().map(|i| i.targets.as_slice()),
            cursor: index.as_ref().map_or(0, |i| i.cursor),
            visited: index.as_ref().map_or(0, |i| i.visited),
            batch_files: 1,
            ..ScanRequest::default()
        };
        index = Some(scan(&o.library, &request, &none()).unwrap());
    }
    let index = index.unwrap();
    assert_eq!(index.visited, index.targets.len());
    assert_eq!(index.targets.len(), 4);
    let target = index
        .targets
        .iter()
        .find(|t| t.path == o.path.to_string_lossy())
        .unwrap();
    let before = fingerprint_target(target, &none()).unwrap().0;
    let modified = std::fs::metadata(&o.path).unwrap().modified().unwrap();
    let data = std::fs::read_to_string(&o.path).unwrap();
    std::fs::write(&o.path, data.replace("fixture", "changed")).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&o.path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_ne!(fingerprint_target(target, &none()).unwrap().0, before);
}
