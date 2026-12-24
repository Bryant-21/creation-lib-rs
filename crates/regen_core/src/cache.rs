//! The fingerprint cache. The output tree is the cache: a job whose [`JobKey`] matches a previous run's, with every
//! output it wrote still on disk with the same size and blake3, is skipped and its outputs are adopted.
//!
//! The index, `<mod>/.regen/cache/<code>/`, holds one small file per cached job, named by its key, with what the job
//! wrote *when it finished*, so a later rewrite or delete of one of its files makes the job run again. `<code>` is the
//! code hash (the running executable's blake3 and [`CONVERTER_EPOCH`]): another build's folder is never read and is
//! removed on load. A job opts in with [`AssetJob::cacheable`] and [`AssetJob::cached`]; a job that rewrote a file it
//! did not write is never cached.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::jobs::{AssetJob, CONVERTER_EPOCH, JobCx, JobKey, JobKind, JobRef};
use crate::sink::{DataPath, Receipt, Sink, hash_file};

pub const CACHE_DIR: &str = ".regen/cache";
pub const RECEIPTS_AT_START: &str = ".regen/receipts-at-start.tsv";
/// One line per stage that used the cache: `kind hits ran committed verified mismatches`.
pub const CACHE_LOG: &str = ".regen/cache-log.tsv";
/// `--verify-cache` mismatches, one per output: each one is a cache-key bug.
pub const CACHE_MISMATCHES: &str = ".regen/cache-mismatches.tsv";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheMode {
    /// Every job runs; the index is left alone. The default: only a whole-plan regen opts in.
    #[default]
    Off,
    On,
    /// Every hit runs anyway and its fresh outputs are compared with the index; a mismatch is a cache-key bug.
    Verify,
}

impl CacheMode {
    pub fn from_flags(cache: bool, verify_cache: bool) -> Self {
        if verify_cache {
            CacheMode::Verify
        } else if cache {
            CacheMode::On
        } else {
            CacheMode::Off
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedOutput {
    pub path: DataPath,
    pub size: u64,
    pub blake3: [u8; 32],
    /// A path the job also wrote but another job of the run had claimed first (a shared sidecar).
    pub shared: bool,
    /// The receipt's writer: the job, or the ref it wrote the file under (a texture's own copy is
    /// named by the file), so a hit leaves the same receipts as a cold run.
    pub writer: JobRef,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    kind: JobKind,
    outputs: Vec<CachedOutput>,
}

#[derive(Default)]
struct Claims {
    own: Vec<(DataPath, JobRef)>,
    shared: Vec<DataPath>,
    /// It rewrote a file another job wrote: its effect is not in its outputs.
    tainted: bool,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub ran: u64,
    pub committed: u64,
    pub verified: u64,
    pub mismatches: u64,
}

pub struct Cache {
    mod_root: PathBuf,
    mode: CacheMode,
    dir: PathBuf,
    claims: Mutex<HashMap<JobKey, Claims>>,
    hits: AtomicU64,
    ran: AtomicU64,
    committed: AtomicU64,
    verified: AtomicU64,
    mismatches: AtomicU64,
}

/// The executable's blake3 and the epoch: an index from another build is never used.
#[expect(clippy::disallowed_methods, reason = "hashes the running executable")]
pub fn code_hash() -> [u8; 32] {
    static HASH: OnceLock<[u8; 32]> = OnceLock::new();
    *HASH.get_or_init(|| {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&CONVERTER_EPOCH.to_le_bytes());
        // An unreadable executable gives a hash no index matches (its bytes are random), so the
        // cache never hits rather than hitting across builds.
        // Streamed, not mapped: the executable is tens of MB and a mapping would sit in the working set.
        match std::env::current_exe().and_then(fs::File::open).map(|exe| hasher.update_reader(exe).map(|_| ())) {
            Ok(Ok(())) => {}
            _ => {
                hasher.update(&std::process::id().to_le_bytes());
                hasher.update(&format!("{:?}", std::time::SystemTime::now()).into_bytes());
            }
        }
        *hasher.finalize().as_bytes()
    })
}

fn hex(bytes: &[u8; 32]) -> String {
    blake3::Hash::from_bytes(*bytes).to_hex().to_string()
}

fn log_lock() -> &'static Mutex<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    &LOCK
}

impl Cache {
    /// The index under `mod_root`; another build's index is removed (unless the cache is off).
    pub fn load(mod_root: &Path, mode: CacheMode) -> Self {
        Self::load_with_code(mod_root, mode, code_hash())
    }

