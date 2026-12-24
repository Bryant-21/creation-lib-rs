use crate::error::{Error, Result};
use crate::op::CancelToken;
use std::collections::{BTreeSet, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

/// `symlink_metadata` that waits out a file Windows is deleting: until its last handle closes it
/// is "delete pending" and every open answers access denied. SQLite deletes its journal on each
/// commit, so concurrent database opens race exactly that window.
fn link_metadata(path: &Path) -> std::io::Result<std::fs::Metadata> {
    let mut attempt = 0;
    loop {
        match std::fs::symlink_metadata(path) {
            Err(error) if cfg!(windows) && error.kind() == std::io::ErrorKind::PermissionDenied && attempt < 200 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            result => return result,
        }
    }
}

pub fn reject_links(path: &Path) -> Result<()> {
    path.ancestors().try_for_each(reject_link_at)
}

/// `reject_links` for `path` alone, when its ancestors are already known to be checked.
pub fn reject_link_at(path: &Path) -> Result<()> {
    match link_metadata(path) {
        Ok(info) => reject_link(&info),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// `reject_links` for many paths: each folder is checked once, not again for every file below it.
/// Use a fresh one per pass, so a later pass still sees a folder that became a link.
#[derive(Default)]
pub struct LinkCheck {
    folders: HashSet<PathBuf>,
}

impl LinkCheck {
    pub fn reject(&mut self, path: &Path) -> Result<()> {
        reject_link_at(path)?;
        path.parent().map_or(Ok(()), |parent| self.reject_folder(parent))
    }

    pub fn reject_folder(&mut self, path: &Path) -> Result<()> {
        for folder in path.ancestors() {
            if self.folders.contains(folder) {
                break;
            }
            reject_link_at(folder)?;
        }
        self.folders.extend(path.ancestors().map(Path::to_path_buf));
        Ok(())
    }
}

/// `each` over `items` on a few threads, results in item order; the first failing item's error wins.
/// For work that is one or two file opens per item, where the waiting adds up.
pub fn in_parallel<T: Sync, R: Send>(items: &[T], each: impl Fn(&T) -> Result<R> + Sync) -> Result<Vec<R>> {
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
    let size = items.len().div_ceil(workers).max(64);
    if items.len() <= size {
        return items.iter().map(each).collect();
    }
    std::thread::scope(|scope| {
        let each = &each;
        let running: Vec<_> =
            items.chunks(size).map(|chunk| scope.spawn(move || chunk.iter().map(each).collect::<Result<Vec<R>>>())).collect();
        let mut all = Vec::with_capacity(items.len());
        for worker in running {
            all.extend(worker.join().expect("a file check panicked")?);
        }
        Ok(all)
    })
}

fn reject_link(info: &std::fs::Metadata) -> Result<()> {
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt;
        info.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let reparse = false;
    if info.is_symlink() || reparse {
        return Err(Error::invalid(
            "Links and Windows reparse points are not supported.",
        ));
    }
    Ok(())
}

pub fn relative_path(raw: &str, empty: bool) -> Result<String> {
    let raw = raw.replace('\\', "/");
    if raw.is_empty() && empty {
        return Ok(raw);
    }
    let normalized = raw.trim_end_matches('/');
    if normalized.is_empty() || normalized.starts_with('/') {
        return Err(Error::invalid(format!("Unsafe relative path: {raw:?}")));
    }
    for part in normalized.split('/') {
        let stem = part.split('.').next().unwrap_or("").to_ascii_lowercase();
        let device = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
            || (stem.len() == 4
                && (stem.starts_with("com") || stem.starts_with("lpt"))
                && stem.as_bytes()[3].is_ascii_digit());
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with([' ', '.'])
            || part.chars().any(|c| c < ' ' || "<>:\"|?*".contains(c))
            || device
        {
            return Err(Error::invalid(format!("Unsafe Windows path: {raw:?}")));
        }
    }
    Ok(normalized.to_owned())
}

/// Splits a command line the way `CommandLineToArgvW` does.
pub fn windows_arguments(text: &str) -> Result<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if matches!(chars[index], ' ' | '\t') {
            index += 1;
            continue;
        }
        let mut token = String::new();
        let mut quoted = false;
        while index < chars.len() && (quoted || !matches!(chars[index], ' ' | '\t')) {
            if chars[index] == '\\' {
                let start = index;
                while index < chars.len() && chars[index] == '\\' {
                    index += 1;
                }
                let count = index - start;
                if index < chars.len() && chars[index] == '"' {
                    token.extend(std::iter::repeat_n('\\', count / 2));
                    if count % 2 != 0 {
                        token.push('"');
                        index += 1;
                        continue;
                    }
                } else {
                    token.extend(std::iter::repeat_n('\\', count));
                    continue;
                }
            }
            if chars[index] == '"' {
                if quoted && index + 1 < chars.len() && chars[index + 1] == '"' {
                    token.push('"');
                    index += 2;
                    continue;
                }
                quoted = !quoted;
            } else {
                token.push(chars[index]);
            }
            index += 1;
        }
        if quoted {
            return Err(Error::invalid(
                "Arguments contain an unclosed quote. Check the imported command before running it.",
            ));
        }
        tokens.push(token);
    }
    Ok(tokens)
}

pub fn snapshot_directory(source: &Path, destination: &Path) -> Result<()> {
    reject_links(source)?;
    reject_links(destination)?;
    if destination.starts_with(source) {
        return Err(Error::invalid(
            "Snapshot destination must be outside its source.",
        ));
    }
    std::fs::create_dir_all(destination)?;
    if !source.exists() {
        return Ok(());
    }
    let mut pending = vec![(source.to_path_buf(), destination.to_path_buf())];
    let mut count = 0;
    while let Some((source, destination)) = pending.pop() {
        for entry in std::fs::read_dir(source)? {
            count += 1;
            if count > 200_000 {
                return Err(Error::invalid("Session snapshot exceeds 200,000 entries."));
            }
            let entry = entry?;
            let source = entry.path();
            let destination = destination.join(entry.file_name());
            reject_link_at(&source)?;
            reject_link_at(&destination)?;
            let info = std::fs::symlink_metadata(&source)?;
            if info.is_dir() {
                std::fs::create_dir(&destination)?;
                pending.push((source, destination));
            } else if info.is_file() {
                let mut input = File::open(&source)?;
                let mut output = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(destination)?;
                std::io::copy(&mut input, &mut output)?;
                let after = input.metadata()?;
                if after.len() != info.len() || after.modified()? != info.modified()? {
                    return Err(Error::invalid(
                        "Profile files changed while preparing the session.",
                    ));
                }
            } else {
                return Err(Error::invalid("Session snapshots require regular files."));
            }
        }
    }
    Ok(())
}

/// Identity of a file's current content: `(volume, file index, size, mtime ns)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint {
    pub device: u64,
    pub index: u64,
    pub size: u64,
    pub mtime_ns: i128,
}

