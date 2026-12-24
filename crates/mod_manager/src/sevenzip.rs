//! Bounded 7z/RAR reading through the installed 7-Zip/NanaZip command-line tool.

use crate::error::{Error, Result};
use crate::fs::{reject_links, relative_path};
use crate::op::CancelToken;
use crate::text::fold;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const METADATA_LIMIT: u64 = 16 * 1024 * 1024;
const CONFIG_LIMIT: u64 = 2 * 1024 * 1024;
const LISTING_TIMEOUT: Duration = Duration::from_secs(30);
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(120);
const EXIT_GRACE: Duration = Duration::from_secs(3);

/// The archive-facing half of the package `Limits`.
#[derive(Debug, Clone, Copy)]
pub struct ArchiveLimits {
    pub files: usize,
    pub file_bytes: u64,
    pub total_bytes: u64,
    pub ratio: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub size: u64,
}

fn which(name: &str) -> Option<PathBuf> {
    let extensions: Vec<String> = if cfg!(windows) {
        let list = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        std::iter::once(String::new())
            .chain(list.split(';').filter(|e| !e.is_empty()).map(str::to_owned))
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|directory| {
        extensions.iter().find_map(|extension| {
            let candidate = directory.join(format!("{name}{extension}"));
            candidate.is_file().then_some(candidate)
        })
    })
}

pub fn executable() -> Result<PathBuf> {
    ["7z", "7zz", "7za"]
        .into_iter()
        .find_map(which)
        .ok_or_else(|| {
            Error::invalid(
                "7z/RAR support requires an installed 7-Zip or NanaZip command-line tool on PATH.",
            )
        })
}

fn mode(attributes: &str, kinds: &str) -> bool {
    attributes.split_whitespace().any(|s| {
        s.len() >= 10
            && kinds.as_bytes().contains(&s.as_bytes()[0])
            && s.as_bytes()[1..10].iter().all(|c| b"rwx-".contains(c))
    })
}

