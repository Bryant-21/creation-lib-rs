use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum AssetLocation {
    Loose(PathBuf),
    #[cfg(feature = "archive-assets")]
    Archive {
        archive_path: PathBuf,
        member_path: String,
    },
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ResolvedAsset {
    logical_path: String,
    location: AssetLocation,
}

impl ResolvedAsset {
    pub fn loose(logical_path: impl Into<String>, path: PathBuf) -> Self {
        Self {
            logical_path: normalize_relative(&logical_path.into()),
            location: AssetLocation::Loose(path),
        }
    }

    pub fn logical_path(&self) -> &str {
        &self.logical_path
    }

    pub fn loose_path(&self) -> Option<&Path> {
        match &self.location {
            AssetLocation::Loose(path) => Some(path),
            #[cfg(feature = "archive-assets")]
            AssetLocation::Archive { .. } => None,
        }
    }

    pub fn label(&self) -> String {
        match &self.location {
            AssetLocation::Loose(path) => path.display().to_string(),
            #[cfg(feature = "archive-assets")]
            AssetLocation::Archive {
                archive_path,
                member_path,
                ..
            } => format!("{}!{member_path}", archive_path.display()),
        }
    }
}

struct AssetResolver {
    loose_dirs: Vec<PathBuf>,
    #[cfg(feature = "archive-assets")]
    archive_paths: Vec<PathBuf>,
    /// Each archive stays open for the run: reopening a multi-GB BA2 per member read parses its index every time.
    #[cfg(feature = "archive-assets")]
    archives: Vec<bsarchive_native::archive_api::ArchiveReader>,
    #[cfg(feature = "archive-assets")]
    archive_members: HashMap<String, usize>,
}

impl AssetResolver {
    fn open(sources: &[PathBuf]) -> anyhow::Result<Self> {
        // Loose roots may first appear between worlds while the archive index stays alive.
        let loose_dirs = sources
            .iter()
            .filter(|path| !source_vfs::is_file(&path))
            .cloned()
            .collect();

        #[cfg(feature = "archive-assets")]
        {
            let mut archive_paths = Vec::new();
            let mut archives = Vec::new();
            let mut archive_members = HashMap::new();
            for archive_path in sources.iter().filter(|path| is_ba2(path)) {
                let archive = bsarchive_native::archive_api::ArchiveReader::open(archive_path)
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "index LOD asset archive {}: {error}",
                            archive_path.display()
                        )
                    })?;
                let archive_index = archive_paths.len();
                for member_path in archive.list_files() {
                    let key = normalize_relative(&member_path);
                    if is_lod_asset_member(&key) {
                        archive_members.insert(key, archive_index);
                    }
                }
                archive_paths.push(archive_path.clone());
                archives.push(archive);
            }
            return Ok(Self {
                loose_dirs,
                archive_paths,
                archives,
                archive_members,
            });
        }

        #[cfg(not(feature = "archive-assets"))]
        {
            if let Some(path) = sources.iter().find(|path| is_ba2(path)) {
                anyhow::bail!(
                    "LOD BA2 asset source requires the archive-assets feature: {}",
                    path.display()
                );
            }
            Ok(Self { loose_dirs })
        }
    }

    fn resolve(&self, relative: &str) -> Option<ResolvedAsset> {
        let logical_path = normalize_relative(relative);
        if logical_path.is_empty() {
            return None;
        }
        for directory in &self.loose_dirs {
            let candidate = directory.join(logical_path.replace('/', "\\"));
            if source_vfs::is_file(&candidate) {
                return Some(ResolvedAsset::loose(logical_path, candidate));
            }
            // Windows paths are already case-insensitive; the directory walk only costs time there
            // (minutes over a load order's hundred mod folders).
            if cfg!(windows) {
                continue;
            }
            if let Some(path) = resolve_case_insensitive(directory, &logical_path) {
                return Some(ResolvedAsset::loose(logical_path, path));
            }
        }

        #[cfg(feature = "archive-assets")]
        if let Some(archive_index) = self.archive_members.get(&logical_path) {
            let archive_path = self.archive_paths.get(*archive_index)?;
            return Some(ResolvedAsset {
                logical_path: logical_path.clone(),
                location: AssetLocation::Archive {
                    archive_path: archive_path.clone(),
                    member_path: logical_path,
                },
            });
        }
        None
    }

    fn read(&self, asset: &ResolvedAsset) -> anyhow::Result<Vec<u8>> {
        match &asset.location {
            AssetLocation::Loose(path) => source_vfs::read(path)
                .map_err(|error| anyhow::anyhow!("read {}: {error}", path.display())),
            #[cfg(feature = "archive-assets")]
            AssetLocation::Archive {
                archive_path,
                member_path,
            } => self
                .archive_paths
                .iter()
                .position(|path| path == archive_path)
                .map_or_else(
                    || bsarchive_native::extract_one_impl(archive_path, member_path),
                    |index| self.archives[index].read_file(member_path),
                )
                .map_err(|error| {
                    anyhow::anyhow!("read {}!{member_path}: {error}", archive_path.display())
                }),
        }
    }
}

