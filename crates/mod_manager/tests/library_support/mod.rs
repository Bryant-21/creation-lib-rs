#![allow(dead_code)]

use mod_manager::error::{Error, Result};
use mod_manager::library::Library;
use mod_manager::op::{CancelToken, Checkpoint, NoProgress, Op};
use mod_manager::package::{DEFAULT_LIMITS, Package};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn create(directory: &Path) -> Library {
    Library::open(directory.join("library"), true).unwrap().0
}

pub fn reopen(library: &Library) -> (Library, usize) {
    let (reopened, report) = Library::open(library.root(), false).unwrap();
    (reopened, report.len())
}

pub fn message<T>(result: Result<T>) -> String {
    result.err().expect("expected an error").to_string()
}

/// Fails with an I/O error when the named seam is reached.
pub struct FailAt(pub &'static str);

impl Checkpoint for FailAt {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.0 {
            return Err(Error::Io(std::io::Error::other("fixture failure")));
        }
        Ok(())
    }
}

pub struct CancelAt<'a>(pub &'static str, pub &'a CancelToken);

impl Checkpoint for CancelAt<'_> {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.0 {
            self.1.cancel();
        }
        Ok(())
    }
}

pub struct At<F: Fn() + Sync>(pub &'static str, pub F);

impl<F: Fn() + Sync> Checkpoint for At<F> {
    fn hit(&self, name: &str) -> Result<()> {
        if name == self.0 {
            (self.1)();
        }
        Ok(())
    }
}

pub fn op<'a>(cancel: &'a CancelToken, checkpoint: &'a dyn Checkpoint) -> Op<'a> {
    Op {
        cancel,
        progress: &NoProgress,
        checkpoint,
    }
}

pub fn with_checkpoint<T>(checkpoint: &dyn Checkpoint, body: impl FnOnce(&Op) -> T) -> T {
    let cancel = CancelToken::new();
    body(&op(&cancel, checkpoint))
}

pub fn none() -> Op<'static> {
    Op::none()
}

/// Relative path -> SHA-256 of every file below `root`.
pub fn digest(root: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, directory: &Path, into: &mut BTreeMap<String, String>) {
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
                    format!("{:x}", Sha256::digest(std::fs::read(&path).unwrap())),
                );
            }
        }
    }
    let mut result = BTreeMap::new();
    walk(root, root, &mut result);
    result
}

pub fn open_package(path: &Path) -> Package {
    Package::open(path, &CancelToken::new(), &DEFAULT_LIMITS, true).unwrap()
}

pub fn plain_plan(package: &Package) -> BTreeMap<String, String> {
    package.plain_plan("", &CancelToken::new(), false).unwrap()
}

/// Installs a folder as an owned mod with the default options.
pub fn install_folder(library: &Library, folder: &Path, name: &str, profile: &str) -> String {
    let package = open_package(folder);
    let plan = plain_plan(&package);
    library
        .install(&package, &plan, name, profile, &Default::default(), &none())
        .unwrap()
}

pub fn write_folder(path: &Path, files: &[(&str, &str)]) -> PathBuf {
    std::fs::create_dir_all(path).unwrap();
    for (name, text) in files {
        let file = path.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    path.to_path_buf()
}

pub struct Owned {
    pub dir: tempfile::TempDir,
    pub library: Library,
    pub profile: String,
    pub mod_id: String,
    pub replacement: PathBuf,
}

/// A library with profile "Main" and one owned mod ("Fixture": `file.txt` = "original").
pub fn setup_owned() -> Owned {
    let dir = tempfile::tempdir().unwrap();
    let library = create(dir.path());
    let profile = library
        .create_profile("Main", "", "", &none())
        .unwrap()
        .id;
    let original = write_folder(&dir.path().join("original"), &[("file.txt", "original")]);
    let mod_id = install_folder(&library, &original, "Fixture", &profile);
    let replacement = write_folder(
        &dir.path().join("replacement"),
        &[("file.txt", "replacement"), ("extra.txt", "extra")],
    );
    Owned {
        dir,
        library,
        profile,
        mod_id,
        replacement,
    }
}

#[cfg(windows)]
pub fn junction(link: &Path, target: &Path) {
    let normalized = |path: &Path| path.components().collect::<PathBuf>();
    let output = std::process::Command::new("cmd.exe")
        .args(["/c", "mklink", "/J"])
        .arg(normalized(link))
        .arg(normalized(target))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

pub fn execute(library: &Library, sql: &str) {
    library
        .db(|db| Ok(db.conn().execute_batch(sql)?))
        .unwrap();
}

pub fn count(library: &Library, sql: &str) -> i64 {
    library
        .db(|db| Ok(db.conn().query_row(sql, [], |r| r.get::<_, i64>(0))?))
        .unwrap()
}