/// Parses `7z l -slt` output, rejecting anything outside the safety limits.
pub fn parse_listing(
    data: &[u8],
    limits: &ArchiveLimits,
    archive_bytes: u64,
) -> Result<Vec<Entry>> {
    let text = std::str::from_utf8(data)
        .map_err(|_| Error::invalid("Archive listing is not valid UTF-8."))?
        .trim_start_matches('\u{feff}');
    let text = text
        .lines()
        .map(|s| s.trim_end_matches('\r'))
        .collect::<Vec<_>>()
        .join("\n");
    let (header, body) = text
        .split_once("----------\n")
        .ok_or_else(|| Error::invalid("Archive reader returned an unsupported listing format."))?;
    for line in header.lines() {
        if let Some((key, value)) = line.split_once(" = ")
            && ((matches!(
                key.to_ascii_lowercase().as_str(),
                "volumes" | "volume index"
            ) && !value.is_empty()
                && value.bytes().all(|c| c.is_ascii_digit())
                && value != "0"
                && value != "1")
                || (key.eq_ignore_ascii_case("Multivolume") && value == "+"))
        {
            return Err(Error::invalid(
                "Multi-volume archives are unsupported; choose a complete single archive.",
            ));
        }
    }
    let ArchiveLimits {
        files,
        file_bytes,
        total_bytes,
        ratio,
    } = *limits;
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut expanded = 0u64;
    for block in body.trim_matches('\n').split("\n\n") {
        if block.trim().is_empty() {
            continue;
        }
        let mut properties = BTreeMap::new();
        for line in block.lines() {
            let (key, value) = line.split_once(" = ").ok_or_else(|| {
                Error::invalid("Ambiguous archive metadata or control characters in a filename.")
            })?;
            if properties.insert(key, value).is_some() {
                return Err(Error::invalid(
                    "Duplicate archive metadata fields are unsafe.",
                ));
            }
        }
        let get = |key| *properties.get(key).unwrap_or(&"");
        let name = relative_path(get("Path"), false)?;
        if !seen.insert(fold(&name)) {
            return Err(Error::invalid(format!(
                "Duplicate archive path on Windows: {name}"
            )));
        }
        if seen.len() > files.saturating_mul(2) {
            return Err(Error::invalid(
                "Archive entry count exceeds the safety limit.",
            ));
        }
        let attributes = get("Attributes");
        if properties
            .iter()
            .any(|(key, value)| fold(key).contains("link") && !value.is_empty())
            || mode(attributes, "lbcps")
            || fold(attributes).contains("reparse")
            || get("Anti") == "+"
            || get("Alternate Stream") == "+"
        {
            return Err(Error::invalid(format!(
                "Archive contains a link, stream, anti-item, or special file: {name}"
            )));
        }
        if get("Encrypted") == "+" {
            return Err(Error::invalid("Encrypted archives are unsupported."));
        }
        if get("Split Before") == "+" || get("Split After") == "+" {
            return Err(Error::invalid(
                "Split archive members are unsupported; choose a complete single archive.",
            ));
        }
        if get("Folder") == "+" || attributes.starts_with('D') || mode(attributes, "d") {
            continue;
        }
        let size = get("Size");
        let packed = get("Packed Size");
        if size.is_empty()
            || !size.bytes().all(|c| c.is_ascii_digit())
            || !packed.bytes().all(|c| c.is_ascii_digit())
        {
            return Err(Error::invalid("Archive has invalid file sizes."));
        }
        let size: u64 = size
            .parse()
            .map_err(|_| Error::invalid("Archive exceeds file-count or expanded-size limits."))?;
        let packed: u64 = if packed.is_empty() {
            0
        } else {
            packed
                .parse()
                .map_err(|_| Error::invalid("Archive has invalid file sizes."))?
        };
        expanded = expanded
            .checked_add(size)
            .ok_or_else(|| Error::invalid("Archive exceeds file-count or expanded-size limits."))?;
        if entries.len() >= files || size > file_bytes || expanded > total_bytes {
            return Err(Error::invalid(
                "Archive exceeds file-count or expanded-size limits.",
            ));
        }
        if packed != 0 && size > packed.saturating_mul(ratio) {
            return Err(Error::invalid(format!(
                "Suspicious archive expansion ratio: {name}"
            )));
        }
        entries.push(Entry { name, size });
    }
    if expanded > archive_bytes.max(1).saturating_mul(ratio) {
        return Err(Error::invalid("Suspicious total archive expansion ratio."));
    }
    Ok(entries)
}

/// A running archive tool whose stdout is read through `Read`. Dropping it kills the tool;
/// `finish` additionally verifies it exited cleanly inside its time limit.
pub struct ArchiveProcess {
    child: Arc<Mutex<Child>>,
    stdout: Option<ChildStdout>,
    cancel: CancelToken,
    expired: Arc<AtomicBool>,
    stop: Option<mpsc::Sender<()>>,
    watcher: Option<JoinHandle<()>>,
}

fn kill(child: &Mutex<Child>) {
    if let Ok(mut child) = child.lock() {
        let _ = child.kill();
    }
}