struct ResolverEntry {
    resolver: Option<Arc<AssetResolver>>,
    active_runs: usize,
}

static RESOLVERS: LazyLock<Mutex<HashMap<Vec<PathBuf>, ResolverEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub struct AssetRunGuard {
    key: Vec<PathBuf>,
}

impl Drop for AssetRunGuard {
    fn drop(&mut self) {
        let mut resolvers = RESOLVERS.lock().unwrap_or_else(|error| error.into_inner());
        let remove = if let Some(entry) = resolvers.get_mut(&self.key) {
            entry.active_runs = entry.active_runs.saturating_sub(1);
            entry.active_runs == 0
        } else {
            false
        };
        if remove {
            resolvers.remove(&self.key);
        }
    }
}

/// Retains indexes first opened by a world without moving archive I/O ahead of world enumeration.
pub fn retain(sources: &[PathBuf]) -> AssetRunGuard {
    let key = sources.to_vec();
    let mut resolvers = RESOLVERS.lock().unwrap_or_else(|error| error.into_inner());
    let entry = resolvers.entry(key.clone()).or_insert_with(|| ResolverEntry {
        resolver: None,
        active_runs: 0,
    });
    entry.active_runs += 1;
    AssetRunGuard { key }
}

pub fn prepare(sources: &[PathBuf]) -> anyhow::Result<AssetRunGuard> {
    let key = sources.to_vec();
    let mut resolvers = RESOLVERS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(entry) = resolvers.get_mut(&key) {
        if entry.resolver.is_none() {
            entry.resolver = Some(Arc::new(AssetResolver::open(sources)?));
        }
        entry.active_runs += 1;
        return Ok(AssetRunGuard { key });
    }
    let resolver = Arc::new(AssetResolver::open(sources)?);
    resolvers.insert(
        key.clone(),
        ResolverEntry {
            resolver: Some(resolver),
            active_runs: 1,
        },
    );
    Ok(AssetRunGuard { key })
}

fn resolver(sources: &[PathBuf]) -> anyhow::Result<Arc<AssetResolver>> {
    let key = sources.to_vec();
    {
        let resolvers = RESOLVERS.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(resolver) = resolvers.get(&key).and_then(|entry| entry.resolver.as_ref()) {
            return Ok(Arc::clone(resolver));
        }
    }
    let opened = Arc::new(AssetResolver::open(sources)?);
    let mut resolvers = RESOLVERS.lock().unwrap_or_else(|error| error.into_inner());
    let entry = resolvers.entry(key).or_insert_with(|| ResolverEntry {
        resolver: None,
        active_runs: 0,
    });
    Ok(Arc::clone(entry.resolver.get_or_insert(opened)))
}

pub fn resolve(sources: &[PathBuf], relative: &str) -> Option<ResolvedAsset> {
    resolver(sources).ok()?.resolve(relative)
}

pub fn read(sources: &[PathBuf], asset: &ResolvedAsset) -> anyhow::Result<Vec<u8>> {
    resolver(sources)?.read(asset)
}

fn normalize_relative(path: &str) -> String {
    let mut normalized = path
        .trim_end_matches('\0')
        .trim()
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_ascii_lowercase();
    if let Some(rest) = normalized.strip_prefix("data/") {
        normalized = rest.to_string();
    }
    normalized
}

fn is_ba2(path: &Path) -> bool {
    source_vfs::is_file(&path)
        && path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("ba2"))
}

#[cfg(feature = "archive-assets")]
fn is_lod_asset_member(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "nif" | "bgsm" | "bgem" | "dds" | "txt"
            )
        })
}

