#![allow(dead_code)]

use crate::library_support::*;
use mod_manager::library::Library;
use mod_manager::library_runtime::RecoveryEntry;
use mod_manager::op::Op;
use mod_manager::transactions::HistoryEntry;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Relative path -> bytes of every file below `path`.
pub fn files(path: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, directory: &Path, into: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, into);
            } else {
                into.insert(
                    path.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    std::fs::read(&path).unwrap(),
                );
            }
        }
    }
    let mut result = BTreeMap::new();
    if path.is_dir() {
        walk(path, path, &mut result);
    }
    result
}

pub fn messages(report: &[RecoveryEntry]) -> Vec<String> {
    report
        .iter()
        .filter_map(|entry| match entry {
            RecoveryEntry::Message(text) => Some(text.clone()),
            RecoveryEntry::Record(_) => None,
        })
        .collect()
}

pub fn reopen_report(library: &Library) -> Vec<String> {
    messages(&Library::open(library.root(), false).unwrap().1)
}

pub fn entries(path: &Path) -> Vec<PathBuf> {
    if !path.exists() {
        return Vec::new();
    }
    std::fs::read_dir(path)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect()
}

/// An owned mod reinstalled once, so one recovery backup (with an empty nested folder) exists.
pub fn history_fixture() -> (Owned, HistoryEntry) {
    let o = setup_owned();
    std::fs::create_dir_all(o.library.root().join("mods").join(&o.mod_id).join("empty/nested"))
        .unwrap();
    let package = open_package(&o.replacement);
    let plan = plain_plan(&package);
    let review = o.library.review_owned(&o.mod_id, &none()).unwrap();
    o.library
        .reinstall(&review, &package, &plan, &Default::default(), &none())
        .unwrap();
    drop(package);
    let entry = o.library.history().unwrap().remove(0);
    (o, entry)
}

fn pascal(value: &str) -> Vec<u8> {
    let mut bytes = (value.len() as u16).to_le_bytes().to_vec();
    bytes.extend(value.as_bytes());
    bytes
}

/// A minimal Fallout 4 save.
pub fn save_fixture(path: &Path) {
    let mut fields = [11u32.to_le_bytes(), 7u32.to_le_bytes()].concat();
    fields.extend(pascal("Fixture Character"));
    fields.extend(42u32.to_le_bytes());
    fields.extend(pascal("Fixture Settlement"));
    fields.extend(pascal("01.02.03"));
    fields.extend(pascal("HumanRace"));
    fields.extend(0u16.to_le_bytes());
    fields.extend(1f32.to_le_bytes());
    fields.extend(2f32.to_le_bytes());
    fields.extend(133000000000000000u64.to_le_bytes());
    let mut file = b"FO4_SAVEGAME".to_vec();
    file.extend((fields.len() as u32).to_le_bytes());
    file.extend(fields);
    file.extend(b"generated inert body");
    std::fs::write(path, file).unwrap();
}

pub struct Saves {
    pub dir: tempfile::TempDir,
    pub library: Library,
    pub profile: String,
    pub other: String,
    pub path: PathBuf,
}

/// Two Fallout 4 profiles; the first has `Fixture.fos` and its `.f4se` companion.
pub fn saves_fixture() -> Saves {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let profile = library.create_profile("Main", "", "", &none()).unwrap().id;
    execute(
        &library,
        &format!("UPDATE profiles SET files='{{\"_modbox_game\":\"Fallout 4\"}}' WHERE id='{profile}'"),
    );
    let other = library.create_profile("Other", &profile, "", &none()).unwrap().id;
    let root = library
        .root()
        .join("runtime")
        .join("profiles")
        .join(&profile)
        .join("saves");
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("Fixture.fos");
    save_fixture(&path);
    std::fs::write(path.with_extension("f4se"), b"generated extender companion").unwrap();
    Saves {
        dir,
        library,
        profile,
        other,
        path,
    }
}

pub fn inventory(library: &Library, profile: &str) -> mod_manager::saves::Index {
    let root = mod_manager::saves::owned_root(library.root(), profile).unwrap();
    mod_manager::saves::inventory(profile, "fallout4", &root, false, &Op::none()).unwrap()
}