fn wait_exit(child: &Mutex<Child>, grace: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + grace;
    loop {
        if let Ok(Some(status)) = child.lock().ok()?.try_wait() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn archive_process(
    arguments: &[OsString],
    cancel: &CancelToken,
    timeout: Duration,
) -> Result<ArchiveProcess> {
    cancel.check()?;
    let mut command = Command::new(&arguments[0]);
    command
        .args(&arguments[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn()?;
    let stdout = child.stdout.take();
    let child = Arc::new(Mutex::new(child));
    let expired = Arc::new(AtomicBool::new(false));
    let (stop, stopped) = mpsc::channel::<()>();
    let watcher = {
        let (child, expired, cancel) = (child.clone(), expired.clone(), cancel.clone());
        std::thread::Builder::new()
            .name("archive-watch".into())
            .spawn(move || {
                let start = Instant::now();
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(Duration::from_millis(50))
                {
                    if cancel.is_cancelled() || start.elapsed() >= timeout {
                        expired.store(true, Ordering::SeqCst);
                        kill(&child);
                        return;
                    }
                }
            })
    };
    let watcher = match watcher {
        Ok(handle) => handle,
        Err(error) => {
            kill(&child);
            wait_exit(&child, EXIT_GRACE);
            return Err(error.into());
        }
    };
    Ok(ArchiveProcess {
        child,
        stdout,
        cancel: cancel.clone(),
        expired,
        stop: Some(stop),
        watcher: Some(watcher),
    })
}

impl Read for ArchiveProcess {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.stdout {
            Some(stdout) => stdout.read(buffer),
            None => Ok(0),
        }
    }
}

impl ArchiveProcess {
    pub fn finish(mut self) -> Result<()> {
        self.stdout = None;
        let status = wait_exit(&self.child, EXIT_GRACE).ok_or_else(|| {
            Error::invalid("Archive reader did not exit after its output closed.")
        })?;
        self.cancel.check()?;
        if self.expired.load(Ordering::SeqCst) {
            return Err(Error::invalid("Archive operation exceeded its time limit."));
        }
        if !status.success() {
            return Err(Error::invalid(
                "Archive reader failed. The archive may be corrupt, encrypted, or unsupported.",
            ));
        }
        Ok(())
    }

    /// Reads at most `limit` bytes, then verifies the tool; `too_large` is raised past the limit.
    fn read_bounded(mut self, limit: u64, too_large: &str) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        (&mut self).take(limit + 1).read_to_end(&mut data)?;
        if data.len() as u64 > limit {
            return Err(Error::invalid(too_large));
        }
        self.finish()?;
        Ok(data)
    }
}

impl Drop for ArchiveProcess {
    fn drop(&mut self) {
        self.stop = None;
        if let Ok(mut child) = self.child.lock()
            && matches!(child.try_wait(), Ok(None))
        {
            let _ = child.kill();
        }
        self.stdout = None;
        wait_exit(&self.child, EXIT_GRACE);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }
}

pub struct SevenZip {
    archive: PathBuf,
    tool: PathBuf,
    cancel: CancelToken,
    pub entries: Vec<Entry>,
}

impl SevenZip {
    pub fn new(archive: &Path, limits: &ArchiveLimits, cancel: &CancelToken) -> Result<Self> {
        reject_links(archive)?;
        let mut signature = [0; 8];
        let count = std::fs::File::open(archive)?.read(&mut signature)?;
        if !signature[..count].starts_with(b"7z\xbc\xaf\x27\x1c")
            && !signature[..count].starts_with(b"Rar!\x1a\x07")
        {
            return Err(Error::invalid(
                "Expected a 7z or RAR archive; executable/self-extracting packages are unsupported.",
            ));
        }
        let tool = executable()?;
        let arguments: Vec<OsString> = vec![
            tool.clone().into(),
            "l".into(),
            "-slt".into(),
            "-sccUTF-8".into(),
            "-p-".into(),
            "--".into(),
            archive.into(),
        ];
        let data = archive_process(&arguments, cancel, LISTING_TIMEOUT)?
            .read_bounded(METADATA_LIMIT, "Archive metadata exceeds the 16-MiB limit.")?;
        let entries = parse_listing(&data, limits, std::fs::metadata(archive)?.len())?;
        Ok(Self {
            archive: archive.to_owned(),
            tool,
            cancel: cancel.clone(),
            entries,
        })
    }

    /// Streams one member to stdout; `cancel` defaults to the token given at construction.
    pub fn open(&self, source: &str, cancel: Option<&CancelToken>) -> Result<ArchiveProcess> {
        let name = relative_path(source, false)?;
        let arguments: Vec<OsString> = vec![
            self.tool.clone().into(),
            "x".into(),
            "-so".into(),
            "-y".into(),
            "-bd".into(),
            "-bsp0".into(),
            "-spd".into(),
            "-r-".into(),
            "-p-".into(),
            format!("-i!{name}").into(),
            "--".into(),
            self.archive.clone().into(),
        ];
        archive_process(&arguments, cancel.unwrap_or(&self.cancel), EXTRACT_TIMEOUT)
    }

    pub fn read_config(&self, source: &str) -> Result<Vec<u8>> {
        self.open(source, None)?
            .read_bounded(CONFIG_LIMIT, "FOMOD XML exceeds the 2-MiB limit.")
    }
}
