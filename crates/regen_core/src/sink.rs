//! The one asset sink. Jobs write files only through it; it places each file by policy (loose, archive or both, decided
//! by the run's [`ArchiveSink`], never by the job), returns a [`Receipt`] (path, size, blake3, writer) for every file,
//! and rejects a second write to the same path unless it is a declared [`Sink::rewrite`] of the receipt it replaces.
//! Pass-through files are always copied, never hard-linked.
//!
//! The receipt store ([`store_receipts`], [`load_receipts`]) keeps the receipts beside the output, in
//! `<mod>/.regen/receipts.tsv`: the output tree is the fingerprint cache.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::cache::Cache;
use crate::BoxError;
use crate::jobs::{JobKey, JobKind, JobRef};

/// A path relative to the mod's `data/` folder: forward slashes, case kept, no `.`/`..`, never
/// absolute. Two paths are the same file when their [`DataPath::key`]s are equal.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DataPath(String);

impl DataPath {
    pub fn new(path: &str) -> Result<Self, SinkError> {
        let normalized = path.trim().replace('\\', "/");
        let normalized = normalized.trim_start_matches("./");
        let unsafe_path = path.trim().starts_with(['/', '\\'])
            || normalized.is_empty()
            || normalized.contains(':')
            || normalized.split('/').any(|part| part.is_empty() || matches!(part, "." | ".."));
        if unsafe_path {
            return Err(SinkError::UnsafePath(path.to_string()));
        }
        Ok(Self(normalized.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The comparison key: Windows and the archives compare paths case-insensitively.
    pub fn key(&self) -> String {
        self.0.to_ascii_lowercase()
    }
}

impl std::fmt::Display for DataPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Loose,
    Archive,
    Both,
}

pub trait ArchiveSink: Send + Sync {
    fn placement(&self, at: &DataPath) -> Placement;
    fn add_file(&self, at: &DataPath, file: &Path) -> Result<(), BoxError>;
    fn add_bytes(&self, at: &DataPath, bytes: &[u8]) -> Result<(), BoxError>;
    /// A declared rewrite: replaces an entry this run already added.
    fn replace_bytes(&self, at: &DataPath, bytes: &[u8]) -> Result<(), BoxError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub path: DataPath,
    pub size: u64,
    pub blake3: [u8; 32],
    pub by: JobRef,
}

impl Receipt {
    pub fn blake3_hex(&self) -> String {
        blake3::Hash::from_bytes(self.blake3).to_hex().to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    #[error("unsafe data path: {0}")]
    UnsafePath(String),
    #[error("{path} was already written by {first:?}; a second write must be a declared rewrite")]
    Duplicate { path: DataPath, first: JobRef },
    #[error("rewrite of {path} does not follow the receipt it names")]
    StaleRewrite { path: DataPath },
    #[error("{path}: {source}")]
    Io { path: DataPath, source: io::Error },
    #[error("{path}: archive: {source}")]
    Archive { path: DataPath, source: BoxError },
}

pub struct Sink {
    data_root: PathBuf,
    archive: Option<Arc<dyn ArchiveSink>>,
    written: Mutex<HashMap<String, Slot>>,
    cache: Option<Cache>,
    io: Mutex<SinkIo>,
}

/// The times are summed over the workers that wrote the files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SinkIo {
    pub files: u64,
    pub bytes: u64,
    /// Creating the file, which on Windows costs more than writing it (a scanner makes it worse).
    pub open: Duration,
    pub write: Duration,
    pub close: Duration,
}

/// A path is claimed before its bytes are written, so of two racing writers exactly one wins.
enum Slot {
    Claimed(JobRef),
    Written(Receipt),
}

impl Slot {
    fn by(&self) -> JobRef {
        match self {
            Slot::Claimed(by) => *by,
            Slot::Written(receipt) => receipt.by,
        }
    }
}

impl Sink {
    pub fn new(data_root: PathBuf, archive: Option<Arc<dyn ArchiveSink>>) -> Self {
        Self { data_root, archive, written: Mutex::new(HashMap::new()), cache: None, io: Mutex::default() }
    }

    pub fn with_cache(mut self, cache: Cache) -> Self {
        self.cache = Some(cache);
        self
    }

    pub fn cache(&self) -> Option<&Cache> {
        self.cache.as_ref()
    }

    pub fn loose(data_root: PathBuf) -> Self {
        Self::new(data_root, None)
    }

    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    pub fn placement(&self, at: &DataPath) -> Placement {
        self.archive.as_ref().map_or(Placement::Loose, |archive| archive.placement(at))
    }

    fn loose_path(&self, at: &DataPath) -> PathBuf {
        self.data_root.join(at.as_str())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Slot>> {
        self.written.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn claim(&self, at: &DataPath, by: JobRef) -> Result<(), SinkError> {
        let result = {
            let mut written = self.lock();
            match written.get(&at.key()) {
                Some(first) => Err(SinkError::Duplicate { path: at.clone(), first: first.by() }),
                None => {
                    written.insert(at.key(), Slot::Claimed(by));
                    Ok(())
                }
            }
        };
        if let Some(cache) = &self.cache {
            cache.note_claim(by, at, result.is_ok());
        }
        result
    }

    /// A running job wrote `at` under another ref, `writer` (a file named by itself rather than by the job): the
    /// fingerprint cache counts it among `job`'s outputs. `won` is false when another job of the run had the path first.
    pub fn attribute(&self, job: JobRef, at: &DataPath, writer: JobRef, won: bool) {
        if let Some(cache) = &self.cache
            && writer != job
        {
            cache.note_attributed(job, at, writer, won);
        }
    }

    /// Whether this run already holds `at` (written, or being written).
    pub fn is_claimed(&self, at: &DataPath) -> bool {
        self.lock().contains_key(&at.key())
    }

    fn settle(&self, at: &DataPath, result: Result<Receipt, SinkError>) -> Result<Receipt, SinkError> {
        let mut written = self.lock();
        match &result {
            Ok(receipt) => {
                written.insert(at.key(), Slot::Written(receipt.clone()));
            }
            Err(_) => {
                written.remove(&at.key());
            }
        }
        result
    }

    fn io(at: &DataPath) -> impl FnOnce(io::Error) -> SinkError + '_ {
        move |source| SinkError::Io { path: at.clone(), source }
    }

    fn archive_error(at: &DataPath) -> impl FnOnce(BoxError) -> SinkError + '_ {
        move |source| SinkError::Archive { path: at.clone(), source }
    }

    pub fn put(&self, at: &DataPath, bytes: &[u8], by: JobRef) -> Result<Receipt, SinkError> {
        self.claim(at, by)?;
        let result = self.write_bytes(at, bytes, false).map(|()| receipt(at, bytes, by));
        self.settle(at, result)
    }

    fn write_loose(&self, path: &Path, bytes: &[u8], large_folder: bool) -> io::Result<()> {
        creating_parent(path, || {
            let started = Instant::now();
            let mut file = if large_folder { crate::wine::create_in_large_folder(path)? } else { File::create(path)? };
            let opened = Instant::now();
            io::Write::write_all(&mut file, bytes)?;
            let written = Instant::now();
            drop(file);
            let mut io = self.io.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            io.files += 1;
            io.bytes += bytes.len() as u64;
            io.open += opened - started;
            io.write += written - opened;
            io.close += written.elapsed();
            Ok(())
        })
    }

    /// The writes since the last call, which starts a new window.
    pub fn take_io(&self) -> SinkIo {
        std::mem::take(&mut self.io.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    fn write_bytes(&self, at: &DataPath, bytes: &[u8], replace: bool) -> Result<(), SinkError> {
        let placement = self.placement(at);
        if placement != Placement::Archive {
            // Named from record ids, always the same way; nothing else puts this many files in one folder.
            let large_folder = at.key().starts_with("meshes/precombined/");
            self.write_loose(&self.loose_path(at), bytes, large_folder).map_err(Self::io(at))?;
        }
        if let (Some(archive), Placement::Archive | Placement::Both) = (&self.archive, placement) {
            let added = if replace { archive.replace_bytes(at, bytes) } else { archive.add_bytes(at, bytes) };
            added.map_err(Self::archive_error(at))?;
        }
        Ok(())
    }

    pub fn put_copy(&self, at: &DataPath, source: source_vfs::CopySource, by: JobRef) -> Result<Receipt, SinkError> {
        if source.body.is_none() || self.placement(at) != Placement::Loose {
            let bytes = source.into_bytes().map_err(Self::io(at))?;
            return self.put(at, &bytes, by);
        }
        let path = self.loose_path(at);
        let parent = path.parent().unwrap();
        let started = Instant::now();
        let mut file = match tempfile::NamedTempFile::new_in(parent) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(parent).map_err(Self::io(at))?;
                tempfile::NamedTempFile::new_in(parent)
            }
            result => result,
        }.map_err(Self::io(at))?;
        let opened = Instant::now();
        let mut writer = HashedWriter { file: file.as_file_mut(), hash: blake3::Hasher::new(), size: 0, write_time: Duration::ZERO };
        source.write_to(&mut writer).map_err(Self::io(at))?;
        let receipt = Receipt { path: at.clone(), size: writer.size, blake3: *writer.hash.finalize().as_bytes(), by };
        let write_time = writer.write_time;
        let written = Instant::now();
        // A corrupt late chunk must fail even when another group has claimed the same path.
        self.claim(at, by)?;
        let result = file.persist(path).map_err(|error| Self::io(at)(error.error)).map(|file| {
            drop(file);
            let mut io = self.io.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            io.files += 1;
            io.bytes += receipt.size;
            io.open += opened - started;
            io.write += write_time;
            io.close += written.elapsed();
            receipt
        });
        self.settle(at, result)
    }

    pub fn put_file(&self, at: &DataPath, source: &Path, by: JobRef) -> Result<Receipt, SinkError> {
        self.claim(at, by)?;
        // One read of the source feeds the loose copy, the archive and the hash. (Re-opening either
        // file costs more than holding it: on Windows a fresh copy is re-scanned when it is opened.)
        let result = source_vfs::read(source)
            .map_err(Self::io(at))
            .and_then(|bytes| self.write_bytes(at, &bytes, false).map(|()| receipt(at, &bytes, by)));
        self.settle(at, result)
    }

    /// A loose output that already exists (a resumed run, or a fingerprint-cache hit) becomes `by`'s output: it is
    /// hashed and placed like a fresh write, leaving the loose tree for an archive-only path.
    pub fn adopt(&self, at: &DataPath, by: JobRef) -> Result<Receipt, SinkError> {
        self.claim(at, by)?;
        let result = (|| {
            let loose = self.loose_path(at);
            let (size, blake3) = hash_file(&loose).map_err(Self::io(at))?;
            let placement = self.placement(at);
            if let (Some(archive), Placement::Archive | Placement::Both) = (&self.archive, placement) {
                archive.add_file(at, &loose).map_err(Self::archive_error(at))?;
                if placement == Placement::Archive {
                    fs::remove_file(&loose).map_err(Self::io(at))?;
                }
            }
            Ok(Receipt { path: at.clone(), size, blake3, by })
        })();
        self.settle(at, result)
    }

    /// A cache hit's adopt: like [`Sink::adopt`], but only when the loose file still has `size` and
    /// `blake3`; otherwise the path is released and `None` returned.
    pub(crate) fn adopt_if(&self, at: &DataPath, by: JobRef, size: u64, blake3: [u8; 32]) -> Option<Receipt> {
        {
            let mut written = self.lock();
            if written.contains_key(&at.key()) {
                return None;
            }
            written.insert(at.key(), Slot::Claimed(by));
        }
        let result = (|| {
            let loose = self.loose_path(at);
            let hashed = hash_file(&loose).map_err(Self::io(at))?;
            if hashed != (size, blake3) {
                return Err(SinkError::StaleRewrite { path: at.clone() });
            }
            let placement = self.placement(at);
            if let (Some(archive), Placement::Archive | Placement::Both) = (&self.archive, placement) {
                archive.add_file(at, &loose).map_err(Self::archive_error(at))?;
                if placement == Placement::Archive {
                    fs::remove_file(&loose).map_err(Self::io(at))?;
                }
            }
            Ok(Receipt { path: at.clone(), size, blake3, by })
        })();
        self.settle(at, result).ok()
    }

    /// Replaces a file this sink wrote; `prev` must be its current receipt.
    pub fn rewrite(&self, at: &DataPath, prev: &Receipt, bytes: &[u8], by: JobRef) -> Result<Receipt, SinkError> {
        if let Some(cache) = &self.cache
            && prev.by.key != by.key
        {
            cache.note_foreign_rewrite(by);
        }
        {
            let mut written = self.lock();
            match written.get(&at.key()) {
                Some(Slot::Written(current)) if current == prev => {}
                _ => return Err(SinkError::StaleRewrite { path: at.clone() }),
            }
            // Claimed until it settles, so a concurrent rewrite of `prev` is stale.
            written.insert(at.key(), Slot::Claimed(by));
        }
        let result = self.write_bytes(at, bytes, true).map(|()| receipt(at, bytes, by));
        let restored = match &result {
            Ok(receipt) => receipt.clone(),
            Err(_) => prev.clone(),
        };
        self.lock().insert(at.key(), Slot::Written(restored));
        result
    }

    pub fn receipt(&self, at: &DataPath) -> Option<Receipt> {
        match self.lock().get(&at.key()) {
            Some(Slot::Written(receipt)) => Some(receipt.clone()),
            _ => None,
        }
    }

    /// Drops the receipt of a file a declared stage deleted (an archive keeps what it already took).
    pub fn forget(&self, at: &DataPath) -> Option<Receipt> {
        let mut written = self.lock();
        if !matches!(written.get(&at.key()), Some(Slot::Written(_))) {
            return None;
        }
        match written.remove(&at.key()) {
            Some(Slot::Written(receipt)) => Some(receipt),
            _ => None,
        }
    }

    /// Sorted by path.
    pub fn receipts(&self) -> Vec<Receipt> {
        let mut receipts: Vec<Receipt> = self
            .lock()
            .values()
            .filter_map(|slot| match slot {
                Slot::Written(receipt) => Some(receipt.clone()),
                Slot::Claimed(_) => None,
            })
            .collect();
        receipts.sort_by_key(|receipt| receipt.path.key());
        receipts
    }
}

/// `fs::write` that makes the parent folder only when the write finds it missing: a folder check per
/// file costs about a millisecond on Windows, and almost every file lands in an existing folder.
pub fn write_creating_parent(path: &Path, bytes: &[u8]) -> io::Result<()> {
    creating_parent(path, || fs::write(path, bytes))
}

fn creating_parent(path: &Path, write: impl Fn() -> io::Result<()>) -> io::Result<()> {
    match write() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            write()
        }
        result => result,
    }
}

