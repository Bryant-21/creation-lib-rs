//! A game's archives mounted at its extracted-tree path, so conversions can run without extracting.
//! Callers keep building `<extracted>/meshes/...` paths and do their IO through these functions: a real
//! file at that path wins, otherwise the bytes come from the mounted [`Source`]. Paths outside every
//! mount go straight to the file system.

use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

/// Initial bytes for format probes and an optional producer of the remaining extracted bytes.
pub struct CopySource {
    pub prefix: Vec<u8>,
    pub size: u64,
    pub body: Option<Box<dyn FnOnce(&mut dyn Write) -> io::Result<()>>>,
}

impl CopySource {
    fn from_reader(mut reader: impl Read + 'static, size: u64, len: usize) -> io::Result<Self> {
        let mut prefix = Vec::with_capacity(len);
        (&mut reader).take(len as u64).read_to_end(&mut prefix)?;
        Ok(Self {
            prefix,
            size,
            body: Some(Box::new(move |out| io::copy(&mut reader, out).map(|_| ()))),
        })
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self { size: bytes.len() as u64, prefix: bytes, body: None }
    }

    pub fn into_bytes(self) -> io::Result<Vec<u8>> {
        let mut bytes = self.prefix;
        if let Some(body) = self.body {
            body(&mut bytes)?;
        }
        Ok(bytes)
    }

    pub fn write_to(self, out: &mut dyn Write) -> io::Result<()> {
        out.write_all(&self.prefix)?;
        if let Some(body) = self.body {
            body(out)?;
        }
        Ok(())
    }
}

/// Archived files keyed by lowercase `a/b/c.ext` relative keys.
pub trait Source: Send + Sync {
    fn read(&self, key: &str) -> io::Result<Vec<u8>>;
    fn has_file(&self, key: &str) -> bool;
    /// Whether any file lives under `key/` (`""` = the root).
    fn has_dir(&self, key: &str) -> bool;
    /// Every file under the key prefix `prefix` (`""` or `dir/`) by its original-case relative path
    /// (what an extraction would have written), in key order. ASCII lowercasing keeps byte offsets,
    /// so `&name[prefix.len()..]` is the part below the prefix.
    fn keys_under(&self, prefix: &str) -> Vec<&str>;
    /// The file's extracted size; sources with an index answer without reading it.
    fn size(&self, key: &str) -> io::Result<u64> {
        self.read(key).map(|bytes| bytes.len() as u64)
    }
    /// When the file last changed (an archive's own time for its members).
    fn modified(&self, _key: &str) -> io::Result<std::time::SystemTime> {
        Ok(std::time::SystemTime::UNIX_EPOCH)
    }
    fn read_head(&self, key: &str, len: usize) -> io::Result<Vec<u8>> {
        let mut bytes = self.read(key)?;
        bytes.truncate(len);
        Ok(bytes)
    }
}

struct Mount {
    root_key: String,
    source: Arc<dyn Source>,
}

static MOUNTS: LazyLock<RwLock<Vec<Mount>>> = LazyLock::new(|| RwLock::new(Vec::new()));

pub fn key_of(path: &str) -> String {
    let key = path.replace('\\', "/").trim_start_matches("./").trim_matches('/').to_ascii_lowercase();
    if key.contains("..") { fold_parents(&key) } else { key }
}

/// Folds `..` as the OS does for a real path: behaviors name shared clips as `..\SharedKillMoves\...`.
fn fold_parents(key: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in key.split('/') {
        if part == ".." && parts.last().is_some_and(|last| *last != "..") {
            parts.pop();
        } else {
            parts.push(part);
        }
    }
    parts.join("/")
}

fn dir_prefix(key: &str) -> String {
    if key.is_empty() { String::new() } else { format!("{key}/") }
}

/// Mounts `source` at `root` until the guard drops; a mount at the same root replaces the old one.
pub fn mount(root: &Path, source: Arc<dyn Source>) -> MountGuard {
    let root_key = key_of(&root.to_string_lossy());
    let mut mounts = MOUNTS.write().unwrap_or_else(|e| e.into_inner());
    mounts.retain(|m| m.root_key != root_key);
    mounts.push(Mount { root_key: root_key.clone(), source: source.clone() });
    MountGuard { root_key, source }
}

pub struct MountGuard {
    root_key: String,
    source: Arc<dyn Source>,
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        let mut mounts = MOUNTS.write().unwrap_or_else(|e| e.into_inner());
        mounts.retain(|m| !(m.root_key == self.root_key && Arc::ptr_eq(&m.source, &self.source)));
    }
}

pub fn is_mounted(path: &Path) -> bool {
    lookup(path).is_some()
}

