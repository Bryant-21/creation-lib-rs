//! Data-relative asset lookup across loose roots, then BA2/BSA archives.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bsarchive_native::ArchiveReader;
use rustc_hash::FxHashMap;

use crate::error::{PrevisError, Result};

pub struct AssetResolver {
    loose_roots: Vec<PathBuf>,
    archives: Vec<Mutex<ArchiveReader>>,
    archive_index: FxHashMap<String, (usize, String)>,
    archives_stamp: u64,
}

/// Size and modification time of a file, 0 when it cannot be read: what tells
/// a replaced file apart.
pub fn file_stamp(path: &Path) -> u64 {
    let modified = source_vfs::modified(path)
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos() as u64);
    source_vfs::len(path).map_or(0, |len| len.rotate_left(32) ^ modified)
}

pub fn normalize(relative: &str) -> String {
    relative.replace('/', "\\").trim_start_matches('\\').to_ascii_lowercase()
}

/// Model paths from records are relative to `meshes\`; reject escapes.
pub fn mesh_path(model: &str) -> Result<String> {
    let normalized = model.replace('/', "\\");
    let parts: Vec<&str> = normalized.split('\\').filter(|p| !p.is_empty()).collect();
    if normalized.contains(':') || normalized.starts_with('\\') || parts.iter().any(|p| *p == "..") {
        return Err(PrevisError::invalid(format!("unsafe model path: {model}")));
    }
    if parts.first().is_some_and(|p| p.eq_ignore_ascii_case("meshes")) {
        Ok(parts.join("\\"))
    } else {
        Ok(format!("meshes\\{}", parts.join("\\")))
    }
}

impl AssetResolver {
    pub fn new(loose_roots: Vec<PathBuf>, archive_paths: &[PathBuf]) -> Result<Self> {
        let mut archives = Vec::with_capacity(archive_paths.len());
        let mut archive_index = FxHashMap::default();
        let mut archives_stamp = 0xcbf2_9ce4_8422_2325u64;
        for (index, path) in archive_paths.iter().enumerate() {
            for byte in path.to_string_lossy().bytes().chain(file_stamp(path).to_le_bytes()) {
                archives_stamp = (archives_stamp ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
            let reader = ArchiveReader::open(path)
                .map_err(|e| PrevisError::invalid(format!("{}: {e}", path.display())))?;
            for name in reader.list_files() {
                // First archive in the list wins, matching the caller's priority order.
                archive_index.entry(normalize(&name)).or_insert((index, name));
            }
            archives.push(Mutex::new(reader));
        }
        Ok(Self {
            loose_roots,
            archives,
            archive_index,
            archives_stamp,
        })
    }

    pub fn archives_stamp(&self) -> u64 {
        self.archives_stamp
    }

    /// The [`file_stamp`] of the loose file that wins for `relative`, 0 when it comes from an archive or nowhere.
    pub fn loose_stamp(&self, relative: &str) -> u64 {
        self.loose_path(relative).map_or(0, |path| file_stamp(&path))
    }

    pub fn loose_path(&self, relative: &str) -> Option<PathBuf> {
        let relative = normalize(relative);
        self.loose_roots.iter().find_map(|root| {
            let candidate = root.join(Path::new(&relative.replace('\\', std::path::MAIN_SEPARATOR_STR)));
            source_vfs::is_file(&candidate).then_some(candidate)
        })
    }

    pub fn read(&self, relative: &str) -> Result<Option<Vec<u8>>> {
        if let Some(path) = self.loose_path(relative) {
            return source_vfs::read(&path)
                .map(Some)
                .map_err(|e| PrevisError::io(path.display().to_string(), e));
        }
        let Some((index, name)) = self.archive_index.get(&normalize(relative)) else {
            return Ok(None);
        };
        let reader = self.archives[*index].lock().unwrap_or_else(|p| p.into_inner());
        reader
            .read_file(name)
            .map(Some)
            .map_err(|e| PrevisError::invalid(format!("{relative}: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_paths_gain_the_meshes_prefix_once_and_reject_escapes() {
        {
            assert_eq!(mesh_path("Architecture\\Wall.nif").unwrap(), "meshes\\Architecture\\Wall.nif");
            assert_eq!(mesh_path("Meshes/Architecture/Wall.nif").unwrap(), "Meshes\\Architecture\\Wall.nif");
        }
        {
            assert!(mesh_path("..\\secret.nif").is_err());
            assert!(mesh_path("C:\\x.nif").is_err());
        }
    }
}