    fn load_with_code(mod_root: &Path, mode: CacheMode, code: [u8; 32]) -> Self {
        let root = mod_root.join(CACHE_DIR);
        let code = hex(&code);
        if mode != CacheMode::Off
            && let Ok(builds) = fs::read_dir(&root)
        {
            for build in builds.flatten().filter(|b| b.file_name() != code.as_str()) {
                let _ = fs::remove_dir_all(build.path());
            }
        }
        Self {
            mod_root: mod_root.to_path_buf(),
            mode,
            dir: root.join(code),
            claims: Mutex::default(),
            hits: AtomicU64::new(0),
            ran: AtomicU64::new(0),
            committed: AtomicU64::new(0),
            verified: AtomicU64::new(0),
            mismatches: AtomicU64::new(0),
        }
    }

    fn entry_path(&self, key: &JobKey) -> PathBuf {
        let key = key.to_hex();
        self.dir.join(&key[..2]).join(format!("{key}.tsv"))
    }

    /// The entry of `key` (`None` when there is none or it is damaged: a cache that may be wrong is not used).
    fn entry(&self, key: &JobKey) -> Option<Entry> {
        read_entry(&source_vfs::read_to_string(self.entry_path(key)).ok()?)
    }

    fn write_entry(&self, key: &JobKey, entry: &Entry) {
        let path = self.entry_path(key);
        let temp = path.with_extension("tmp");
        let written = path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&temp, entry_text(entry)))
            .and_then(|()| fs::rename(&temp, &path));
        if written.is_err() {
            // An entry that was not replaced must not survive: its outputs are not on disk any more.
            let _ = fs::remove_file(&temp);
            let _ = fs::remove_file(&path);
        }
    }

    pub fn mode(&self) -> CacheMode {
        self.mode
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            ran: self.ran.load(Ordering::Relaxed),
            committed: self.committed.load(Ordering::Relaxed),
            verified: self.verified.load(Ordering::Relaxed),
            mismatches: self.mismatches.load(Ordering::Relaxed),
        }
    }

    fn take_stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits.swap(0, Ordering::Relaxed),
            ran: self.ran.swap(0, Ordering::Relaxed),
            committed: self.committed.swap(0, Ordering::Relaxed),
            verified: self.verified.swap(0, Ordering::Relaxed),
            mismatches: self.mismatches.swap(0, Ordering::Relaxed),
        }
    }

    pub(crate) fn run<J: AssetJob>(&self, job: &J, cx: &JobCx<'_>, sink: &Sink) -> Result<J::Out, crate::jobs::ItemFailure> {
        if self.mode == CacheMode::Off {
            return job.run(cx);
        }
        let by = cx.by();
        let previous = self.entry(&by.key).filter(|entry| entry.kind == by.kind);
        if self.mode == CacheMode::On
            && let Some(entry) = &previous
            && let Some(out) = self.try_hit(job, entry, sink)
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(out);
        }
        {
            let mut claims = lock(&self.claims);
            if claims.contains_key(&by.key) {
                // Two jobs of one key run at once: neither's claims are told apart, so this one is not cached.
                drop(claims);
                return job.run(cx);
            }
            claims.insert(by.key, Claims::default());
        }
        let result = job.run(cx);
        self.ran.fetch_add(1, Ordering::Relaxed);
        let claims = lock(&self.claims).remove(&by.key).unwrap_or_default();
        if let Ok(out) = &result
            && !claims.tainted
            && job.cacheable(out)
            && let Some(outputs) = outputs_of(&claims, sink)
        {
            if self.mode == CacheMode::Verify
                && let Some(entry) = &previous
            {
                self.verified.fetch_add(1, Ordering::Relaxed);
                self.compare(by, entry, &outputs);
            }
            self.committed.fetch_add(1, Ordering::Relaxed);
            let entry = Entry { kind: by.kind, outputs };
            if previous.as_ref() != Some(&entry) {
                self.write_entry(&by.key, &entry);
            }
        }
        result
    }

    pub(crate) fn note_claim(&self, by: JobRef, at: &DataPath, won: bool) {
        self.note_attributed(by, at, by, won);
    }

    pub(crate) fn note_attributed(&self, job: JobRef, at: &DataPath, writer: JobRef, won: bool) {
        if let Some(claims) = lock(&self.claims).get_mut(&job.key) {
            if won { claims.own.push((at.clone(), writer)) } else { claims.shared.push(at.clone()) }
        }
    }

    pub(crate) fn note_foreign_rewrite(&self, by: JobRef) {
        if let Some(claims) = lock(&self.claims).get_mut(&by.key) {
            claims.tainted = true;
        }
    }

    fn try_hit<J: AssetJob>(&self, job: &J, entry: &Entry, sink: &Sink) -> Option<J::Out> {
        let mut adopted = Vec::new();
        let mut receipts = Vec::new();
        let undo = |adopted: &[DataPath]| adopted.iter().for_each(|at| drop(sink.forget(at)));
        for output in &entry.outputs {
            if sink.is_claimed(&output.path) {
                // A shared file another job of this run already holds is as a cold run leaves it; an
                // own file another job claimed is not this job's to adopt.
                if output.shared {
                    continue;
                }
                undo(&adopted);
                return None;
            }
            match sink.adopt_if(&output.path, output.writer, output.size, output.blake3) {
                Some(receipt) => {
                    adopted.push(output.path.clone());
                    if !output.shared {
                        receipts.push(receipt);
                    }
                }
                None => {
                    undo(&adopted);
                    return None;
                }
            }
        }
        match job.cached(&receipts) {
            Some(out) => Some(out),
            None => {
                undo(&adopted);
                None
            }
        }
    }

    fn compare(&self, by: JobRef, cached: &Entry, fresh: &[CachedOutput]) {
        let index = |outputs: &[CachedOutput]| -> BTreeMap<String, (u64, [u8; 32], bool, JobRef)> {
            outputs.iter().map(|o| (o.path.key(), (o.size, o.blake3, o.shared, o.writer))).collect()
        };
        let (old, new) = (index(&cached.outputs), index(fresh));
        let mut found = Vec::new();
        for (path, was) in &old {
            match new.get(path) {
                Some(now) if now == was => {}
                Some(now) => found.push(format!(
                    "{}\t{}\t{path}\tdiffers\tcached {} B {}\tfresh {} B {}",
                    by.kind.label(),
                    by.key.to_hex(),
                    was.0,
                    &hex(&was.1)[..16],
                    now.0,
                    &hex(&now.1)[..16]
                )),
                None => found.push(format!("{}\t{}\t{path}\tnot written by the fresh run", by.kind.label(), by.key.to_hex())),
            }
        }
        for path in new.keys().filter(|path| !old.contains_key(*path)) {
            found.push(format!("{}\t{}\t{path}\tnot in the cache", by.kind.label(), by.key.to_hex()));
        }
        if found.is_empty() {
            return;
        }
        self.mismatches.fetch_add(found.len() as u64, Ordering::Relaxed);
        let _guard = lock(log_lock());
        // shortcut: a mismatch row that cannot be written is still counted (the run fails on the count).
        let _ = fs::create_dir_all(self.mod_root.join(".regen"))
            .and_then(|()| append(&self.mod_root.join(CACHE_MISMATCHES), &(found.join("\n") + "\n")));
    }

    /// Nothing is written in [`CacheMode::Off`].
    pub fn persist(&self, kind: JobKind) -> io::Result<()> {
        if self.mode == CacheMode::Off {
            return Ok(());
        }
        let stats = self.take_stats();
        if stats == CacheStats::default() {
            return Ok(());
        }
        let _guard = lock(log_lock());
        fs::create_dir_all(self.mod_root.join(".regen"))?;
        let line = format!(
            "{}\t{}\t{}\t{}\t{}\t{}\n",
            kind.label(),
            stats.hits,
            stats.ran,
            stats.committed,
            stats.verified,
            stats.mismatches
        );
        append(&self.mod_root.join(CACHE_LOG), &line)
    }

    /// Drops the entries that name any of `paths` (outputs the stale pass removed).
    pub fn forget_paths(mod_root: &Path, paths: &HashSet<String>) -> io::Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let dir = mod_root.join(CACHE_DIR).join(hex(&code_hash()));
        let Ok(shards) = fs::read_dir(&dir) else { return Ok(()) };
        for shard in shards.flatten() {
            for file in fs::read_dir(shard.path())?.flatten() {
                let names = source_vfs::read_to_string(file.path())
                    .ok()
                    .and_then(|text| read_entry(&text))
                    .is_none_or(|entry| entry.outputs.iter().any(|o| paths.contains(&o.path.key())));
                if names {
                    fs::remove_file(file.path())?;
                }
            }
        }
        Ok(())
    }
}