/// A physical directory walk can bypass the VFS only if no mount covers or lies inside its tree.
pub fn overlaps_mount(path: &Path) -> bool {
    let mounts = MOUNTS.read().unwrap_or_else(|e| e.into_inner());
    if mounts.is_empty() {
        return false;
    }
    let key = key_of(&path.to_string_lossy());
    let key = Path::new(&key);
    key == Path::new(".") || mounts.iter().any(|mount| {
        let root = Path::new(&mount.root_key);
        key.starts_with(root) || root.starts_with(key)
    })
}

fn lookup(path: &Path) -> Option<(Arc<dyn Source>, String)> {
    let mounts = MOUNTS.read().unwrap_or_else(|e| e.into_inner());
    if mounts.is_empty() {
        return None;
    }
    let key = key_of(&path.to_string_lossy());
    mounts.iter().find_map(|m| {
        let rest = key.strip_prefix(&m.root_key)?;
        let rel = if rest.is_empty() { "" } else { rest.strip_prefix('/')? };
        Some((m.source.clone(), rel.to_owned()))
    })
}

pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    match std::fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => match lookup(path) {
            Some((source, key)) if source.has_file(&key) => source.read(&key),
            _ => Err(error),
        },
        result => result,
    }
}

/// Up to `len` bytes from the start of the file, for header probes. An archived file may answer with
/// fewer when more would cost decompressing all of it: an archived texture answers with its DDS
/// header alone.
pub fn read_head(path: impl AsRef<Path>, len: usize) -> io::Result<Vec<u8>> {
    use io::Read;
    let path = path.as_ref();
    match std::fs::File::open(path) {
        Ok(file) => {
            let mut bytes = Vec::with_capacity(len);
            file.take(len as u64).read_to_end(&mut bytes)?;
            Ok(bytes)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => match lookup(path) {
            Some((source, key)) if source.has_file(&key) => source.read_head(&key, len),
            _ => Err(error),
        },
        Err(error) => Err(error),
    }
}

/// Loose files at or above `stream_from` stream after the prefix. Mounted members are buffered.
pub fn open_copy(path: &Path, len: usize, stream_from: u64) -> io::Result<CopySource> {
    match std::fs::File::open(path) {
        Ok(mut file) => {
            let size = file.metadata()?.len();
            if size < stream_from {
                let mut bytes = Vec::with_capacity(size as usize);
                file.read_to_end(&mut bytes)?;
                return Ok(CopySource::from_bytes(bytes));
            }
            CopySource::from_reader(file, size, len)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => match lookup(path) {
            Some((source, key)) if source.has_file(&key) => source.read(&key).map(CopySource::from_bytes),
            _ => Err(error),
        },
        Err(error) => Err(error),
    }
}

/// A real file, or an archived file's bytes in memory.
pub enum SourceFile {
    Disk(std::fs::File),
    Archived(io::Cursor<Vec<u8>>),
}

impl SourceFile {
    pub fn len(&self) -> io::Result<u64> {
        match self {
            Self::Disk(file) => file.metadata().map(|m| m.len()),
            Self::Archived(cursor) => Ok(cursor.get_ref().len() as u64),
        }
    }
}

impl io::Read for SourceFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Disk(file) => file.read(buf),
            Self::Archived(cursor) => cursor.read(buf),
        }
    }
}

impl io::Seek for SourceFile {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        match self {
            Self::Disk(file) => file.seek(pos),
            Self::Archived(cursor) => cursor.seek(pos),
        }
    }
}

