mod common;

use mod_manager::db::{Db, records};
use mod_manager::error::Error;
use mod_manager::fs::{self, FileTree};
use mod_manager::keys::transaction_key;
use mod_manager::lease::FileLease;

#[test]
fn file_lease_shared_readers_exclude_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("library.lock");
    let a = FileLease::acquire(&path, true).unwrap();
    let b = FileLease::acquire(&path, true).unwrap();
    let busy = FileLease::acquire(&path, false).err().unwrap();
    assert_eq!(
        busy.to_string(),
        "Another operation owns this library or profile. Wait for it to finish before retrying."
    );
    drop((a, b));
    FileLease::acquire(&path, false).unwrap();
}

#[test]
fn transaction_key_rules() {
    assert!(transaction_key(&"a1".repeat(16)).is_ok());
    for bad in ["", "ABCDEF", &"g".repeat(32), &"a".repeat(31)] {
        assert_eq!(
            transaction_key(bad).unwrap_err().to_string(),
            "Invalid owned transaction identifier."
        );
    }
}

#[test]
fn path_rules_match_the_baseline() {
    assert_eq!(fs::relative_path("meshes\\thing.nif/", false).unwrap(), "meshes/thing.nif");
    for bad in ["../x", "a/CON.txt", "a:b", "trail.", ""] {
        assert!(fs::relative_path(bad, false).is_err(), "{bad}");
    }
    assert_eq!(fs::relative_path("", true).unwrap(), "");
    assert_eq!(
        fs::windows_arguments(r#"-x "a b" "" α"#).unwrap(),
        vec!["-x", "a b", "", "α"]
    );
    assert!(fs::windows_arguments("\"open").is_err());
}

#[test]
fn file_tree_walks_files_and_collects_directories() {
    let dir = tempfile::tempdir().unwrap();
    let package = common::make_package(dir.path(), false);
    let tree = FileTree::new(&package).unwrap().collect_directories(10);
    let mut tree = tree;
    let mut names: Vec<String> = tree.by_ref().map(|entry| entry.unwrap().0).collect();
    names.sort();
    assert_eq!(names.len(), 8);
    assert!(names.contains(&"fomod/ModuleConfig.xml".to_string()));
    let directories = tree.directories().unwrap();
    assert!(directories.contains("fomod") && directories.contains("high"));
}

#[test]
fn snapshot_directory_copies_and_refuses_nesting() {
    let dir = tempfile::tempdir().unwrap();
    let package = common::make_package(dir.path(), false);
    let copy = dir.path().join("copy");
    fs::snapshot_directory(&package, &copy).unwrap();
    assert_eq!(std::fs::read(copy.join("high/extra.txt")).unwrap(), b"extra");
    assert!(fs::snapshot_directory(&package, &package.join("inner")).is_err());
}

#[test]
fn db_transaction_commits_on_ok_and_rolls_back_on_err() {
    let library = common::TempLibrary::new();
    let mut db = Db::open(&library.root().join("t.sqlite3"), false).unwrap();
    db.conn().execute_batch("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT)").unwrap();
    db.transaction(|tx| Ok(tx.execute("INSERT INTO t VALUES (1,'x')", [])?)).unwrap();
    let failed: Result<(), _> = db.transaction(|tx| {
        tx.execute("INSERT INTO t VALUES (2,'y')", [])?;
        Err(Error::invalid("stop"))
    });
    assert!(failed.is_err());
    let rows = records(db.conn(), "SELECT * FROM t", []).unwrap();
    assert_eq!(rows, vec![serde_json::json!({"a": 1, "b": "x"})]);
}
