//! A bounded, link-free inventory of a mod folder, ZIP, or 7z/RAR archive.

use crate::error::{Error, Result};
use crate::fs::{FileTree, reject_link_at, reject_links, relative_path};
use crate::op::CancelToken;
use crate::sevenzip::{ArchiveLimits, SevenZip};
use crate::text::fold;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const GIB: u64 = 1024 * 1024 * 1024;
const CONFIG_READ: u64 = 2 * 1024 * 1024 + 1;

pub type Limits = ArchiveLimits;
pub type Signature = (u64, i128);

pub const DEFAULT_LIMITS: Limits = ArchiveLimits {
    files: 100_000,
    file_bytes: 2 * GIB,
    total_bytes: 8 * GIB,
    ratio: 2000,
};

/// Already installed ordinary folders are inert payloads, including large BA2s.
pub const OWNED_LIMITS: Limits = ArchiveLimits {
    files: 500_000,
    file_bytes: 64 * GIB,
    total_bytes: 256 * GIB,
    ratio: 2000,
};

pub fn installer_metadata(name: &str) -> bool {
    let name = fold(name);
    name == "meta.ini" || name.split('/').any(|part| part == "fomod")
}

/// `(st_size, st_mtime_ns)`.
pub fn signature(path: &Path) -> Result<Signature> {
    metadata_signature(&std::fs::metadata(path)?)
}

/// [`signature`] without opening the file, which costs most of a per-file stat on Windows.
#[cfg(windows)]
pub fn quick_signature(path: &Path) -> Result<Signature> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileAttributesExW, GetFileExInfoStandard, WIN32_FILE_ATTRIBUTE_DATA,
    };
    let wide = path.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    // SAFETY: `wide` is NUL-terminated and `data` is the out struct for GetFileExInfoStandard.
    let mut data: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };
    let found = unsafe { GetFileAttributesExW(wide.as_ptr(), GetFileExInfoStandard, (&raw mut data).cast()) };
    if found == 0 {
        // Paths past MAX_PATH need std's verbatim-prefix handling.
        return signature(path);
    }
    let size = (data.nFileSizeHigh as u64) << 32 | data.nFileSizeLow as u64;
    let time = data.ftLastWriteTime;
    let ticks = ((time.dwHighDateTime as u64) << 32 | time.dwLowDateTime as u64) as i128;
    // FILETIME counts 100 ns ticks from 1601, 11,644,473,600 s before the Unix epoch.
    Ok((size, (ticks - 116_444_736_000_000_000) * 100))
}

#[cfg(not(windows))]
pub fn quick_signature(path: &Path) -> Result<Signature> {
    signature(path)
}

fn metadata_signature(info: &std::fs::Metadata) -> Result<Signature> {
    let nanos = match info.modified()?.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    Ok((info.len(), nanos))
}

pub fn validate_destinations(names: &[String]) -> Result<()> {
    let mut known = BTreeSet::new();
    for raw in names {
        if !known.insert(fold(&relative_path(raw, false)?)) {
            return Err(Error::invalid(format!(
                "Duplicate Windows destination: {raw}"
            )));
        }
    }
    for path in &known {
        for (index, _) in path.match_indices('/') {
            if known.contains(&path[..index]) {
                return Err(Error::invalid(format!(
                    "A file is also used as a directory: {path}"
                )));
            }
        }
    }
    Ok(())
}

fn too_large() -> Error {
    Error::invalid("Package exceeds the configured file-count or expanded-size limit.")
}

#[derive(Debug, Clone)]
pub struct PackageIndex {
    path: PathBuf,
    files: BTreeMap<String, String>,
    sizes: BTreeMap<String, u64>,
    signatures: BTreeMap<String, Signature>,
    archive_signature: Option<Signature>,
    count_limit: usize,
    file_limit: u64,
    total_limit: u64,
    ratio: u64,
    total: u64,
    pub config_path: String,
    pub prefix: String,
}

