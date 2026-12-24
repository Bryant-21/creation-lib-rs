mod library_support;
mod profile_support;

use mod_manager::conflicts::{FileEntry, FileIndex, IndexOptions, build_index};
use mod_manager::library::ModChange;
use mod_manager::op::{CancelToken, NoCheckpoint, Op};
use std::path::PathBuf;
use profile_support::*;

struct Fixture {
    s: Standalone,
    root: PathBuf,
}

/// Providers low < middle < high < alone, plus a disabled "off" below `alone`.
fn fixture() -> Fixture {
    let s = standalone();
    let root = s.dir.path().join("providers");
    let layout: [(&str, &[&str], bool); 5] = [
        ("low", &["shared/a.txt"], true),
        ("middle", &["shared/a.txt", "shared/b.txt"], true),
        ("high", &["shared/b.txt"], true),
        ("alone", &["unique.txt"], true),
        ("off", &["shared/a.txt"], false),
    ];
    for (priority, (id, names, enabled)) in layout.into_iter().enumerate() {
        provider(&s, &root, id, names, priority as i64, enabled);
    }
    Fixture { s, root }
}

fn index(f: &Fixture) -> FileIndex {
    build_index(&f.s.scope(), &f.s.profile, &Op::none(), IndexOptions::default()).unwrap()
}

fn entry<'a>(index: &'a FileIndex, path: &str) -> &'a FileEntry {
    index.files.iter().find(|e| e.path == path).unwrap()
}

#[test]
fn all_providers_winner_losers_hidden_disabled_and_cache() {
    let f = fixture();
    std::fs::write(f.root.join("high/hidden.txt.mohidden"), "hidden").unwrap();
    std::fs::write(f.root.join("off/inactive.txt"), "inactive fixture").unwrap();
    let mut index = index(&f);
    let shared = entry(&index, "shared/a.txt").clone();
    assert_eq!(shared.providers.len(), 3);
    assert_eq!(shared.active().len(), 2);
    assert_eq!(shared.winner().unwrap().mod_id, "middle");
    let paths = |index: &mut FileIndex, q: &str, mode: &str, id: &str| -> Vec<String> {
        index.filtered(q, mode, id).unwrap().iter().map(|e| e.path.clone()).collect()
    };
    assert_eq!(paths(&mut index, "a.txt", "losing", "low"), ["shared/a.txt"]);
    assert_eq!(paths(&mut index, "a.txt", "winning", "middle"), ["shared/a.txt"]);
    assert!(paths(&mut index, "a.txt", "winning", "off").is_empty());
    assert!(paths(&mut index, "a.txt", "losing", "off").is_empty());
    assert_eq!(paths(&mut index, "a.txt", "conflicts", ""), ["shared/a.txt"]);
    assert!(!paths(&mut index, "MIDDLE", "conflicts", "").is_empty());
    assert_eq!(paths(&mut index, "", "hidden", ""), ["hidden.txt"]);
    assert!(entry(&index, "hidden.txt").winner().is_none());
    assert!(paths(&mut index, "", "inactive", "").contains(&"inactive.txt".to_string()));
    assert_eq!(paths(&mut index, "a.txt", "all", "").len(), 1);
    assert!(index.selected("shared/a.txt").is_some());
    assert!(index.selected("unique.txt").is_none());
    assert!(!index.files.iter().any(|e| e.path.eq_ignore_ascii_case("meta.ini")));
    assert!(message(index.filtered("", "guess", "")).contains("Unknown file inspection filter"));
}

#[test]
fn windows_case_aliases_and_hidden_files_never_replace_the_active_one() {
    let f = fixture();
    std::fs::rename(f.root.join("middle/shared/a.txt"), f.root.join("middle/shared/A.TXT")).unwrap();
    std::fs::write(f.root.join("middle/shared/a.txt.mohidden"), "hidden alternative").unwrap();
    let index = index(&f);
    let entry = index.files.iter().find(|e| e.path.eq_ignore_ascii_case("shared/a.txt")).unwrap();
    assert_eq!(entry.providers.len(), 4);
    let winner = entry.winner().unwrap();
    assert_eq!(winner.name, "middle");
    assert!(!winner.hidden);
}

#[cfg(windows)]
#[test]
fn source_reparse_is_reported_without_reading_the_target() {
    let f = fixture();
    let target = f.s.dir.path().join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("private.txt"), "fixture").unwrap();
    let link = f.root.join("low/link");
    library_support::junction(&link, &target);
    let index = index(&f);
    std::fs::remove_dir(&link).unwrap();
    assert!(index.issues.iter().any(|i| i.contains("Unindexed source low") && i.contains("reparse")), "{:?}", index.issues);
    assert!(!index.files.iter().any(|e| e.path.contains("private")));
}

#[test]
fn cancellation_and_profile_change_during_the_scan_invalidate_the_result() {
    let f = fixture();
    let cancel = CancelToken::new();
    let stop = |_: Option<f64>, _: &str| cancel.cancel();
    let op = Op {
        cancel: &cancel,
        progress: &stop,
        checkpoint: &NoCheckpoint,
    };
    assert!(is_cancelled(&build_index(&f.s.scope(), &f.s.profile, &op, IndexOptions::default())));
    let changed = std::sync::atomic::AtomicBool::new(false);
    let change = |_: Option<f64>, _: &str| {
        if !changed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            f.s.library
                .customize(
                    &f.s.profile,
                    "low",
                    &ModChange {
                        enabled: Some(false),
                        ..ModChange::default()
                    },
                )
                .unwrap();
        }
    };
    let cancel = CancelToken::new();
    let op = Op {
        cancel: &cancel,
        progress: &change,
        checkpoint: &NoCheckpoint,
    };
    let error = message(build_index(&f.s.scope(), &f.s.profile, &op, IndexOptions::default()));
    assert!(error.contains("organization changed"), "{error}");
}