struct HashedWriter<'a> {
    file: &'a mut File,
    hash: blake3::Hasher,
    size: u64,
    write_time: Duration,
}

impl io::Write for HashedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let started = Instant::now();
        let count = self.file.write(bytes)?;
        self.write_time += started.elapsed();
        self.hash.update(&bytes[..count]);
        self.size += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn receipt(at: &DataPath, bytes: &[u8], by: JobRef) -> Receipt {
    Receipt { path: at.clone(), size: bytes.len() as u64, blake3: *blake3::hash(bytes).as_bytes(), by }
}

pub fn hash_file(path: &Path) -> io::Result<(u64, [u8; 32])> {
    let mut hasher = blake3::Hasher::new();
    let size = io::copy(&mut source_vfs::open(path)?, &mut hasher)?;
    Ok((size, *hasher.finalize().as_bytes()))
}

pub const RECEIPT_STORE: &str = ".regen/receipts.tsv";

/// While a run records for the stale pass ([`crate::cache::snapshot_receipts`] made this folder), each
/// store call adds one file of the path keys it stored or removed, sorted.
pub const STORED_DIR: &str = ".regen/stored";

fn note_stored<'a>(mod_root: &Path, paths: impl Iterator<Item = &'a DataPath>) -> io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = mod_root.join(STORED_DIR);
    if !source_vfs::is_dir(&dir) {
        return Ok(());
    }
    let mut keys: Vec<String> = paths.map(DataPath::key).collect();
    keys.sort_unstable();
    keys.dedup();
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    fs::write(dir.join(format!("{}-{seq:08}.txt", std::process::id())), keys.join("\n") + "\n")
}