impl PackageIndex {
    pub fn new(path: PathBuf, limits: &Limits, archive: bool) -> Result<Self> {
        reject_links(&path)?;
        let archive_signature = if archive { Some(signature(&path)?) } else { None };
        Ok(Self {
            path,
            files: BTreeMap::new(),
            sizes: BTreeMap::new(),
            signatures: BTreeMap::new(),
            archive_signature,
            count_limit: limits.files,
            file_limit: limits.file_bytes,
            total_limit: limits.total_bytes,
            ratio: limits.ratio,
            total: 0,
            config_path: String::new(),
            prefix: String::new(),
        })
    }

    /// An index with no backing file of its own, filled by [`Package::combined`].
    fn new_virtual(path: PathBuf) -> Self {
        Self {
            path,
            files: BTreeMap::new(),
            sizes: BTreeMap::new(),
            signatures: BTreeMap::new(),
            archive_signature: None,
            count_limit: usize::MAX,
            file_limit: u64::MAX,
            total_limit: u64::MAX,
            ratio: 0,
            total: 0,
            config_path: String::new(),
            prefix: String::new(),
        }
    }

    /// Returns the case-folded key.
    pub fn add(&mut self, raw: &str, size: u64) -> Result<String> {
        self.add_signed(raw, size, None)
    }

    /// `add` with the folder file's already known signature.
    fn add_signed(&mut self, raw: &str, size: u64, known: Option<Signature>) -> Result<String> {
        let name = relative_path(raw, false)?;
        let key = fold(&name);
        if self.files.contains_key(&key) {
            return Err(Error::invalid(format!(
                "Duplicate archive/folder path on Windows: {name}"
            )));
        }
        let total = self.total.checked_add(size).ok_or_else(too_large)?;
        if self.files.len() >= self.count_limit || size > self.file_limit || total > self.total_limit
        {
            return Err(too_large());
        }
        if self.archive_signature.is_none() {
            let stamp = match known {
                Some(stamp) => stamp,
                None => signature(&self.path.join(&name))?,
            };
            self.signatures.insert(key.clone(), stamp);
        }
        self.total = total;
        self.files.insert(key.clone(), name);
        self.sizes.insert(key.clone(), size);
        Ok(key)
    }

    /// Validates one ZIP entry; `Ok(false)` for directories.
    fn zip_entry(&self, entry: &ZipMeta, count: usize) -> Result<bool> {
        if count > self.count_limit.saturating_mul(2) {
            return Err(Error::invalid("Archive entry count exceeds the safety limit."));
        }
        relative_path(&entry.name, false)?;
        let kind = (entry.external >> 16) & 0o170000;
        if !matches!(kind, 0 | 0o100000 | 0o040000) {
            return Err(Error::invalid(format!(
                "Archive contains a link or special file: {}",
                entry.name
            )));
        }
        if entry.encrypted {
            return Err(Error::invalid("Encrypted archives are unsupported."));
        }
        if entry.directory {
            return Ok(false);
        }
        if entry.size > entry.compressed.max(1).saturating_mul(self.ratio) {
            return Err(Error::invalid(format!(
                "Suspicious archive expansion ratio: {}",
                entry.name
            )));
        }
        Ok(true)
    }

    pub fn finish(&mut self, inspect_installer: bool) -> Result<()> {
        validate_destinations(&self.files.values().cloned().collect::<Vec<_>>())?;
        if !inspect_installer {
            return Ok(());
        }
        let configs: Vec<_> = self
            .files
            .values()
            .filter(|name| {
                let name = fold(name);
                name.ends_with("fomod/moduleconfig.xml")
                    && (name == "fomod/moduleconfig.xml" || name.contains("/fomod/"))
            })
            .collect();
        if configs.len() > 1 {
            return Err(Error::invalid(
                "Multiple FOMOD configurations found; choose a single package root.",
            ));
        }
        if let Some(name) = configs.first() {
            self.config_path = (*name).clone();
            self.prefix = name[..name.len() - "fomod/ModuleConfig.xml".len()].into();
        }
        if self.files.values().any(|name| {
            let name = fold(name);
            name.ends_with("fomod/script.cs") || name.ends_with("fomod/script.py")
        }) {
            return Err(Error::invalid(
                "Executable FOMOD scripts require a separate sandboxed backend and cannot run here.",
            ));
        }
        Ok(())
    }

