#[path = "db_support/mod.rs"]
mod support;

mod encoding {
    pub fn parse_json(text: &str) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::from_str(text)
    }
}
use mod_manager::error::Result;
use mod_manager::executables::records;
use mod_manager::instances::{create, validate_root};
use mod_manager::op::{CancelToken, NoCheckpoint, NoProgress, Op};
use serde_json::Value;
use std::path::{Path, PathBuf};
use support::atomically;

fn message<T>(result: Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

fn fake_game(parent: &Path, with_loader: bool) -> PathBuf {
    let root = parent.join("Fallout 4");
    std::fs::create_dir_all(root.join("Data")).unwrap();
    std::fs::write(root.join("Fallout4.exe"), b"MZ").unwrap();
    if with_loader {
        std::fs::write(root.join("f4se_loader.exe"), b"MZ").unwrap();
    }
    root
}

#[test]
fn root_validation_rejects_overlap_and_missing_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = fake_game(dir.path(), false);
    let library = dir.path().join("library");
    let (found, resolved) = validate_root("fo4", &root, &library).unwrap();
    assert_eq!(
        (found.id.as_str(), resolved.ends_with("Fallout 4")),
        ("fo4", true)
    );
    assert!(
        message(validate_root("fo4", &root.join("Data"), &library))
            .contains("containing Fallout4.exe and Data")
    );
    assert!(
        message(validate_root("fo4", &root, &root.join("library"))).contains("must be separate")
    );
    assert!(
        message(validate_root("fo4", &dir.path().to_path_buf(), &root))
            .contains("must be separate")
    );
    assert!(message(validate_root("fo4", Path::new("relative"), &library)).contains("absolute"));
    assert!(
        message(validate_root(
            "fo4",
            Path::new(r"\\server\share\Game"),
            &library
        ))
        .contains("absolute")
    );
}

#[test]
fn create_is_repeatable_and_seeds_profile_and_executables() {
    let dir = tempfile::tempdir().unwrap();
    let root = fake_game(dir.path(), true);
    std::fs::write(
        root.join("Fallout4_default.ini"),
        "[General]\nsLanguage=EN\n",
    )
    .unwrap();
    let library = dir.path().join("library");
    let (_keep, db) = support::library();
    let conn = db.conn();
    let profile = atomically(conn, |c| {
        create(c, &library, "fo4", &root, "Default", &Op::none())
    })
    .unwrap();
    let files: String = conn
        .query_row("SELECT files FROM profiles WHERE id=?", [&profile], |r| {
            r.get(0)
        })
        .unwrap();
    let files = encoding::parse_json(&files).unwrap();
    assert_eq!(files["_modbox_game"], "Fallout 4");
    assert_eq!(files["Fallout4.ini"], "[General]\nsLanguage=EN\n");
    assert_eq!(
        files["Fallout4Custom.ini"],
        "[Archive]\nbInvalidateOlderFiles=1\nsResourceDataDirsFinal=\n"
    );
    let minimal = encoding::parse_json(files["_modbox_minimal_inis"].as_str().unwrap()).unwrap();
    assert_eq!(minimal, Value::from(vec!["Fallout4Prefs.ini"]));
    let instance = files["_modbox_instance_id"].as_str().unwrap();
    let titles: Vec<_> = records(conn, instance)
        .unwrap()
        .into_iter()
        .map(|e| e.title)
        .collect();
    assert_eq!(titles, ["F4SE", "Fallout 4"]);

    let again = atomically(conn, |c| {
        create(c, &library, "fo4", &root, "Other", &Op::none())
    })
    .unwrap();
    assert_eq!(again, profile);
    let count: i64 = conn
        .query_row("SELECT count(*) FROM profiles", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn cancelled_or_invalid_creation_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let root = fake_game(dir.path(), false);
    let library = dir.path().join("library");
    let (_keep, db) = support::library();
    let conn = db.conn();
    let cancel = CancelToken::new();
    cancel.cancel();
    let op = Op {
        cancel: &cancel,
        progress: &NoProgress,
        checkpoint: &NoCheckpoint,
    };
    assert!(
        message(atomically(conn, |c| create(
            c, &library, "fo4", &root, "Default", &op
        )))
        .contains("cancelled")
    );
    assert!(
        message(create(
            conn,
            &library,
            "fo4",
            &root,
            "bad\u{1}",
            &Op::none()
        ))
        .contains("short name")
    );
    std::fs::write(root.join("Fallout4_default.ini"), "[a]\nsTestFile1=x.esp\n").unwrap();
    assert!(
        message(atomically(conn, |c| create(
            c,
            &library,
            "fo4",
            &root,
            "Default",
            &Op::none()
        )))
        .contains("sTestFile")
    );
    for table in ["profiles", "instances", "executables"] {
        let count: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
}
