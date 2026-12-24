mod common;
mod library_support;

use mod_manager::error::Error;
use mod_manager::library::{Library, ModChange, ModRow};
use mod_manager::mo2_inspection::inspect;
use mod_manager::op::{CancelToken, NoCheckpoint, Op};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use library_support::*;

struct Setup {
    _dir: tempfile::TempDir,
    library: Library,
    profile: String,
    row: ModRow,
    instance: PathBuf,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let instance = common::make_mo2(dir.path());
    let modlist = instance.join("profiles/Default/modlist.txt");
    let text = std::fs::read_to_string(&modlist).unwrap();
    std::fs::write(&modlist, format!("{text}*Unmanaged: Fixture\n")).unwrap();
    let library = create(dir.path());
    let preview = inspect(&instance, &CancelToken::new(), &BTreeMap::new()).unwrap();
    library.import_mo2(&preview, None, false, &none()).unwrap();
    let profile = library
        .profiles()
        .unwrap()
        .into_iter()
        .find(|p| p.name == "Default")
        .unwrap()
        .id;
    let row = library
        .rows(&profile)
        .unwrap()
        .into_iter()
        .find(|r| r.name == "Base")
        .unwrap();
    Setup {
        _dir: dir,
        library,
        profile,
        row,
        instance,
    }
}

fn kind(s: &Setup, id: &str) -> String {
    s.library
        .rows(&s.profile)
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap()
        .kind
}

