//! Process-wide memo caches for the AnimTextData emitters.
//!
//! Bucket writers run per subgraph, but their inputs are shared: ~13 subgraphs resolve to the same
//! core behavior, a race's subgraphs share one skeleton, and neighbours share most of their clip
//! closure. Re-parsing per subgraph dominates wall-clock on a full conversion.
//!
//! Two levels are cached:
//! * whole parsed packfiles for behavior files (a few hundred; the parse and string-index
//!   derivation are the expensive part);
//! * small derived values for animation clips (reference frame, annotations, stance bodies), since
//!   retaining ~10k parsed clip graphs would cost gigabytes.
//!
//! Keys are normalized on-disk paths, so different roots or letter case hit one entry.
//! [`clear_all`] frees everything once generation finishes.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, OnceLock, RwLock};

use havok_native::hkx::{HkxFile, read_packfile};

/// Path-keyed memo. `T` is the (cheaply cloneable) cached value: an `Arc`, an `Option<Arc<_>>`, or
/// a small owned value.
///
/// Only the map lookup is locked; the value is built through a per-entry `OnceLock`, so concurrent
/// rayon workers building different files never serialize on each other, and two workers racing
/// the same file build it once.
pub(super) struct FileMemo<T: Clone> {
    entries: OnceLock<RwLock<HashMap<String, Arc<OnceLock<T>>>>>,
}

impl<T: Clone> FileMemo<T> {
    pub(super) const fn new() -> Self {
        Self {
            entries: OnceLock::new(),
        }
    }

    pub(super) fn get_or_init(&self, key: &str, build: impl FnOnce() -> T) -> T {
        let entries = self.entries.get_or_init(Default::default);
        // Hits dominate and the callers are heavily threaded, so the hit path must not serialize: look
        // the slot up under a shared read lock and take the write lock only to insert a new one.
        let existing = entries
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .cloned();
        let slot = match existing {
            Some(slot) => slot,
            None => entries
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entry(key.to_owned())
                .or_insert_with(|| Arc::new(OnceLock::new()))
                .clone(),
        };
        slot.get_or_init(build).clone()
    }

    pub(super) fn clear(&self)
    where
        T: Send + Sync + 'static,
    {
        let Some(entries) = self.entries.get() else { return };
        let entries = std::mem::take(&mut *entries.write().unwrap_or_else(|e| e.into_inner()));
        if entries.is_empty() {
            return;
        }
        // Freeing a full run's parses takes seconds on one thread; nothing waits for it.
        std::thread::spawn(move || drop(entries));
    }

    pub(super) fn remove(&self, key: &str) {
        self.entries.get_or_init(Default::default)
            .write().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(key);
    }

    fn replace(&self, key: String, value: T) {
        self.entries.get_or_init(Default::default)
            .write().unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, Arc::new(OnceLock::from(value)));
    }
}

pub(super) fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase()
}

type ParsedBehavior = Option<Arc<HkxFile>>;
type DeferredParse = LazyLock<ParsedBehavior, Box<dyn FnOnce() -> ParsedBehavior + Send + Sync>>;

#[derive(Clone)]
enum Behavior {
    Parsed(ParsedBehavior),
    Written(Arc<DeferredParse>),
}

impl Behavior {
    fn parsed(self) -> ParsedBehavior {
        match self {
            Self::Parsed(parsed) => parsed,
            Self::Written(deferred) => LazyLock::force(&deferred).clone(),
        }
    }
}

static BEHAVIORS: FileMemo<Behavior> = FileMemo::new();

/// Reads and parses a behavior `.hkx`, memoized. `None` for an unreadable file or one that is not
/// a packfile; that is cached too, so a missing file is not re-probed per subgraph.
pub(super) fn behavior_packfile(path: &Path) -> Option<Arc<HkxFile>> {
    BEHAVIORS.get_or_init(&path_key(path), || {
        let parsed = source_vfs::read(path).ok().and_then(|bytes| read_packfile(&bytes).ok());
        Behavior::Parsed(parsed.map(Arc::new))
    }).parsed()
}

pub(super) fn cached_behavior(path: &Path) -> ParsedBehavior {
    let entry = BEHAVIORS.entries.get()?.read().unwrap_or_else(|e| e.into_inner())
        .get(&path_key(path))?.clone();
    entry.get()?.clone().parsed()
}

/// The writer reassigns offsets and materializes omitted members. Readers need its canonical
/// packfile, including fresh source bytes and fixups for any later rewrite.
pub(super) fn write_behavior(path: &Path, bytes: Vec<u8>) -> Result<(), String> {
    if let Err(error) = std::fs::write(path, &bytes) {
        invalidate_behavior(path);
        return Err(format!("{}: {error}", path.display()));
    }
    let parse: Box<dyn FnOnce() -> ParsedBehavior + Send + Sync> =
        Box::new(move || read_packfile(&bytes).ok().map(Arc::new));
    BEHAVIORS.replace(path_key(path), Behavior::Written(Arc::new(LazyLock::new(parse))));
    Ok(())
}

pub(super) fn invalidate_behavior(path: &Path) {
    BEHAVIORS.remove(&path_key(path));
}

pub(super) fn clear_derived() {
    super::graph::clear_listing_memo();
    super::offsets::clear_clip_memo();
    super::speed::clear_behavior_memo();
    super::stance::clear_stance_memo();
    super::sync::clear_sync_memo();
}

/// Drops every memoized entry. Called once AnimTextData generation completes so the retained
/// packfiles and clip data do not follow the run into later conversion phases.
pub fn clear_all() {
    BEHAVIORS.clear();
    clear_derived();
}

pub(super) struct GenerationMemos;

impl GenerationMemos {
    pub(super) fn begin() -> Self {
        // Independent invocations may see replacement files or newly readable paths.
        clear_all();
        Self
    }
}

impl Drop for GenerationMemos {
    fn drop(&mut self) {
        clear_all();
    }
}