    /// Case-folded key to display path.
    pub fn files(&self) -> BTreeMap<String, String> {
        self.files.clone()
    }

    pub fn sizes(&self) -> BTreeMap<String, u64> {
        self.sizes.clone()
    }

    pub fn signatures(&self) -> BTreeMap<String, Signature> {
        self.signatures.clone()
    }

    pub fn available(&self, source: &str, folder: bool) -> bool {
        let source = fold(source);
        if !folder {
            return self.files.contains_key(&source);
        }
        let prefix = format!("{}/", source.trim_end_matches('/'));
        self.files
            .range(prefix.clone()..)
            .next()
            .is_some_and(|(name, _)| name.starts_with(&prefix))
    }

    pub fn plain_plan(
        &self,
        root: &str,
        cancel: &CancelToken,
        allow_empty: bool,
    ) -> Result<BTreeMap<String, String>> {
        let root = relative_path(root, true)?;
        let prefix = if root.is_empty() {
            root
        } else {
            format!("{root}/")
        };
        let folded_prefix = fold(&prefix);
        let mut result = BTreeMap::new();
        for name in self.files.values() {
            cancel.check()?;
            if !fold(name).starts_with(&folded_prefix) {
                continue;
            }
            // Character counts preserve the Python path-slicing contract for Unicode roots.
            let destination: String = name.chars().skip(prefix.chars().count()).collect();
            if installer_metadata(&destination)
                || destination
                    .split('/')
                    .any(|part| fold(part).ends_with(".mohidden"))
            {
                continue;
            }
            result.insert(destination, name.clone());
        }
        if result.is_empty() && !allow_empty {
            return Err(Error::invalid(
                "No installable files at the selected content root.",
            ));
        }
        Ok(result)
    }

    /// Verifies the package is unchanged since preview and returns the member's key.
    pub fn source(&self, source: &str, after: bool) -> Result<String> {
        let key = fold(&relative_path(source, false)?);
        let Some(name) = self.files.get(&key) else {
            return Err(Error::invalid(format!(
                "Installer source is missing: {source}"
            )));
        };
        if let Some(expected) = self.archive_signature {
            reject_links(&self.path)?;
            if signature(&self.path)? != expected {
                return Err(Error::invalid(if after {
                    "Archive changed during copy; reopen it before installing."
                } else {
                    "Archive changed after the package preview; reopen it before installing."
                }));
            }
        } else {
            let path = self.path.join(name);
            reject_links(&path)?;
            if signature(&path)? != self.signatures[&key] {
                return Err(Error::invalid(format!(
                    "Source changed {}: {source}",
                    if after {
                        "during copy"
                    } else {
                        "after the package preview"
                    }
                )));
            }
        }
        Ok(key)
    }

    pub fn validate_sources(&self, sources: &[String], cancel: &CancelToken) -> Result<()> {
        reject_links(&self.path)?;
        let result = (|| {
            if let Some(expected) = self.archive_signature {
                if signature(&self.path)? != expected {
                    return Err(Error::invalid(
                        "Archive changed after preview; reopen it before reviewing or installing.",
                    ));
                }
                return Ok(());
            }
            let mut checked: BTreeSet<_> = sources.iter().cloned().collect();
            if !self.config_path.is_empty() {
                checked.insert(self.config_path.clone());
            }
            for source in checked {
                cancel.check()?;
                let key = fold(&relative_path(&source, false)?);
                let Some(name) = self.files.get(&key) else {
                    return Err(Error::invalid(
                        "Reviewed package source is unavailable; reopen the package.",
                    ));
                };
                let file = self.path.join(name);
                reject_links(&file)?;
                if !file.is_file() || signature(&file)? != self.signatures[&key] {
                    return Err(Error::invalid(format!(
                        "Source changed after preview: {source}. Reopen and review the package."
                    )));
                }
            }
            Ok(())
        })();
        result.map_err(|error| match error {
            Error::Io(_) => Error::invalid(
                "Package source disappeared or became unreadable. Reopen and review the package.",
            ),
            other => other,
        })
    }
}