pub fn open(path: impl AsRef<Path>) -> io::Result<SourceFile> {
    let path = path.as_ref();
    match std::fs::File::open(path) {
        Ok(file) => Ok(SourceFile::Disk(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match lookup(path) {
                Some((source, key)) if source.has_file(&key) => Ok(SourceFile::Archived(io::Cursor::new(source.read(&key)?))),
                _ => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// `std::fs::copy` whose source may be archived.
pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<u64> {
    let (from, to) = (from.as_ref(), to.as_ref());
    match std::fs::copy(from, to) {
        Err(error) if error.kind() == io::ErrorKind::NotFound && !from.exists() => match lookup(from) {
            Some((source, key)) if source.has_file(&key) => {
                let bytes = source.read(&key)?;
                std::fs::write(to, &bytes)?;
                Ok(bytes.len() as u64)
            }
            _ => Err(error),
        },
        result => result,
    }
}

pub fn len(path: impl AsRef<Path>) -> io::Result<u64> {
    let path = path.as_ref();
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(error) => match lookup(path) {
            Some((source, key)) if source.has_file(&key) => source.size(&key),
            _ => Err(error),
        },
    }
}

pub fn modified(path: impl AsRef<Path>) -> io::Result<std::time::SystemTime> {
    let path = path.as_ref();
    match std::fs::metadata(path).and_then(|m| m.modified()) {
        Ok(time) => Ok(time),
        Err(error) => match lookup(path) {
            Some((source, key)) if source.has_file(&key) => source.modified(&key),
            _ => Err(error),
        },
    }
}

pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn is_file(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    path.is_file() || lookup(path).is_some_and(|(source, key)| source.has_file(&key))
}

pub fn is_dir(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    path.is_dir() || lookup(path).is_some_and(|(source, key)| source.has_dir(&key))
}

pub fn exists(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    path.exists() || lookup(path).is_some_and(|(source, key)| source.has_file(&key) || source.has_dir(&key))
}

/// Children of `path`: the real folder's entries plus archived ones they don't shadow
/// (case-insensitive; real names win).
pub fn read_dir(path: impl AsRef<Path>) -> io::Result<Vec<PathBuf>> {
    let path = path.as_ref();
    let mut children = Vec::new();
    let mut seen = HashSet::new();
    let real = std::fs::read_dir(path);
    let real_found = real.is_ok();
    for entry in real.into_iter().flatten().flatten() {
        seen.insert(entry.file_name().to_string_lossy().to_ascii_lowercase());
        children.push(entry.path());
    }
    let archived = lookup(path).filter(|(source, key)| source.has_dir(key));
    if let Some((source, key)) = &archived {
        let prefix = dir_prefix(key);
        for rest in source.keys_under(&prefix).iter().filter_map(|k| k.get(prefix.len()..)) {
            let name = rest.split('/').next().unwrap_or(rest);
            if seen.insert(name.to_ascii_lowercase()) {
                children.push(path.join(name));
            }
        }
    }
    if !real_found && archived.is_none() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    Ok(children)
}

/// Every file under `path` (recursive), real and archived, as full paths.
pub fn walk_files(path: impl AsRef<Path>) -> Vec<PathBuf> {
    let path = path.as_ref();
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for entry in walkdir::WalkDir::new(path).into_iter().flatten().filter(|e| e.file_type().is_file()) {
        if let Ok(rel) = entry.path().strip_prefix(path) {
            seen.insert(key_of(&rel.to_string_lossy()));
        }
        files.push(entry.into_path());
    }
    if let Some((source, key)) = lookup(path) {
        let prefix = dir_prefix(&key);
        for rest in source.keys_under(&prefix).iter().filter_map(|k| k.get(prefix.len()..)) {
            if seen.insert(rest.to_ascii_lowercase()) {
                files.push(path.join(rest.replace('/', "\\")));
            }
        }
    }
    files
}

/// A real file for `path`, for consumers that only take a path (external tools, C++ loaders).
/// Archived files are written under `scratch` once and reused.
pub fn materialize(path: impl AsRef<Path>, scratch: &Path) -> io::Result<PathBuf> {
    let path = path.as_ref();
    if path.is_file() {
        return Ok(path.to_path_buf());
    }
    let Some((source, key)) = lookup(path).filter(|(source, key)| source.has_file(key)) else {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    };
    let out = scratch.join(key.replace('/', "\\"));
    if !out.is_file() {
        let bytes = source.read(&key)?;
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let partial = out.with_extension("partial");
        std::fs::write(&partial, bytes)?;
        std::fs::rename(&partial, &out)?;
    }
    Ok(out)
}

/// Several sources as one: the first that has a file serves it.
pub struct Overlay(pub Vec<Arc<dyn Source>>);

impl Overlay {
    fn first(&self, key: &str) -> io::Result<&Arc<dyn Source>> {
        self.0.iter().find(|source| source.has_file(key)).ok_or_else(|| io::ErrorKind::NotFound.into())
    }
}

impl Source for Overlay {
    fn read(&self, key: &str) -> io::Result<Vec<u8>> {
        self.first(key)?.read(key)
    }
    fn has_file(&self, key: &str) -> bool {
        self.0.iter().any(|source| source.has_file(key))
    }
    fn has_dir(&self, key: &str) -> bool {
        self.0.iter().any(|source| source.has_dir(key))
    }
    fn keys_under(&self, prefix: &str) -> Vec<&str> {
        let mut keys: Vec<&str> = self.0.iter().flat_map(|source| source.keys_under(prefix)).collect();
        keys.sort_by_cached_key(|key| key.to_ascii_lowercase());
        keys.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        keys
    }
    fn size(&self, key: &str) -> io::Result<u64> {
        self.first(key)?.size(key)
    }
    fn modified(&self, key: &str) -> io::Result<std::time::SystemTime> {
        self.first(key)?.modified(key)
    }
    fn read_head(&self, key: &str, len: usize) -> io::Result<Vec<u8>> {
        self.first(key)?.read_head(key, len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(Vec<(String, Vec<u8>)>);

    impl Source for Fake {
        fn read(&self, key: &str) -> io::Result<Vec<u8>> {
            self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).ok_or(io::ErrorKind::NotFound.into())
        }
        fn has_file(&self, key: &str) -> bool {
            self.0.iter().any(|(k, _)| k == key)
        }
        fn has_dir(&self, key: &str) -> bool {
            let prefix = dir_prefix(key);
            self.0.iter().any(|(k, _)| k.starts_with(&prefix))
        }
        fn keys_under(&self, prefix: &str) -> Vec<&str> {
            self.0.iter().map(|(k, _)| k.as_str()).filter(|k| k.starts_with(prefix)).collect()
        }
    }

    #[test]
    fn mounted_source_reads_lists_and_yields_to_loose_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("extracted");
        std::fs::create_dir_all(root.join("meshes/a")).unwrap();
        std::fs::write(root.join("meshes/a/two.nif"), b"loose").unwrap();
        let fake = Fake(vec![
            ("meshes/a/one.nif".into(), b"one".to_vec()),
            ("meshes/a/two.nif".into(), b"two".to_vec()),
            ("meshes/b/three.nif".into(), b"three".to_vec()),
        ]);
        let guard = mount(&root, Arc::new(fake));

        assert!(overlaps_mount(dir.path()));
        assert!(overlaps_mount(&root));
        assert!(overlaps_mount(&root.join("Meshes/A")));
        assert!(!overlaps_mount(&root.with_file_name("extracted2")));
        assert_eq!(read(root.join("Meshes\\A\\One.nif")).unwrap(), b"one");
        assert_eq!(read(root.join("meshes/a/two.nif")).unwrap(), b"loose", "a loose file wins");
        assert!(is_file(root.join("meshes/b/three.nif")) && is_dir(root.join("meshes/b")) && exists(root.join("meshes")));
        assert!(!exists(root.join("meshes/a/four.nif")) && !is_file(root.join("meshes/b")));
        assert_eq!(read(root.join("meshes/a/..\\B\\Three.nif")).unwrap(), b"three", "`..` inside the mount");
        assert!(exists(root.join("meshes/a/../b")) && !exists(root.join("meshes/../../b/three.nif")));
        let names = |p: &Path| {
            let mut n: Vec<_> = read_dir(p).unwrap().iter().map(|c| c.file_name().unwrap().to_string_lossy().to_lowercase()).collect();
            n.sort();
            n
        };
        assert_eq!(names(&root.join("meshes/a")), ["one.nif", "two.nif"]);
        assert_eq!(names(&root.join("meshes")), ["a", "b"]);
        assert_eq!(walk_files(&root).len(), 3);
        assert!(read(dir.path().join("elsewhere.txt")).is_err(), "outside the mount");

        let real = materialize(root.join("meshes/b/three.nif"), &dir.path().join("scratch")).unwrap();
        assert_eq!(std::fs::read(real).unwrap(), b"three");
        let copied = dir.path().join("copied.nif");
        assert_eq!(copy(root.join("meshes/a/one.nif"), &copied).unwrap(), 3);
        assert_eq!(std::fs::read(&copied).unwrap(), b"one");
        assert_eq!((len(root.join("meshes/b/three.nif")).unwrap(), open(root.join("meshes/b/three.nif")).unwrap().len().unwrap()), (5, 5));

        drop(guard);
        assert!(read(root.join("meshes/a/one.nif")).is_err(), "unmounted");
    }

    #[test]
    fn overlay_serves_from_the_first_source_that_has_the_file() {
        let archives = Fake(vec![("a/one.nif".into(), b"archive".to_vec()), ("a/two.nif".into(), b"two".to_vec())]);
        let generated = Fake(vec![("a/one.nif".into(), b"generated".to_vec()), ("b/three.mat".into(), b"three".to_vec())]);
        let overlay = Overlay(vec![Arc::new(archives), Arc::new(generated)]);
        assert_eq!(overlay.read("a/one.nif").unwrap(), b"archive");
        assert_eq!(overlay.read("b/three.mat").unwrap(), b"three");
        assert!(overlay.read("c/none").is_err() && !overlay.has_file("c/none"));
        assert!(overlay.has_dir("a") && overlay.has_dir("b") && !overlay.has_dir("c"));
        assert_eq!(overlay.keys_under(""), ["a/one.nif", "a/two.nif", "b/three.mat"]);
        assert_eq!(overlay.size("b/three.mat").unwrap(), 5);
    }
}