/// The outputs a finished job claimed, from the sink's receipts. `None` when one of its own files
/// is not (or no longer) its receipt, or it wrote nothing.
fn outputs_of(claims: &Claims, sink: &Sink) -> Option<Vec<CachedOutput>> {
    let mut outputs = Vec::with_capacity(claims.own.len() + claims.shared.len());
    for (at, writer) in &claims.own {
        let receipt = sink.receipt(at).filter(|r| r.by == *writer)?;
        outputs.push(CachedOutput { path: receipt.path, size: receipt.size, blake3: receipt.blake3, shared: false, writer: *writer });
    }
    if outputs.is_empty() {
        return None;
    }
    let mut seen: HashSet<String> = outputs.iter().map(|o| o.path.key()).collect();
    for at in &claims.shared {
        if !seen.insert(at.key()) {
            continue;
        }
        // The other writer's receipt is what a cold run of this job would also have left there.
        let receipt: Receipt = sink.receipt(at)?;
        outputs.push(CachedOutput { path: receipt.path, size: receipt.size, blake3: receipt.blake3, shared: true, writer: receipt.by });
    }
    Some(outputs)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn append(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(text.as_bytes())
}

/// Rows: `kind \t path \t size \t blake3 \t own|shared \t writer kind \t writer key`.
fn read_entry(text: &str) -> Option<Entry> {
    let mut entry: Option<Entry> = None;
    for line in text.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        let [kind, path, size, blake3, role, writer_kind, writer_key] = cols[..] else { return None };
        let kind = JobKind::from_label(kind)?;
        let output = CachedOutput {
            path: DataPath::new(path).ok()?,
            size: size.parse().ok()?,
            blake3: *blake3::Hash::from_hex(blake3).ok()?.as_bytes(),
            shared: match role {
                "own" => false,
                "shared" => true,
                _ => return None,
            },
            writer: JobRef { kind: JobKind::from_label(writer_kind)?, key: JobKey::from_hex(writer_key)? },
        };
        let entry = entry.get_or_insert_with(|| Entry { kind, outputs: Vec::new() });
        if entry.kind != kind {
            return None;
        }
        entry.outputs.push(output);
    }
    entry
}