fn swap_case_keeping_time(path: &Path) {
    let modified = std::fs::metadata(path).unwrap().modified().unwrap();
    let swapped: Vec<u8> = std::fs::read(path)
        .unwrap()
        .into_iter()
        .map(|b| b ^ 0x20)
        .collect();
    std::fs::write(path, swapped).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

#[test]
fn reviewed_copy_preserves_identity_all_profiles_complete_folder_and_origin() {
    let s = setup();
    let source = PathBuf::from(&s.row.source);
    write_folder(
        &source,
        &[
            ("fomod/script.cs", "inert fixture"),
            ("disabled.txt.mohidden", "preserve hidden"),
        ],
    );
    std::fs::create_dir_all(source.join("empty/nested")).unwrap();
    s.library
        .customize(
            &s.profile,
            &s.row.id,
            &ModChange {
                group: Some("Custom/Files".into()),
                tags: Some("favorite".into()),
                notes: Some("preserve".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let find = |id: &str| -> ModRow {
        s.library
            .rows(id)
            .unwrap()
            .into_iter()
            .find(|m| m.id == s.row.id)
            .unwrap()
    };
    let before: Vec<_> = s
        .library
        .profiles()
        .unwrap()
        .into_iter()
        .map(|p| (p.id.clone(), find(&p.id)))
        .collect();
    let original = digest(&source);
    let review = s
        .library
        .review_migration(&[s.row.id.clone(), s.row.id.clone()], &none())
        .unwrap();
    assert!(review.sources.len() == 1 && review.sources[0].profiles.len() == 2);
    assert!(review.required > review.bytes && review.free > review.required);
    let seen = Mutex::new(Vec::new());
    let progress = |fraction: Option<f64>, _: &str| {
        if let Some(fraction) = fraction {
            seen.lock().unwrap().push(fraction);
        }
    };
    let cancel = CancelToken::new();
    let reporting = Op {
        cancel: &cancel,
        progress: &progress,
        checkpoint: &NoCheckpoint,
    };
    assert_eq!(
        s.library.migrate(&review, &reporting).unwrap(),
        vec![s.row.id.clone()]
    );
    let seen = seen.into_inner().unwrap();
    assert!(!seen.is_empty() && seen.iter().cloned().fold(0., f64::max) == 1.);
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
    let destination = s.library.root().join("mods").join(&s.row.id);
    assert_eq!(digest(&destination), original);
    assert_eq!(digest(&source), original);
    assert!(destination.join("empty/nested").is_dir());
    for (id, old) in &before {
        let current = find(id);
        assert!(current.kind == "owned" && current.source == destination.to_string_lossy());
        assert_eq!(
            (current.priority, &current.group, current.enabled, &current.tags, &current.notes),
            (old.priority, &old.group, old.enabled, &old.tags, &old.notes)
        );
    }
    let origin = &s.library.origins().unwrap()[&s.row.id];
    assert_eq!(origin.source, s.row.source);
    assert!(!origin.identity.is_empty());
    let preview = inspect(&s.instance, &CancelToken::new(), &BTreeMap::new()).unwrap();
    assert_eq!(s.library.import_mo2(&preview, None, false, &none()).unwrap().imported, 0);
    assert_eq!(kind(&s, &s.row.id), "owned");
    let operation = s
        .library
        .uninstall(&s.library.review_owned(&s.row.id, &none()).unwrap(), &none())
        .unwrap();
    s.library.restore(&operation, None, None, &none()).unwrap();
    assert_eq!(digest(&source), original);
    assert_eq!(s.library.origins().unwrap()[&s.row.id].source, s.row.source);
    assert_eq!(digest(&destination), original);
}

#[test]
fn stale_review_is_refused_before_copy() {
    for change in ["bytes", "directory", "metadata", "profile"] {
        let s = setup();
        let review = s.library.review_migration(&[s.row.id.clone()], &none()).unwrap();
        match change {
            "bytes" => swap_case_keeping_time(&Path::new(&s.row.source).join("textures/shared.txt")),
            "directory" => std::fs::create_dir(Path::new(&s.row.source).join("new-empty")).unwrap(),
            "metadata" => s
                .library
                .customize(
                    &s.profile,
                    &s.row.id,
                    &ModChange {
                        notes: Some("changed".into()),
                        ..Default::default()
                    },
                )
                .unwrap(),
            _ => {
                s.library
                    .create_profile("New reference", &s.profile, "", &none())
                    .unwrap();
            }
        }
        let error = s.library.migrate(&review, &none()).unwrap_err();
        assert!(
            matches!(error, Error::MigrationInterrupted { .. })
                && error.to_string().contains("changed after review"),
            "{change}: {error}"
        );
        assert!(!s.library.root().join("mods").join(&s.row.id).exists());
        assert_eq!(kind(&s, &s.row.id), "external");
    }
}

#[test]
fn low_space_and_occupied_destination_do_not_touch_sources_or_destination() {
    let s = setup();
    let mut review = s.library.review_migration(&[s.row.id.clone()], &none()).unwrap();
    let original = digest(Path::new(&s.row.source));
    let reviewed = review.clone();
    review.required = u64::MAX;
    assert!(message(s.library.migrate(&review, &none())).contains("Insufficient free space"));
    assert_eq!(
        std::fs::read_dir(s.library.root().join(".transactions")).unwrap().count(),
        0
    );
    let destination = s.library.root().join("mods").join(&s.row.id);
    write_folder(&destination, &[("unrelated.txt", "retain")]);
    let error = s.library.migrate(&reviewed, &none()).unwrap_err();
    assert!(matches!(error, Error::MigrationInterrupted { .. }));
    assert!(error.to_string().contains("occupied"), "{error}");
    assert_eq!(std::fs::read_to_string(destination.join("unrelated.txt")).unwrap(), "retain");
    assert_eq!(digest(Path::new(&s.row.source)), original);
}

#[test]
fn forged_review_fields_cannot_redirect_copy_or_create_escaping_directories() {
    for field in ["directories", "source"] {
        let s = setup();
        let mut review = s.library.review_migration(&[s.row.id.clone()], &none()).unwrap();
        let unrelated = s._dir.path().join("unrelated");
        std::fs::create_dir(&unrelated).unwrap();
        if field == "directories" {
            review.sources[0].directories = vec!["../escape".into()];
        } else {
            review.sources[0].source = unrelated.to_string_lossy().into_owned();
        }
        let error = s.library.migrate(&review, &none()).unwrap_err();
        assert!(
            matches!(error, Error::MigrationInterrupted { .. })
                && error.to_string().contains("changed after review"),
            "{field}: {error}"
        );
        assert!(!s.library.root().join("escape").exists());
        assert!(s.library.origins().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(s.library.root().join("mods")).unwrap().count(), 0);
    }
}

#[test]
fn source_same_signature_change_during_copy_is_detected_and_rolled_back() {
    let s = setup();
    let review = s.library.review_migration(&[s.row.id.clone()], &none()).unwrap();
    let file = PathBuf::from(&s.row.source).join("textures/shared.txt");
    let alter = At("transactions.journal", || swap_case_keeping_time(&file));
    let cancel = CancelToken::new();
    let error = s.library.migrate(&review, &op(&cancel, &alter)).unwrap_err();
    assert!(
        matches!(error, Error::MigrationInterrupted { .. })
            && error.to_string().contains("bytes changed"),
        "{error}"
    );
    assert_eq!(kind(&s, &s.row.id), "external");
    assert!(s.library.origins().unwrap().is_empty());
    assert!(!s.library.root().join("mods").join(&s.row.id).exists());
    assert!(std::fs::read_dir(s.library.root().join(".history")).unwrap().next().is_some());
}

#[test]
fn late_cancel_rolls_back_only_owned_copy() {
    for seam in ["prepared", "placed", "before-commit"] {
        let s = setup();
        let review = s.library.review_migration(&[s.row.id.clone()], &none()).unwrap();
        let original = digest(Path::new(&s.row.source));
        let cancel = CancelToken::new();
        let checkpoint = CancelAt(
            match seam {
                "prepared" => "transactions.prepared",
                "placed" => "transactions.placed",
                _ => "transactions.before-commit",
            },
            &cancel,
        );
        let error = s.library.migrate(&review, &op(&cancel, &checkpoint)).unwrap_err();
        assert!(matches!(error, Error::MigrationCancelled { .. }), "{seam}: {error}");
        assert_eq!(kind(&s, &s.row.id), "external");
        assert_eq!(digest(Path::new(&s.row.source)), original);
        assert!(s.library.origins().unwrap().is_empty());
        assert!(!s.library.root().join("mods").join(&s.row.id).exists());
        assert!(Library::open(s.library.root(), false).unwrap().1.is_empty());
    }
}

#[test]
fn batch_cancel_retains_completed_copy_and_leaves_remaining_sources_external() {
    let s = setup();
    let rows: Vec<_> = s
        .library
        .rows(&s.profile)
        .unwrap()
        .into_iter()
        .filter(|r| r.kind == "external")
        .collect();
    let original: Vec<_> = rows.iter().map(|r| digest(Path::new(&r.source))).collect();
    let ids: Vec<_> = rows.iter().map(|r| r.id.clone()).collect();
    let review = s.library.review_migration(&ids, &none()).unwrap();
    let cancel = CancelToken::new();
    let checkpoint = CancelAt("transactions.committed", &cancel);
    let error = s.library.migrate(&review, &op(&cancel, &checkpoint)).unwrap_err();
    match &error {
        Error::MigrationCancelled { completed, .. } => assert_eq!(completed.len(), 1),
        other => panic!("{other}"),
    }
    assert_eq!(kind(&s, &rows[0].id), "owned");
    assert_eq!(kind(&s, &rows[1].id), "external");
    let after: Vec<_> = rows.iter().map(|r| digest(Path::new(&r.source))).collect();
    assert_eq!(after, original);
}

#[cfg(windows)]
#[test]
fn unmanaged_and_nested_link_sources_are_not_migrated() {
    let s = setup();
    assert!(s.library.rows(&s.profile).unwrap().iter().all(|r| r.kind != "foreign"));
    assert_eq!(count(&s.library, "SELECT COUNT(*) FROM mods WHERE kind='foreign'"), 0);
    let target = s._dir.path().join("nested target");
    std::fs::create_dir(&target).unwrap();
    let link = Path::new(&s.row.source).join("nested");
    junction(&link, &target);
    let error = message(s.library.review_migration(&[s.row.id.clone()], &none()));
    std::fs::remove_dir(&link).unwrap();
    assert!(error.contains("reparse"), "{error}");
}

#[test]
#[ignore = "spawns the test binary and terminates it; run with --ignored"]
fn actual_process_exit_migration_recovers_without_mutating_source() {
    for checkpoint in ["journal", "prepared", "placed", "before-commit", "committed"] {
        let s = setup();
        let original = digest(Path::new(&s.row.source));
        let request = serde_json::json!({"library": s.library.root(), "operation": "migrate",
            "mod_id": s.row.id, "checkpoint": checkpoint});
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "reference_migration_crash_worker", "--test-threads=1"])
            .env("REFERENCE_MIGRATION_CRASH", request.to_string())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(91), "{checkpoint}: {}", String::from_utf8_lossy(&output.stdout));
        let (recovered, report) = Library::open(s.library.root(), false).unwrap();
        let current = recovered
            .rows(&s.profile)
            .unwrap()
            .into_iter()
            .find(|r| r.id == s.row.id)
            .unwrap();
        let committed = checkpoint == "committed";
        assert_eq!(current.kind, if committed { "owned" } else { "external" });
        assert_eq!(!recovered.origins().unwrap().is_empty(), committed);
        assert_eq!(digest(Path::new(&s.row.source)), original);
        assert!(!report.is_empty());
        assert!(Library::open(s.library.root(), false).unwrap().1.is_empty());
    }
}

struct ExitAt(String);

impl mod_manager::op::Checkpoint for ExitAt {
    fn hit(&self, name: &str) -> mod_manager::error::Result<()> {
        if name == self.0 {
            std::process::exit(91);
        }
        Ok(())
    }
}

#[test]
#[ignore = "worker for the process-exit test"]
fn reference_migration_crash_worker() {
    let Ok(request) = std::env::var("REFERENCE_MIGRATION_CRASH") else {
        return;
    };
    let args: serde_json::Value = serde_json::from_str(&request).unwrap();
    let text = |key: &str| args[key].as_str().unwrap().to_string();
    let (library, _) = Library::open(text("library"), false).unwrap();
    let exit = ExitAt(format!("transactions.{}", text("checkpoint")));
    let cancel = CancelToken::new();
    let review = library.review_migration(&[text("mod_id")], &none()).unwrap();
    library.migrate(&review, &op(&cancel, &exit)).unwrap();
}