/// One sorted key reader per store call of this run (an error when it stored none: the stale pass
/// never runs for a run that did not write through the store).
#[expect(clippy::disallowed_methods, reason = "reads this run's own receipt registry")]
pub(crate) fn stored_segments(mod_root: &Path) -> io::Result<Vec<io::Lines<io::BufReader<File>>>> {
    use std::io::BufRead;
    let mut files: Vec<PathBuf> = fs::read_dir(mod_root.join(STORED_DIR))?.flatten().map(|e| e.path()).collect();
    if files.is_empty() {
        return Err(io::Error::other(format!("{}: no receipts were stored this run; stale outputs are not removed", mod_root.display())));
    }
    files.sort();
    files.into_iter().map(|path| Ok(io::BufReader::new(std::fs::File::open(path)?).lines())).collect()
}

/// Merges `receipts` into the store (a later receipt for the same path replaces the stored one).
/// Rows: `path \t size \t blake3 \t kind \t key`, sorted by path key. The store is streamed, not loaded.
pub fn store_receipts(mod_root: &Path, receipts: &[Receipt]) -> io::Result<()> {
    if receipts.is_empty() {
        return Ok(());
    }
    note_stored(mod_root, receipts.iter().map(|r| &r.path))?;
    let add: BTreeMap<String, &Receipt> = receipts.iter().map(|r| (r.path.key(), r)).collect();
    rewrite_store(mod_root, &add, &std::collections::HashSet::new())
}