fn entry_text(entry: &Entry) -> String {
    let mut text = String::new();
    for o in &entry.outputs {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            entry.kind.label(),
            o.path,
            o.size,
            hex(&o.blake3),
            if o.shared { "shared" } else { "own" },
            o.writer.kind.label(),
            o.writer.key.to_hex()
        ));
    }
    text
}

pub struct RunStart {
    snapshot: PathBuf,
}

/// Call before a run's first stage: forgets what an earlier run stored under `mod_root`, and clears
/// the cache log and mismatch file.
pub fn begin_run(mod_root: &Path) -> io::Result<()> {
    let not_found = |result: io::Result<()>| match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    };
    not_found(fs::remove_dir_all(mod_root.join(crate::sink::STORED_DIR)))?;
    for file in [CACHE_LOG, CACHE_MISMATCHES, RECEIPTS_AT_START] {
        not_found(fs::remove_file(mod_root.join(file)))?;
    }
    Ok(())
}

/// Copies the receipt store as the run found it and starts recording what the run stores (take it
/// after [`begin_run`], before the first stage).
pub fn snapshot_receipts(mod_root: &Path) -> io::Result<RunStart> {
    fs::create_dir_all(mod_root.join(crate::sink::STORED_DIR))?;
    let snapshot = mod_root.join(RECEIPTS_AT_START);
    match source_vfs::copy(mod_root.join(crate::sink::RECEIPT_STORE), &snapshot) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::write(&snapshot, "")?,
        Err(error) => return Err(error),
    }
    Ok(RunStart { snapshot })
}