fn resolve_case_insensitive(base: &Path, relative: &str) -> Option<PathBuf> {
    let mut current = base.to_path_buf();
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        current = source_vfs::read_dir(&current)
            .ok()?
            .into_iter()
            .find(|entry| {
                entry
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(part)
            })?;
    }
    source_vfs::is_file(&current).then_some(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outer_lease_preserves_ordered_resolvers_and_live_loose_files() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let sources = vec![first.path().to_path_buf(), second.path().to_path_buf()];
        let reversed = vec![second.path().to_path_buf(), first.path().to_path_buf()];
        let run = retain(&sources);
        assert!(RESOLVERS.lock().unwrap()[&sources].resolver.is_none());
        let first_world = prepare(&sources).unwrap();
        let original = Arc::downgrade(&resolver(&sources).unwrap());
        drop(first_world);
        let other = prepare(&reversed).unwrap();
        let reordered = Arc::downgrade(&resolver(&reversed).unwrap());
        assert!(!original.ptr_eq(&reordered));
        for _ in 0..30 {
            let world = prepare(&sources).unwrap();
            assert!(original.ptr_eq(&Arc::downgrade(&resolver(&sources).unwrap())));
            drop(world);
        }
        let relative = "meshes/lod/tree.nif";
        assert!(resolve(&sources, relative).is_none());
        for (root, bytes) in [
            (second.path(), b"second".as_slice()),
            (first.path(), b"first".as_slice()),
        ] {
            let path = root.join("meshes/lod/tree.nif");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
            let asset = resolve(&sources, relative).unwrap();
            assert_eq!(read(&sources, &asset).unwrap(), bytes);
        }
        let asset = resolve(&reversed, relative).unwrap();
        assert_eq!(read(&reversed, &asset).unwrap(), b"second");
        let interleaved = prepare(&sources).unwrap();
        drop(run);
        assert!(original.upgrade().is_some());
        drop(other);
        assert!(reordered.upgrade().is_none());
        drop(interleaved);
        assert!(original.upgrade().is_none());
    }

    #[cfg(feature = "archive-assets")]
    #[test]
    fn retaining_does_not_open_invalid_archives() {
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("invalid.ba2");
        std::fs::write(&archive, b"invalid archive").unwrap();
        let sources = vec![archive];
        let run = retain(&sources);
        assert!(prepare(&sources).is_err());
        let entries = RESOLVERS.lock().unwrap();
        assert_eq!(entries[&sources].active_runs, 1);
        assert!(entries[&sources].resolver.is_none());
        drop(entries);
        drop(run);
        assert!(!RESOLVERS.lock().unwrap().contains_key(&sources));
    }

    #[cfg(feature = "archive-assets")]
    #[test]
    fn reads_one_member_directly_from_ba2() {
        use bsarchive_native::fo4::{
            Archive, ArchiveKey, ArchiveOptions, File, FileReadOptions, Format,
        };
        use bsarchive_native::prelude::*;
        use bsarchive_native::{Borrowed, CompressionResult};

        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("Fallout4 - Test.ba2");
        let read_options = FileReadOptions::builder()
            .format(Format::GNRL)
            .compression_result(CompressionResult::Decompressed)
            .build();
        let file = File::read(Borrowed(b"archive nif"), &read_options).unwrap();
        let mut archive = Archive::new();
        archive.insert(ArchiveKey::from(r"meshes\lod\tree.nif".as_bytes()), file);
        let options = ArchiveOptions::builder()
            .format(Format::GNRL)
            .strings(true)
            .build();
        let mut output = std::fs::File::create(&archive_path).unwrap();
        archive.write(&mut output, &options).unwrap();
        drop(output);

        let late_loose = temp.path().join("late-loose");
        let sources = vec![late_loose.clone(), archive_path];
        let _guard = prepare(&sources).unwrap();
        let asset = resolve(&sources, r"Meshes\LOD\Tree.nif").unwrap();

        assert!(asset.loose_path().is_none());
        assert_eq!(read(&sources, &asset).unwrap(), b"archive nif");
        let override_path = late_loose.join("meshes/lod/tree.nif");
        std::fs::create_dir_all(override_path.parent().unwrap()).unwrap();
        std::fs::write(&override_path, b"new loose override").unwrap();
        let overridden = resolve(&sources, r"meshes\lod\tree.nif").unwrap();
        assert!(overridden.loose_path().is_some());
        assert_eq!(read(&sources, &overridden).unwrap(), b"new loose override");
        std::fs::remove_file(override_path).unwrap();
        let restored = resolve(&sources, r"meshes\lod\tree.nif").unwrap();
        assert!(restored.loose_path().is_none());
        assert_eq!(read(&sources, &restored).unwrap(), b"archive nif");

        let second_path = temp.path().join("override.ba2");
        let second_file = File::read(Borrowed(b"second archive"), &read_options).unwrap();
        archive.insert(ArchiveKey::from(r"meshes\lod\tree.nif".as_bytes()), second_file);
        archive.write(&mut std::fs::File::create(&second_path).unwrap(), &options).unwrap();
        let ordered = vec![sources[1].clone(), second_path.clone()];
        let reversed = vec![second_path, sources[1].clone()];
        let _ordered = prepare(&ordered).unwrap();
        let _reversed = prepare(&reversed).unwrap();
        let asset = resolve(&ordered, r"meshes\lod\tree.nif").unwrap();
        assert_eq!(read(&ordered, &asset).unwrap(), b"second archive");
        let asset = resolve(&reversed, r"meshes\lod\tree.nif").unwrap();
        assert_eq!(read(&reversed, &asset).unwrap(), b"archive nif");
    }
}