struct ZipMeta {
    name: String,
    size: u64,
    compressed: u64,
    external: u32,
    encrypted: bool,
    directory: bool,
}

enum Backend {
    Folder,
    Zip {
        archive: Mutex<zip::ZipArchive<File>>,
        entries: BTreeMap<String, usize>,
    },
    Seven(SevenZip),
    /// Members of two other packages under one flat namespace (`installation::combine`).
    Combined {
        parts: [Arc<Package>; 2],
        /// Folded member key to `(part, member name in that part)`.
        members: BTreeMap<String, (usize, String)>,
    },
}

pub struct Package {
    pub path: PathBuf,
    /// Directory names seen while walking an unpacked folder.
    pub directories: BTreeSet<String>,
    index: PackageIndex,
    backend: Backend,
    cancel: CancelToken,
}

impl Deref for Package {
    type Target = PackageIndex;
    fn deref(&self) -> &PackageIndex {
        &self.index
    }
}

/// Raw `external_attr` of a ZIP entry, read from its central directory header.
fn external_attributes(file: &mut File, header_start: u64) -> Result<u32> {
    let mut bytes = [0u8; 4];
    file.seek(SeekFrom::Start(header_start + 38))?;
    file.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

impl Package {
    pub fn open(
        path: &Path,
        cancel: &CancelToken,
        limits: &Limits,
        inspect_installer: bool,
    ) -> Result<Self> {
        let root = std::path::absolute(path)?;
        reject_links(&root)?;
        let folder = root.is_dir();
        let mut index = PackageIndex::new(root.clone(), limits, !folder)?;
        let mut directories = BTreeSet::new();
        let backend = if folder {
            let mut tree = FileTree::new(&root)?
                .with_cancel(cancel)
                .collect_directories(limits.files.saturating_mul(2));
            while let Some(item) = tree.next_entry() {
                cancel.check()?;
                let (name, _, info) = item?;
                index.add_signed(&name, info.len(), Some(metadata_signature(&info)?))?;
            }
            reject_links(&root)?;
            directories = tree.directories().cloned().unwrap_or_default();
            // `root` was just checked and every directory between it and each entry is in the
            // set, so checking each one alone re-covers every ancestor.
            for directory in &directories {
                cancel.check()?;
                reject_link_at(&root.join(directory))?;
            }
            Backend::Folder
        } else {
            let suffix = root
                .extension()
                .map(|v| fold(&v.to_string_lossy()))
                .unwrap_or_default();
            let zip = if matches!(suffix.as_str(), "zip" | "fomod") {
                zip::ZipArchive::new(File::open(&root)?).ok()
            } else {
                None
            };
            if let Some(mut archive) = zip {
                let count = archive.len();
                let mut raw = File::open(&root)?;
                let mut entries = BTreeMap::new();
                for position in 0..count {
                    cancel.check()?;
                    let meta = {
                        let entry = archive.by_index_raw(position).map_err(zip_error)?;
                        ZipMeta {
                            name: entry.name().to_owned(),
                            size: entry.size(),
                            compressed: entry.compressed_size(),
                            external: external_attributes(&mut raw, entry.central_header_start())?,
                            encrypted: entry.encrypted(),
                            directory: entry.is_dir(),
                        }
                    };
                    if index.zip_entry(&meta, count)? {
                        entries.insert(index.add(&meta.name, meta.size)?, position);
                    }
                }
                Backend::Zip {
                    archive: Mutex::new(archive),
                    entries,
                }
            } else if matches!(suffix.as_str(), "7z" | "rar" | "fomod") {
                let seven = SevenZip::new(&root, limits, cancel)?;
                for entry in &seven.entries {
                    cancel.check()?;
                    index.add(&entry.name, entry.size)?;
                }
                Backend::Seven(seven)
            } else {
                return Err(Error::invalid(
                    "Choose an unpacked mod folder, ZIP, 7z, RAR, or FOMOD archive.",
                ));
            }
        };
        index.finish(inspect_installer)?;
        Ok(Self {
            path: root,
            directories,
            index,
            backend,
            cancel: cancel.clone(),
        })
    }

    pub fn index(&self) -> &PackageIndex {
        &self.index
    }

    /// A virtual package over `parts`. `members` maps each combined member name to
    /// `(part, member name in that part, size)`; reads delegate to the owning part, which
    /// re-verifies its own source.
    pub fn combined(
        parts: [Arc<Package>; 2],
        members: BTreeMap<String, (usize, String, u64)>,
        cancel: &CancelToken,
    ) -> Self {
        let mut index = PackageIndex::new_virtual(parts[0].path.clone());
        let mut sources = BTreeMap::new();
        for (name, (part, member, size)) in members {
            let key = fold(&name);
            index.sizes.insert(key.clone(), size);
            index.files.insert(key.clone(), name);
            sources.insert(key, (part, member));
        }
        Self {
            path: parts[0].path.clone(),
            directories: BTreeSet::new(),
            index,
            backend: Backend::Combined {
                parts,
                members: sources,
            },
            cancel: cancel.clone(),
        }
    }

    /// Streams one member to `read`; a clean exit re-verifies that the package did not change
    /// while it was read.
    pub fn read<T>(
        &self,
        source: &str,
        read: impl FnOnce(&mut dyn Read) -> Result<T>,
    ) -> Result<T> {
        self.read_with(source, &self.cancel, read)
    }

    pub fn read_with<T>(
        &self,
        source: &str,
        cancel: &CancelToken,
        read: impl FnOnce(&mut dyn Read) -> Result<T>,
    ) -> Result<T> {
        if let Backend::Combined { parts, members } = &self.backend {
            let (part, member) = members
                .get(&fold(source))
                .ok_or_else(|| Error::invalid(format!("Installer source is missing: {source}")))?;
            return parts[*part].read_with(member, cancel, read);
        }
        let key = self.index.source(source, false)?;
        let name = &self.index.files[&key];
        let value = match &self.backend {
            Backend::Folder => {
                let mut file = File::open(self.path.join(name))?;
                read(&mut file)?
            }
            Backend::Zip { archive, entries } => {
                let mut archive = archive.lock().expect("zip archive lock");
                let mut entry = archive.by_index(entries[&key]).map_err(zip_error)?;
                read(&mut entry)?
            }
            Backend::Seven(seven) => {
                let mut process = seven.open(name, Some(cancel))?;
                let value = read(&mut process)?;
                process.finish()?;
                value
            }
            Backend::Combined { .. } => unreachable!("delegated before verification"),
        };
        self.index.source(source, true)?;
        Ok(value)
    }

    /// The FOMOD `ModuleConfig.xml` bytes, read up to one byte past the 2 MiB limit.
    pub fn read_config(&self) -> Result<Vec<u8>> {
        self.read(&self.index.config_path, |stream| {
            let mut data = Vec::new();
            stream.take(CONFIG_READ).read_to_end(&mut data)?;
            Ok(data)
        })
    }
}

fn zip_error(error: zip::result::ZipError) -> Error {
    match error {
        zip::result::ZipError::Io(error) => Error::Io(error),
        other => Error::invalid(format!("Cannot read ZIP archive: {other}")),
    }
}

/// Inventory of an installed (owned) folder under [`OWNED_LIMITS`].
pub fn directory(path: &Path, cancel: &CancelToken) -> Result<Package> {
    Package::open(path, cancel, &OWNED_LIMITS, false)
}
