use crate::error::{Error, Result};
use crate::fs::{reject_links, relative_path};
use crate::keys::transaction_key;
use crate::library::ModRow;
use crate::op::Op;
use crate::package;
use crate::plugin_inventory::Scope;
use crate::text::fold;
use crate::trees::DataTree;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provider {
    pub mod_id: String,
    pub name: String,
    pub priority: i64,
    pub enabled: bool,
    pub hidden: bool,
    pub path: String,
    pub size: u64,
    pub modified: i64,
}

impl Provider {
    pub(crate) fn active(&self) -> bool {
        self.enabled && !self.hidden
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub providers: Vec<Provider>,
}

impl FileEntry {
    /// Enabled, unhidden providers in priority order.
    pub fn active(&self) -> Vec<&Provider> {
        self.providers.iter().filter(|p| p.active()).collect()
    }

    /// The last active provider.
    pub fn winner(&self) -> Option<&Provider> {
        self.providers.iter().rev().find(|p| p.active())
    }

    fn winner_index(&self) -> Option<usize> {
        self.providers.iter().rposition(Provider::active)
    }
}

/// `(id, source, kind, priority, enabled)` of a mod row: what an index was built from.
pub type RowSignature = (String, String, String, i64, bool);

pub fn rows_signature(rows: &[ModRow]) -> Vec<RowSignature> {
    rows.iter()
        .map(|r| {
            (
                r.id.clone(),
                r.source.clone(),
                r.kind.clone(),
                r.priority,
                r.enabled,
            )
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataSource {
    pub id: String,
    pub name: String,
    pub source: String,
    pub kind: String,
    pub priority: i64,
    pub enabled: bool,
}

impl From<&ModRow> for DataSource {
    fn from(row: &ModRow) -> Self {
        Self {
            id: row.id.clone(),
            name: row.name.clone(),
            source: row.source.clone(),
            kind: row.kind.clone(),
            priority: row.priority,
            enabled: row.enabled,
        }
    }
}

const MODES: [&str; 7] = [
    "all",
    "conflicts",
    "winning",
    "losing",
    "uncontested",
    "inactive",
    "hidden",
];

static NEXT_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub struct FileIndex {
    pub profile_id: String,
    pub profile_name: String,
    pub files: Vec<FileEntry>,
    pub issues: Vec<String>,
    pub signature: Vec<RowSignature>,
    pub unavailable_mod_ids: Vec<String>,
    /// Paths of `files` as a Data tree; entries index into `files`.
    pub tree: Option<DataTree>,
    /// Unique per index for the process lifetime, so caches can key on it without pointer reuse.
    pub serial: u64,
    by_path: HashMap<String, usize>,
    filter_key: Option<(String, String, String)>,
    filtered: Vec<usize>,
    visible: BTreeSet<String>,
}

impl FileIndex {
    pub fn new(
        profile_id: String,
        profile_name: String,
        files: Vec<FileEntry>,
        issues: Vec<String>,
        signature: Vec<RowSignature>,
        unavailable_mod_ids: Vec<String>,
        tree: Option<DataTree>,
    ) -> Self {
        let by_path = files
            .iter()
            .enumerate()
            .map(|(i, e)| (e.path.clone(), i))
            .collect();
        Self {
            profile_id,
            profile_name,
            files,
            issues,
            signature,
            unavailable_mod_ids,
            tree,
            serial: NEXT_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            by_path,
            filter_key: None,
            filtered: Vec::new(),
            visible: BTreeSet::new(),
        }
    }

    /// `(overwrites, overwritten_by)` mod ids for `mod_id`: others it beats / that beat it on a shared file.
    pub fn overlaps(&self, mod_id: &str) -> (BTreeSet<String>, BTreeSet<String>) {
        let (mut beats, mut beaten_by) = (BTreeSet::new(), BTreeSet::new());
        for entry in &self.files {
            let active = entry.active();
            let Some(at) = active.iter().position(|p| p.mod_id == mod_id) else { continue };
            for (i, p) in active.iter().enumerate().filter(|(i, _)| *i != at) {
                let set = if i < at { &mut beats } else { &mut beaten_by };
                set.insert(p.mod_id.clone());
            }
        }
        (beats, beaten_by)
    }

    pub fn entry(&self, path: &str) -> Option<&FileEntry> {
        self.by_path.get(path).map(|&i| &self.files[i])
    }

    /// The entry for `path` when the last `filtered` call listed it.
    pub fn selected(&self, path: &str) -> Option<&FileEntry> {
        if self.visible.contains(path) {
            self.entry(path)
        } else {
            None
        }
    }

    /// Entries matching the mode, optional provider and text query, without touching the cache.
    pub fn matching(&self, query: &str, mode: &str, mod_id: &str) -> Result<Vec<&FileEntry>> {
        Ok(self.matching_indexes(query, mode, mod_id)?.into_iter().map(|i| &self.files[i]).collect())
    }

    fn matching_indexes(&self, query: &str, mode: &str, mod_id: &str) -> Result<Vec<usize>> {
        if !MODES.contains(&mode) {
            return Err(Error::invalid("Unknown file inspection filter."));
        }
        let folded = fold(query);
        let mut result = Vec::new();
        for (index, entry) in self.files.iter().enumerate() {
            let selected = entry
                .providers
                .iter()
                .enumerate()
                .filter(|(_, p)| mod_id.is_empty() || p.mod_id == mod_id)
                .collect::<Vec<_>>();
            if selected.is_empty() {
                continue;
            }
            let winner = entry.winner_index();
            let active = entry.providers.iter().filter(|p| p.active()).count();
            let mut wins = false;
            let mut loses = false;
            let mut hidden = false;
            for (i, p) in selected {
                hidden |= p.hidden;
                wins |= Some(i) == winner;
                loses |= p.active() && Some(i) != winner;
            }
            let matches = match mode {
                "all" => true,
                "conflicts" => active > 1,
                "winning" => winner.is_some() && wins,
                "losing" => winner.is_some() && loses,
                "uncontested" => active == 1,
                "inactive" => winner.is_none(),
                _ => hidden,
            };
            let mut label = entry.path.clone();
            for p in &entry.providers {
                label.push(' ');
                label.push_str(&p.name);
            }
            if matches && (query.is_empty() || fold(&label).contains(&folded)) {
                result.push(index);
            }
        }
        Ok(result)
    }

    /// Like `matching`, but the result is cached until the arguments change.
    pub fn filtered(&mut self, query: &str, mode: &str, mod_id: &str) -> Result<Vec<&FileEntry>> {
        let key = (fold(query), mode.to_owned(), mod_id.to_owned());
        if self.filter_key.as_ref() != Some(&key) {
            let result = self.matching_indexes(query, mode, mod_id)?;
            self.visible = result.iter().map(|&i| self.files[i].path.clone()).collect();
            self.filtered = result;
            self.filter_key = Some(key);
        }
        Ok(self.filtered.iter().map(|&i| &self.files[i]).collect())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct IndexOptions {
    pub include_disabled: bool,
    pub include_context: bool,
    pub build_tree: bool,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            include_disabled: true,
            include_context: true,
            build_tree: true,
        }
    }
}

struct Candidate {
    id: String,
    name: String,
    priority: i64,
    enabled: bool,
    hidden: bool,
    path: PathBuf,
    size: u64,
    modified: i64,
}

fn inspect_source(root: &Path, op: &Op) -> Result<package::Package> {
    if !root.is_absolute() || !crate::executables::local_mod_target(root)? {
        return Err(Error::invalid(
            "Data providers require absolute ordinary local folders.",
        ));
    }
    reject_links(root)?;
    if !root.is_dir() {
        return Err(Error::invalid("The source is not an ordinary mod folder."));
    }
    package::directory(root, op.cancel)
}

pub fn build_index(
    scope: &Scope,
    profile_id: &str,
    op: &Op,
    options: IndexOptions,
) -> Result<FileIndex> {
    let snapshot = scope.snapshot(profile_id, false)?;
    let profile = &snapshot.profile;
    let mut sources = snapshot
        .rows
        .iter()
        .map(DataSource::from)
        .collect::<Vec<_>>();
    let game = snapshot.configuration["game"]["gamepath"]
        .as_str()
        .unwrap_or("");
    let mut game_available = false;
    if !game.is_empty() && options.include_context {
        let root = PathBuf::from(game);
        if !root.is_absolute() || !crate::executables::local_mod_target(&root)? {
            return Err(Error::invalid(
                "Data game directory must be an absolute path on a local drive.",
            ));
        }
        reject_links(&root)?;
        let data = root.join("Data");
        if data.is_dir() {
            sources.insert(
                0,
                DataSource {
                    id: "game".into(),
                    name: "Game Data".into(),
                    source: data.to_string_lossy().into_owned(),
                    kind: "game".into(),
                    priority: -1,
                    enabled: true,
                },
            );
            game_available = true;
        }
    }
    let overwrite = scope
        .root()
        .join("runtime")
        .join("profiles")
        .join(transaction_key(profile_id)?)
        .join("overwrite");
    reject_links(&overwrite)?;
    if options.include_context && overwrite.is_dir() {
        let priority = snapshot.rows.iter().map(|r| r.priority).max().unwrap_or(0) + 1;
        sources.push(DataSource {
            id: "overwrite".into(),
            name: "Runtime overwrite".into(),
            source: overwrite.to_string_lossy().into_owned(),
            kind: "runtime".into(),
            priority,
            enabled: true,
        });
    }
    if sources.len() > 100_000 {
        return Err(Error::invalid(
            "Data inventory exceeds its 100,000-provider limit.",
        ));
    }
    let mut providers = BTreeMap::<String, Vec<Candidate>>::new();
    let mut display = BTreeMap::new();
    let mut issues = Vec::new();
    let mut count = 0;
    let mut unavailable = Vec::new();
    if !game_available {
        for name in scope.unmanaged_names(profile_id)? {
            issues.push(format!("Unmanaged game content is not indexed: {name}"));
        }
    }
    let started = std::sync::atomic::AtomicUsize::new(0);
    let walked = par_map(&sources, |source| {
        let skipped = source.kind == "separator"
            || (!source.enabled && !options.include_disabled)
            || source.kind == "foreign"
            || source.source.is_empty();
        if skipped || op.check().is_err() {
            return None;
        }
        let index = started.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        op.report(
            Some(index as f64 / sources.len().max(1) as f64),
            &format!("Indexing {}", source.name),
        );
        Some(inspect_source(Path::new(&source.source), op))
    });
    for (source, walked) in sources.iter().zip(walked) {
        op.check()?;
        if source.kind == "separator" || (!source.enabled && !options.include_disabled) {
            continue;
        }
        if source.kind == "foreign" {
            issues.push(format!(
                "Unmanaged game content is not indexed: {}",
                source.name
            ));
            continue;
        }
        if source.source.is_empty() {
            issues.push(format!("Unavailable imported source: {}", source.name));
            unavailable.push(source.id.clone());
            continue;
        }
        let root = PathBuf::from(&source.source);
        // Only a cancelled walk leaves an inspected source without a result.
        let package = match walked.unwrap_or_else(|| Err(Error::cancelled())) {
            Ok(package) => package,
            Err(error) => {
                op.check()?;
                if error.is_cancelled() {
                    return Err(error);
                }
                if matches!(error, Error::Invalid(_) | Error::Io(_)) {
                    issues.push(format!("Unindexed source {}: {error}", source.name));
                    unavailable.push(source.id.clone());
                    continue;
                }
                return Err(error);
            }
        };
        let signatures = package.signatures();
        for relative in package.files().values() {
            op.check()?;
            let lower = fold(relative);
            if lower == "meta.ini"
                || lower.starts_with("fomod/")
                || ["plugins.txt", "loadorder.txt", "archives.txt"].contains(&lower.as_str())
            {
                continue;
            }
            let hidden = relative.split('/').any(|p| fold(p).ends_with(".mohidden"));
            let logical = relative
                .split('/')
                .map(|p| {
                    if fold(p).ends_with(".mohidden") {
                        &p[..p.len() - 9]
                    } else {
                        p
                    }
                })
                .collect::<Vec<_>>()
                .join("/");
            if logical.is_empty() {
                continue;
            }
            relative_path(&logical, false)?;
            let canonical = fold(&logical);
            let (size, modified) = signatures[&lower];
            let path = relative.split('/').fold(root.clone(), |p, c| p.join(c));
            providers
                .entry(canonical.clone())
                .or_default()
                .push(Candidate {
                    id: source.id.clone(),
                    name: source.name.clone(),
                    priority: source.priority,
                    enabled: source.enabled,
                    hidden,
                    path,
                    size,
                    modified: modified as i64,
                });
            display.entry(canonical).or_insert(logical);
            count += 1;
            if count > 1_000_000 || providers.len() > 500_000 {
                return Err(Error::invalid(
                    "File inspection exceeds the 1,000,000-provider / 500,000-path limit.",
                ));
            }
        }
    }
    op.check()?;
    let current = scope.snapshot(profile_id, false)?;
    let signature = rows_signature(&snapshot.rows);
    if rows_signature(&current.rows) != signature
        || current.profile.files != profile.files
        || current.configuration != snapshot.configuration
    {
        return Err(Error::invalid(
            "Profile organization changed during indexing; refresh the file view.",
        ));
    }
    let mut files = Vec::new();
    for (name, mut items) in providers {
        items.sort_by(|a, b| (a.priority, &a.id, a.hidden).cmp(&(b.priority, &b.id, b.hidden)));
        files.push(FileEntry {
            path: display[&name].clone(),
            providers: items
                .into_iter()
                .map(|p| Provider {
                    mod_id: p.id,
                    name: p.name,
                    priority: p.priority,
                    enabled: p.enabled,
                    hidden: p.hidden,
                    path: p.path.to_string_lossy().into_owned(),
                    size: p.size,
                    modified: p.modified,
                })
                .collect(),
        });
    }
    let tree = if options.build_tree {
        Some(DataTree::filtered(
            files.iter().map(|e| &e.path),
            |i| files[i].winner().is_some(),
            op.cancel,
        )?)
    } else {
        None
    };
    op.check()?;
    Ok(FileIndex::new(
        profile.id.clone(),
        profile.name.clone(),
        files,
        issues,
        signature,
        unavailable,
        tree,
    ))
}

/// `items.iter().map(f)` in order, over half the available cores: scans are latency bound on
/// per-directory and per-file metadata calls, and must not peg every core while a game runs.
pub(crate) fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1)).min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut results: Vec<(usize, R)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(item) = items.get(index) else { break done };
                        done.push((index, f(item)));
                    }
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().expect("scan worker panicked")).collect()
    });
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