/// Opens `path` without read access: antivirus scans a file opened for reading, which costs
/// milliseconds for each one it has not seen.
#[cfg(windows)]
fn open_attributes(path: &Path, follow: bool) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    OpenOptions::new().access_mode(0).custom_flags(if follow { 0 } else { OPEN_REPARSE_POINT }).open(path)
}

#[cfg(not(windows))]
fn open_attributes(path: &Path, _follow: bool) -> std::io::Result<File> {
    File::open(path)
}

pub fn fingerprint(path: &Path) -> Result<Fingerprint> {
    fingerprint_of(&open_attributes(path, true)?)
}

/// `reject_link_at` and `fingerprint` in one open.
pub fn unlinked_fingerprint(path: &Path) -> Result<Fingerprint> {
    if cfg!(not(windows)) {
        reject_link_at(path)?;
    }
    let file = open_attributes(path, false)?;
    reject_link(&file.metadata()?)?;
    fingerprint_of(&file)
}

fn fingerprint_of(file: &File) -> Result<Fingerprint> {
    let info = file.metadata()?;
    let mtime_ns = match info.modified()?.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    let (device, index) = file_identity(file)?;
    Ok(Fingerprint {
        device,
        index,
        size: info.len(),
        mtime_ns,
    })
}

#[cfg(windows)]
pub(crate) fn file_identity(file: &File) -> Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is owned by `file` and `info` is a valid out pointer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((
        info.dwVolumeSerialNumber as u64,
        (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64,
    ))
}