pub fn read_log(mod_root: &Path) -> Vec<(String, CacheStats)> {
    let text = source_vfs::read_to_string(mod_root.join(CACHE_LOG)).unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split('\t').collect();
            let [kind, hits, ran, committed, verified, mismatches] = cols[..] else { return None };
            let n = |text: &str| text.parse::<u64>().ok();
            Some((
                kind.to_string(),
                CacheStats { hits: n(hits)?, ran: n(ran)?, committed: n(committed)?, verified: n(verified)?, mismatches: n(mismatches)? },
            ))
        })
        .collect()
}

pub fn read_mismatches(mod_root: &Path) -> Vec<String> {
    source_vfs::read_to_string(mod_root.join(CACHE_MISMATCHES)).unwrap_or_default().lines().map(str::to_string).collect()
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StaleReport {
    pub removed: Vec<DataPath>,
    /// Rows dropped whose file was gone, archive-only, or changed by something outside the sink
    /// (kept on disk).
    pub dropped: usize,
}

/// Deletes the outputs of the receipts the run started with that no stage of this run stored again: the plan no longer
/// produces them. A file is deleted only when it still has the receipt's size and blake3, so nothing a non-sink writer
/// changed is lost. Their rows leave the receipt store and the cache index. Call it only after a whole, successful run
/// of the full plan.
///
/// The snapshot and each store call's key list are sorted by path key and merged line by line, so memory grows with
/// the stale rows only.
pub fn remove_stale_outputs(mod_root: &Path, start: &RunStart) -> io::Result<StaleReport> {
    let mut segments = crate::sink::stored_segments(mod_root)?;
    let mut heads = segments.iter_mut().map(|s| s.next().transpose()).collect::<io::Result<Vec<Option<String>>>>()?;
    let data = mod_root.join("data");
    let mut report = StaleReport::default();
    let mut gone = Vec::new();
    for row in crate::sink::receipt_rows(&start.snapshot)? {
        let receipt = row?;
        let key = receipt.path.key();
        let mut stored = false;
        for (segment, head) in segments.iter_mut().zip(heads.iter_mut()) {
            while head.as_deref().is_some_and(|h| h < key.as_str()) {
                *head = segment.next().transpose()?;
            }
            stored |= head.as_deref() == Some(key.as_str());
        }
        if stored {
            continue;
        }
        let loose = data.join(receipt.path.as_str());
        match hash_file(&loose) {
            Ok((size, blake3)) if size == receipt.size && blake3 == receipt.blake3 => {
                fs::remove_file(&loose)?;
                report.removed.push(receipt.path.clone());
            }
            _ => report.dropped += 1,
        }
        gone.push(receipt.path);
    }
    crate::sink::remove_stored_receipts(mod_root, &gone)?;
    Cache::forget_paths(mod_root, &gone.iter().map(DataPath::key).collect())?;
    Ok(report)
}

#[cfg(test)]
mod tests;
