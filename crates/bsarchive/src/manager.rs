//! Unified lookup across every BA2 and BSA in one or more Data folders.
//! Port of `creation_lib.ba2.ba2_manager.BA2Manager` without its on-disk routing cache.

use crate::archive_api::{ArchiveInfo, archive_info, extract_one_impl, list_archive_files};
use rayon::prelude::*;
use std::{
    collections::{BTreeMap, HashSet, btree_map::Entry},
    fs,
    path::{Path, PathBuf},
};

const ARCHIVE_EXTENSIONS: [&str; 2] = ["ba2", "bsa"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveSummary {
    pub name: String,
    pub path: PathBuf,
    pub archive_type: String,
    pub files: usize,
}

struct IndexedArchive {
    path: PathBuf,
    archive_type: String,
    files: usize,
}

#[derive(Default)]
pub struct BA2Manager {
    pending: Vec<PathBuf>,
    /// Canonical lowercase paths of every archive ever queued, so rescans skip them.
    known: HashSet<String>,
    /// Read archives in scan order; earlier archives win name collisions.
    indexed: Vec<IndexedArchive>,
    /// Normalized member path to the index of the archive that provides it.
    file_index: BTreeMap<String, usize>,
}

impl BA2Manager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn archive_count(&self) -> usize {
        self.indexed.len() + self.pending.len()
    }

    pub fn total_file_count(&mut self) -> usize {
        self.ensure_loaded();
        self.file_index.len()
    }

    pub fn archives(&mut self) -> Vec<ArchiveSummary> {
        self.ensure_loaded();
        self.indexed
            .iter()
            .map(|archive| ArchiveSummary {
                name: archive
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                path: archive.path.clone(),
                archive_type: archive.archive_type.clone(),
                files: archive.files,
            })
            .collect()
    }

    /// Queues the archives in each directory and its `Data` subfolder without reading them.
    pub fn scan_directories(&mut self, dirs: &[PathBuf]) {
        for dir in dirs {
            self.collect_dir(dir);
            let data_dir = dir.join("Data");
            if data_dir != *dir && data_dir.is_dir() {
                self.collect_dir(&data_dir);
            }
        }
    }

    /// Extracts a member from the first archive that provides it. `Ok(None)` means no archive has it.
    pub fn find(&mut self, path: &str) -> Result<Option<Vec<u8>>, String> {
        self.ensure_loaded();
        let key = lookup_key(path);
        let Some(&index) = self.file_index.get(&key) else {
            return Ok(None);
        };
        extract_one_impl(&self.indexed[index].path, &key).map(Some)
    }

    pub fn has_file(&mut self, path: &str) -> bool {
        self.ensure_loaded();
        self.file_index.contains_key(&lookup_key(path))
    }

    /// Lists indexed member paths, lowercased and `/`-separated, filtered by prefix and suffix.
    pub fn list_files(&mut self, prefix: &str, suffix: &str) -> Vec<String> {
        self.ensure_loaded();
        let prefix = normalize(prefix);
        let suffix = suffix.to_lowercase();
        self.file_index
            .keys()
            .filter(|key| key.starts_with(&prefix) && key.ends_with(&suffix))
            .cloned()
            .collect()
    }

    pub fn close_all(&mut self) {
        *self = Self::default();
    }

    fn collect_dir(&mut self, dir: &Path) {
        if !dir.is_dir() {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|entry| entry.path()).collect();
        paths.sort_by_key(|path| path.to_string_lossy().to_lowercase());
        for path in paths {
            if !is_archive_file(&path) || !self.known.insert(dedup_key(&path)) {
                continue;
            }
            self.pending.push(path);
        }
    }

    fn ensure_loaded(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let pending = core::mem::take(&mut self.pending);
        let read: Vec<_> = pending.into_par_iter().map(|path| read_archive(&path)).collect();
        for (path, archive_type, members) in read.into_iter().flatten() {
            let index = self.indexed.len();
            let mut files = 0;
            for member in members {
                if let Entry::Vacant(slot) = self.file_index.entry(member) {
                    slot.insert(index);
                    files += 1;
                }
            }
            self.indexed.push(IndexedArchive {
                path,
                archive_type,
                files,
            });
        }
    }
}

fn read_archive(path: &Path) -> Option<(PathBuf, String, Vec<String>)> {
    let info = archive_info(path).ok()?;
    let members = list_archive_files(path).ok()?;
    Some((
        path.to_path_buf(),
        archive_type(&info),
        members.iter().map(|member| normalize(member)).collect(),
    ))
}

fn archive_type(info: &ArchiveInfo) -> String {
    if info.format == "tes4" {
        return if info.version == 0 {
            "BSA".to_string()
        } else {
            format!("BSA_v{}", info.version)
        };
    }
    for (suffix, name) in [("_dx10", "DX10"), ("_gnrl", "GNRL"), ("_gnmf", "GNMF")] {
        if info.format.ends_with(suffix) {
            return name.to_string();
        }
    }
    info.format.to_string()
}

fn is_archive_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                ARCHIVE_EXTENSIONS
                    .iter()
                    .any(|known| extension.eq_ignore_ascii_case(known))
            })
}

fn dedup_key(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_lowercase()
}

fn normalize(path: &str) -> String {
    path.to_lowercase().replace('\\', "/")
}

fn lookup_key(path: &str) -> String {
    let mut key = normalize(path).trim().to_string();
    for prefix in ["data/", "./"] {
        if let Some(rest) = key.strip_prefix(prefix) {
            key = rest.to_string();
        }
    }
    key
}
