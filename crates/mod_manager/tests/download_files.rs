#[path = "library_support/mod.rs"]
mod support;

use mod_manager::download_files;
use mod_manager::library::Library;
use std::path::{Path, PathBuf};

fn seeded(dir: &Path) -> (Library, PathBuf) {
    let library = support::create(dir);
    let folder = library.root().join("downloads/job");
    std::fs::create_dir_all(&folder).unwrap();
    let archive = folder.join("mod.zip");
    std::fs::write(&archive, b"zip").unwrap();
    std::fs::write(download_files::meta_path(&archive), "[General]\r\nmodID=1\r\n").unwrap();
    library
        .db(|db| {
            db.immediate(|tx| {
                tx.execute(
                    "INSERT INTO downloads VALUES (?,?,?,?,?,?)",
                    rusqlite::params!["fallout4", 1, 2, archive.to_string_lossy(), "1.0", "abc"],
                )?;
                Ok(())
            })
        })
        .unwrap();
    (library, archive)
}

#[test]
fn delete_removes_archive_meta_and_record() {
    let dir = tempfile::tempdir().unwrap();
    let (library, archive) = seeded(dir.path());
    download_files::delete(&library, &archive).unwrap();
    assert!(!archive.exists() && !download_files::meta_path(&archive).exists());
    assert!(library.downloads().unwrap().is_empty());
}

#[test]
fn delete_and_hide_reject_paths_outside_downloads() {
    let dir = tempfile::tempdir().unwrap();
    let (library, _) = seeded(dir.path());
    let outside = dir.path().join("outside.zip");
    std::fs::write(&outside, b"x").unwrap();
    assert!(download_files::delete(&library, &outside).is_err());
    assert!(download_files::set_hidden(library.root(), &outside, true).is_err());
    let sneaky = library.root().join("downloads/job/../../../outside.zip");
    assert!(download_files::delete(&library, &sneaky).is_err());
    assert!(outside.exists());
}