/// Opens Explorer on the provider's file after checking it is still the one that was indexed.
pub fn reveal(provider: &Provider) -> Result<()> {
    let path = std::path::absolute(&provider.path)?;
    reject_links(&path)?;
    if !path.is_file()
        || package::signature(&path)? != (provider.size, i128::from(provider.modified))
    {
        return Err(Error::invalid(
            "Source file changed or disappeared. Refresh inspection before revealing it.",
        ));
    }
    std::process::Command::new("explorer.exe")
        .arg(format!("/select,{}", path.display()))
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod overlap_tests {
    use super::*;

    fn provider(id: &str, priority: i64, enabled: bool) -> Provider {
        Provider { mod_id: id.into(), name: id.into(), priority, enabled, hidden: false, path: String::new(), size: 0, modified: 0 }
    }

    #[test]
    fn overlaps_split_by_priority_and_skip_disabled_mods() {
        let entry = |path: &str, ps: Vec<Provider>| FileEntry { path: path.into(), providers: ps };
        let files = vec![
            entry("a.nif", vec![provider("low", 1, true), provider("mid", 2, true), provider("high", 3, true)]),
            entry("b.dds", vec![provider("mid", 2, true), provider("off", 4, false)]),
        ];
        let index = FileIndex::new("p".into(), "p".into(), files, vec![], vec![], vec![], None);
        let (beats, beaten) = index.overlaps("mid");
        assert_eq!(beats.into_iter().collect::<Vec<_>>(), ["low"]);
        assert_eq!(beaten.into_iter().collect::<Vec<_>>(), ["high"]);
        assert_eq!(index.overlaps("off"), Default::default());
    }
}