#[cfg(not(windows))]
pub(crate) fn file_identity(file: &File) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    Ok((info.dev(), info.ino()))
}

/// Free bytes available to the caller on the volume holding `path`.
#[cfg(windows)]
pub fn free_space(path: &Path) -> Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: `wide` is NUL terminated and `free` is a valid out pointer.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(free)
}

#[cfg(not(windows))]
pub fn free_space(_path: &Path) -> Result<u64> {
    Err(Error::invalid("Free space queries require Windows."))
}

/// Depth-first walk yielding `(relative name, absolute path)` of regular files.
/// Links, reparse points and special files are errors.
pub struct FileTree {
    root: PathBuf,
    pending: Vec<PathBuf>,
    current: Option<std::fs::ReadDir>,
    cancel: Option<CancelToken>,
    directories: Option<(BTreeSet<String>, usize)>,
}

impl FileTree {
    pub const DIRECTORY_LIMIT: usize = 200_000;

    pub fn new(root: &Path) -> Result<Self> {
        reject_links(root)?;
        if !root.is_dir() {
            return Err(Error::invalid(format!(
                "Directory is missing: {}",
                root.display()
            )));
        }
        Ok(Self {
            root: root.to_path_buf(),
            pending: vec![root.to_path_buf()],
            current: None,
            cancel: None,
            directories: None,
        })
    }

    pub fn with_cancel(mut self, cancel: &CancelToken) -> Self {
        self.cancel = Some(cancel.clone());
        self
    }

    /// Records every directory name seen, failing past `limit`.
    pub fn collect_directories(mut self, limit: usize) -> Self {
        self.directories = Some((BTreeSet::new(), limit));
        self
    }

    pub fn directories(&self) -> Option<&BTreeSet<String>> {
        self.directories.as_ref().map(|(names, _)| names)
    }

    /// The next regular file with the metadata its directory listing reported.
    pub fn next_entry(&mut self) -> Option<Result<(String, PathBuf, std::fs::Metadata)>> {
        self.advance().transpose()
    }

    fn advance(&mut self) -> Result<Option<(String, PathBuf, std::fs::Metadata)>> {
        loop {
            if let Some(cancel) = &self.cancel {
                cancel.check()?;
            }
            if self.current.is_none() {
                let Some(path) = self.pending.pop() else {
                    return Ok(None);
                };
                // The root chain was checked in `new` and every directory below it on its own
                // pop, so only this directory needs checking now.
                reject_link_at(&path)?;
                self.current = Some(std::fs::read_dir(path)?);
            }
            let Some(entry) = self.current.as_mut().and_then(Iterator::next) else {
                self.current = None;
                continue;
            };
            let entry = entry?;
            let path = entry.path();
            // Ancestors were checked when this directory was popped. On Windows the listing
            // already carries the entry's unfollowed metadata, so this costs no syscall per file.
            let info = entry.metadata()?;
            reject_link(&info)?;
            let name = relative_path(
                &path
                    .strip_prefix(&self.root)
                    .unwrap_or(&path)
                    .to_string_lossy(),
                false,
            )?;
            if info.is_dir() {
                if let Some((names, limit)) = &mut self.directories {
                    names.insert(name);
                    if names.len() > *limit {
                        return Err(Error::invalid(
                            "Directory count exceeds the package safety limit.",
                        ));
                    }
                }
                self.pending.push(path);
            } else if info.is_file() {
                return Ok(Some((name, path, info)));
            } else {
                return Err(Error::invalid(format!(
                    "Non-regular file: {}",
                    path.display()
                )));
            }
        }
    }
}

impl Iterator for FileTree {
    type Item = Result<(String, PathBuf)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_entry().map(|item| item.map(|(name, path, _)| (name, path)))
    }
}