pub fn remove_stored_receipts(mod_root: &Path, paths: &[DataPath]) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    note_stored(mod_root, paths.iter())?;
    let gone: std::collections::HashSet<String> = paths.iter().map(DataPath::key).collect();
    rewrite_store(mod_root, &BTreeMap::new(), &gone)
}

fn rewrite_store(mod_root: &Path, add: &BTreeMap<String, &Receipt>, remove: &std::collections::HashSet<String>) -> io::Result<()> {
    use std::io::{BufRead, Write};
    let path = mod_root.join(RECEIPT_STORE);
    fs::create_dir_all(path.parent().expect("the store has a folder"))?;
    let temp = path.with_extension("tsv.tmp");
    let mut out = io::BufWriter::with_capacity(1 << 20, File::create(&temp)?);
    let row = |out: &mut io::BufWriter<File>, r: &Receipt| {
        writeln!(out, "{}\t{}\t{}\t{}\t{}", r.path, r.size, r.blake3_hex(), r.by.kind.label(), r.by.key.to_hex())
    };
    let mut add = add.iter().peekable();
    let mut stored = match source_vfs::open(&path) {
        Ok(file) => Some(io::BufReader::with_capacity(1 << 20, file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    // Kept rows are copied as text: parsing and re-formatting 1.5 million of them cost 2.5 s a call.
    let (mut line, mut key) = (String::new(), String::new());
    while let Some(stored) = stored.as_mut() {
        line.clear();
        if stored.read_line(&mut line)? == 0 {
            break;
        }
        let text = line.trim_end_matches(['\n', '\r']);
        if text.matches('\t').count() != 4 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{}: bad row: {text}", path.display())));
        }
        key.clear();
        key.push_str(text.split('\t').next().unwrap_or_default());
        key.make_ascii_lowercase();
        while let Some((_, new)) = add.next_if(|(k, _)| k.as_str() < key.as_str()) {
            row(&mut out, new)?;
        }
        if add.peek().is_some_and(|(k, _)| **k == key) || remove.contains(&key) {
            continue;
        }
        out.write_all(text.as_bytes())?;
        out.write_all(b"\n")?;
    }
    for (_, new) in add {
        row(&mut out, new)?;
    }
    out.into_inner().map_err(io::IntoInnerError::into_error)?.sync_all()?;
    // Wine (Steam Deck) refuses a rename over a file that is still open, even with delete sharing.
    drop(stored);
    fs::rename(&temp, &path)
}

pub fn load_receipts(mod_root: &Path) -> io::Result<Vec<Receipt>> {
    receipt_rows(&mod_root.join(RECEIPT_STORE))?.collect()
}

/// Empty when the file is missing.
pub(crate) fn receipt_rows(path: &Path) -> io::Result<impl Iterator<Item = io::Result<Receipt>>> {
    use std::io::BufRead;
    let lines = match source_vfs::open(path) {
        Ok(file) => Some(io::BufReader::new(file).lines()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let path = path.to_path_buf();
    Ok(lines.into_iter().flatten().map(move |line| {
        let line = line?;
        let bad = || io::Error::new(io::ErrorKind::InvalidData, format!("{}: bad row: {line}", path.display()));
        let cols: Vec<&str> = line.split('\t').collect();
        let [at, size, blake3, kind, key] = cols[..] else { return Err(bad()) };
        Ok(Receipt {
            path: DataPath::new(at).map_err(|_| bad())?,
            size: size.parse().map_err(|_| bad())?,
            blake3: *blake3::Hash::from_hex(blake3).map_err(|_| bad())?.as_bytes(),
            by: JobRef { kind: JobKind::from_label(kind).ok_or_else(bad)?, key: JobKey::from_hex(key).ok_or_else(bad)? },
        })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn by(name: &str) -> JobRef {
        JobRef { kind: JobKind::Sound, key: JobKey::new(JobKind::Sound, name.as_bytes(), &[]) }
    }

    fn at(path: &str) -> DataPath {
        DataPath::new(path).unwrap()
    }

    #[derive(Default)]
    struct FakeArchive {
        streamed_prefix: &'static str,
        entries: Mutex<BTreeMap<String, Vec<u8>>>,
    }

    impl ArchiveSink for FakeArchive {
        fn placement(&self, at: &DataPath) -> Placement {
            if at.key().starts_with(self.streamed_prefix) { Placement::Archive } else { Placement::Both }
        }
        fn add_file(&self, at: &DataPath, file: &Path) -> Result<(), BoxError> {
            let bytes = source_vfs::read(file)?;
            self.entries.lock().unwrap().entry(at.key()).or_insert(bytes);
            Ok(())
        }
        fn add_bytes(&self, at: &DataPath, bytes: &[u8]) -> Result<(), BoxError> {
            self.entries.lock().unwrap().entry(at.key()).or_insert(bytes.to_vec());
            Ok(())
        }
        fn replace_bytes(&self, at: &DataPath, bytes: &[u8]) -> Result<(), BoxError> {
            self.entries.lock().unwrap().insert(at.key(), bytes.to_vec());
            Ok(())
        }
    }

    #[test]
    fn data_paths_are_normalized_and_unsafe_ones_rejected() {
        assert_eq!(at("Sound\\fx\\a.wav").as_str(), "Sound/fx/a.wav");
        assert_eq!(at("./Sound/a.wav").key(), "sound/a.wav");
        for bad in ["", "/abs.wav", "\\abs.wav", "C:/x.wav", "a/../b.wav", "a//b.wav", "a/./b"] {
            assert!(DataPath::new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn loose_writes_copy_and_receipt_every_file_and_reject_undeclared_second_writes() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Sink::loose(dir.path().join("data"));
        let source = dir.path().join("src.xwm");
        fs::write(&source, b"xwm bytes").unwrap();

        let copied = sink.put_file(&at("Sound/fx/a.xwm"), &source, by("a")).unwrap();
        assert_eq!(source_vfs::read(dir.path().join("data/Sound/fx/a.xwm")).unwrap(), b"xwm bytes");
        assert_eq!((copied.size, copied.blake3), (9, *blake3::hash(b"xwm bytes").as_bytes()));
        assert_eq!(source_vfs::read(&source).unwrap(), b"xwm bytes", "the source is never touched");

        let error = sink.put(&at("sound/FX/A.xwm"), b"other", by("b")).unwrap_err();
        assert!(matches!(error, SinkError::Duplicate { first, .. } if first == by("a")));

        let empty = sink.put(&at("Sound/empty.wav"), b"", by("e")).unwrap();
        let stale = Receipt { blake3: [7; 32], ..copied.clone() };
        assert!(matches!(sink.rewrite(&at("Sound/fx/a.xwm"), &stale, b"x", by("c")), Err(SinkError::StaleRewrite { .. })));
        assert_eq!(sink.receipt(&at("sound/FX/A.xwm")), Some(copied.clone()));
        let rewritten = sink.rewrite(&at("Sound/fx/a.xwm"), &copied, b"rewritten", by("c")).unwrap();
        assert_eq!(source_vfs::read(dir.path().join("data/Sound/fx/a.xwm")).unwrap(), b"rewritten");
        assert_eq!(sink.receipt(&at("Sound/fx/a.xwm")), Some(rewritten.clone()));
        assert_eq!(sink.receipt(&at("Sound/missing.xwm")), None);
        assert_eq!(sink.receipts(), vec![empty, rewritten]);
    }

    #[test]
    fn streamed_copy_keeps_receipts_placement_and_recovers_from_late_read_errors() {
        let dir = tempfile::tempdir().unwrap();
        let loose = Sink::loose(dir.path().join("loose"));
        let archive = Arc::new(FakeArchive { streamed_prefix: "sound/", ..Default::default() });
        let other = Sink::new(dir.path().join("other"), Some(archive.clone()));
        let data = b"148-byte header and many blocks".repeat(15);
        let make_source = || {
            let body = data[148..].to_vec();
            source_vfs::CopySource {
                prefix: data[..148].to_vec(),
                size: data.len() as u64,
                body: Some(Box::new(move |out| out.write_all(&body))),
            }
        };
        for (sink, name, disk) in [(&loose, "a.dds", true), (&other, "sound/a.dds", false), (&other, "both/a.dds", true)] {
            let at = at(name);
            let path = sink.loose_path(&at);
            let fail = || source_vfs::CopySource { prefix: vec![7], size: 2, body: Some(Box::new(|_| Err(io::ErrorKind::InvalidData.into()))) };
            if disk { write_creating_parent(&path, b"previous").unwrap(); }
            assert!(matches!(sink.put_copy(&at, fail(), by("a")), Err(SinkError::Io { .. })));
            assert!(!sink.is_claimed(&at));
            if disk { assert_eq!(fs::read(&path).unwrap(), b"previous"); }
            let source = make_source();
            let written = sink.put_copy(&at, source, by("a")).unwrap();
            assert_eq!(written, receipt(&at, &data, by("a")));
            assert!(matches!(sink.put_copy(&at, fail(), by("a")), Err(SinkError::Io { .. })));
            let source = make_source();
            assert!(matches!(sink.put_copy(&at, source, by("b")), Err(SinkError::Duplicate { first, .. }) if first == by("a")));
            assert_eq!(sink.receipt(&at), Some(written));
            if disk { assert_eq!(fs::read(&path).unwrap(), data); } else { assert!(!path.exists()); }
            if std::ptr::eq(sink, &other) { assert_eq!(archive.entries.lock().unwrap()[&at.key()], data); }
        }
    }

    #[test]
    fn forgotten_receipts_leave_the_sink_and_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Sink::loose(dir.path().join("data"));
        let kept = sink.put(&at("Meshes/a.hkx"), b"a", by("a")).unwrap();
        let gone = sink.put(&at("Meshes/b.hkx"), b"b", by("b")).unwrap();
        store_receipts(dir.path(), &sink.receipts()).unwrap();
        assert_eq!(sink.receipt(&at("meshes/B.hkx")), Some(gone.clone()));

        assert_eq!(sink.forget(&at("Meshes/B.hkx")), Some(gone.clone()));
        assert_eq!(sink.forget(&at("Meshes/B.hkx")), None);
        assert_eq!(sink.receipts(), vec![kept.clone()]);
        remove_stored_receipts(dir.path(), &[gone.path]).unwrap();
        assert_eq!(load_receipts(dir.path()).unwrap(), vec![kept]);
    }

    #[test]
    fn placement_comes_from_the_archive_policy() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let archive = Arc::new(FakeArchive { streamed_prefix: "sound/", ..Default::default() });
        let sink = Sink::new(data.clone(), Some(archive.clone() as Arc<dyn ArchiveSink>));
        let source = dir.path().join("src.wav");
        fs::write(&source, b"wav").unwrap();

        sink.put_file(&at("Sound/a.wav"), &source, by("a")).unwrap();
        assert!(!data.join("Sound/a.wav").exists(), "archive-only paths never reach the loose tree");
        sink.put(&at("Meshes/m.nif"), b"nif", by("m")).unwrap();
        assert_eq!(source_vfs::read(data.join("Meshes/m.nif")).unwrap(), b"nif", "both: loose and archived");

        fs::create_dir_all(data.join("Sound")).unwrap();
        fs::write(data.join("Sound/old.wav"), b"old").unwrap();
        let adopted = sink.adopt(&at("Sound/old.wav"), by("old")).unwrap();
        assert_eq!(adopted.size, 3);
        assert!(!data.join("Sound/old.wav").exists(), "an adopted archive-only file leaves the loose tree");

        let entries = archive.entries.lock().unwrap();
        assert_eq!(entries.keys().collect::<Vec<_>>(), ["meshes/m.nif", "sound/a.wav", "sound/old.wav"]);
        assert_eq!(entries["sound/old.wav"], b"old");
    }

    /// A rewrite copies the rows it keeps as text: the file must be what formatting every row gives.
    #[test]
    fn a_store_rewrite_keeps_untouched_rows_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let made = |path: &str, bytes: &[u8]| receipt(&at(path), bytes, by(path));
        let row = |r: &Receipt| format!("{}\t{}\t{}\t{}\t{}\n", r.path, r.size, r.blake3_hex(), r.by.kind.label(), r.by.key.to_hex());
        let (a, b, c, d) = (made("Meshes/A.nif", b"a"), made("meshes/b.nif", b"b"), made("Sound/C.wav", b"c"), made("sound/d.wav", b"d"));
        store_receipts(dir.path(), &[d, b, a.clone()]).unwrap();
        let b2 = made("MESHES/B.nif", b"bb");
        store_receipts(dir.path(), &[c.clone(), b2.clone()]).unwrap();
        remove_stored_receipts(dir.path(), &[at("SOUND/D.WAV")]).unwrap();
        assert_eq!(source_vfs::read_to_string(dir.path().join(RECEIPT_STORE)).unwrap(), [&a, &b2, &c].map(row).concat());

        fs::write(dir.path().join(RECEIPT_STORE), "Meshes/A.nif\t1\n").unwrap();
        assert!(store_receipts(dir.path(), &[c]).is_err(), "a truncated row still fails the rewrite");
    }
}
