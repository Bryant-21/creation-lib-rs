use crate::error::{Error, Result};
use crate::executables::local_mod_target;
use crate::fs::{fingerprint, reject_links, relative_path};
use crate::keys::transaction_key;
use crate::nexus::nexus_game_domain;
use crate::op::{CancelToken, Op};
use crate::text::field;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub use crate::text::fold;

pub const DOCUMENTS_FOLDER_ID: &str = "FDD39AD0-238F-46AF-ADB4-6C85480369C7";

const INVENTORY_ENTRIES: usize = 100_000;
const INVENTORY_FILES: usize = 10_000;
const HEADER_LIMIT: u64 = 65536;
const TEXT_LIMIT: u16 = 4096;

/// `(st_dev, st_ino, st_size, st_mtime_ns)`.
pub type Stamp = (u64, u64, u64, i64);
pub type Identity = (u64, u64);

pub fn stamp(path: &Path) -> Result<Stamp> {
    let print = fingerprint(path)?;
    Ok((print.device, print.index, print.size, print.mtime_ns as i64))
}

/// Volume and index of a file or directory.
pub(crate) fn identity(path: &Path) -> Result<Identity> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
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
    {
        use std::os::unix::fs::MetadataExt;
        let info = std::fs::metadata(path)?;
        Ok((info.dev(), info.ino()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Save {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub modified: i64,
    #[serde(default)]
    pub companion: String,
    #[serde(default)]
    pub identity: Option<Identity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub profile_id: String,
    pub game: String,
    pub root: String,
    pub files: Vec<Save>,
    #[serde(default)]
    pub external: bool,
    #[serde(default)]
    pub identity: Option<Identity>,
}

/// `nexus_game_domain` of the profile's recorded `_modbox_game`.
pub fn game(profile_files: &Value) -> String {
    nexus_game_domain(field(profile_files, "_modbox_game"))
}

fn thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut result = String::new();
    for (index, c) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(c);
    }
    result
}

fn directory_identity(path: &Path) -> Result<Option<Identity>> {
    path.exists().then(|| identity(path)).transpose()
}

pub fn inventory(
    profile: &str,
    game: &str,
    root: &Path,
    external: bool,
    op: &Op,
) -> Result<Index> {
    reject_links(root)?;
    let before = directory_identity(root)?;
    let mut found: BTreeMap<String, Save> = BTreeMap::new();
    let mut files = Vec::new();
    if root.is_dir() {
        for (count, entry) in std::fs::read_dir(root)?.enumerate() {
            op.check()?;
            if count >= INVENTORY_ENTRIES {
                return Err(Error::invalid(
                    "Save directory exceeds its 100,000-entry inventory limit.",
                ));
            }
            let entry = entry?;
            let path = entry.path();
            let extension = fold(&path.extension().unwrap_or_default().to_string_lossy());
            if !["fos", "f4se", "ess", "skse", "sfs"].contains(&extension.as_str()) {
                continue;
            }
            reject_links(&path)?;
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let key = fold(&name);
            if found.contains_key(&key) {
                return Err(Error::invalid("Save names are ambiguous ignoring case."));
            }
            let (device, index, size, modified) = stamp(&path)?;
            found.insert(
                key,
                Save {
                    name: relative_path(&name, false)?,
                    path: path.to_string_lossy().into_owned(),
                    size,
                    modified,
                    companion: String::new(),
                    identity: Some((device, index)),
                },
            );
            if found.len() > INVENTORY_FILES {
                return Err(Error::invalid("Save inventory exceeds its 10,000-file limit."));
            }
        }
        for (name, item) in &found {
            op.check()?;
            if name.ends_with(".f4se") || name.ends_with(".skse") {
                continue;
            }
            let mut item = item.clone();
            if !name.ends_with(".sfs") {
                let companion = Path::new(name)
                    .with_extension(if name.ends_with(".fos") { "f4se" } else { "skse" })
                    .to_string_lossy()
                    .into_owned();
                if let Some(companion) = found.get(&companion) {
                    item.companion = companion.path.clone();
                }
            }
            files.push(item);
        }
    }
    op.check()?;
    reject_links(root)?;
    if before != directory_identity(root)? {
        return Err(Error::invalid(
            "Save folder identity changed during inventory. Refresh it.",
        ));
    }
    op.report(
        Some(1.0),
        &format!(
            "Indexed {} {} saves",
            thousands(files.len()),
            if external { "source" } else { "owned" }
        ),
    );
    op.check()?;
    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| fold(&a.name).cmp(&fold(&b.name)))
    });
    Ok(Index {
        profile_id: profile.into(),
        game: game.into(),
        root: root.to_string_lossy().into_owned(),
        files,
        external,
        identity: before,
    })
}

/// `<library>/runtime/profiles/<key>/saves`.
pub fn owned_root(library_root: &Path, profile: &str) -> Result<PathBuf> {
    Ok(library_root
        .join("runtime")
        .join("profiles")
        .join(transaction_key(profile)?)
        .join("saves"))
}

/// Validates a user-chosen source/global save folder.
pub fn external_root(folder: &Path) -> Result<PathBuf> {
    let root = std::path::absolute(folder)?;
    if !local_mod_target(&root)? {
        return Err(Error::invalid(
            "Choose an ordinary save folder on a local drive, not a root or network share.",
        ));
    }
    reject_links(&root)?;
    if !root.is_dir() {
        return Err(Error::invalid("Choose an ordinary source/global save folder."));
    }
    Ok(root)
}

pub struct Reader<'a, R> {
    pub stream: &'a mut R,
    pub cancel: &'a CancelToken,
    pub boundary: u64,
    pub basic: bool,
    pub notices: Vec<String>,
}

impl<R: Read + Seek> Reader<'_, R> {
    pub fn position(&mut self) -> Result<u64> {
        Ok(self.stream.stream_position()?)
    }

    pub fn skip(&mut self, bytes: u64) -> Result<()> {
        self.stream.seek(SeekFrom::Current(bytes as i64))?;
        Ok(())
    }

    pub fn read(&mut self, size: u64) -> Result<Vec<u8>> {
        self.cancel.check()?;
        if self
            .position()?
            .checked_add(size)
            .is_none_or(|end| end > self.boundary)
        {
            return Err(Error::invalid(if self.basic {
                "Save basic header exceeds its 64 KiB inspection limit."
            } else {
                "Save plugin metadata is truncated or exceeds its declared block."
            }));
        }
        let mut data = Vec::new();
        (&mut *self.stream).take(size).read_to_end(&mut data)?;
        if data.len() as u64 != size {
            return Err(Error::invalid(if self.basic {
                "Save basic header is truncated."
            } else {
                "Save plugin metadata is truncated."
            }));
        }
        Ok(data)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.read(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.read(2)?.try_into().expect("2 bytes")))
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.read(4)?.try_into().expect("4 bytes")))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.read(8)?.try_into().expect("8 bytes")))
    }

    pub fn text(&mut self) -> Result<String> {
        let length = self.u16()?;
        if length > TEXT_LIMIT {
            return Err(Error::invalid(if self.basic {
                "Save header text exceeds its 4 KiB field limit."
            } else {
                "Save metadata text exceeds its 4 KiB field limit."
            }));
        }
        let bytes = self.read(length as u64)?;
        let value = match String::from_utf8(bytes) {
            Ok(value) => value,
            Err(_) if self.basic => {
                return Err(Error::invalid("Save header contains invalid UTF-8 text."));
            }
            Err(error) => {
                let value = windows_1252(error.as_bytes())
                    .ok_or_else(|| Error::invalid("Save plugin text uses an unsupported encoding."))?;
                if self.notices.is_empty() {
                    self.notices.push("Non-UTF-8 plugin metadata was decoded as Windows-1252; other legacy encodings are unsupported.".into());
                }
                value
            }
        };
        if value.chars().any(|c| c < ' ') {
            return Err(Error::invalid(if self.basic {
                "Save header text contains control characters."
            } else {
                "Save plugin metadata contains control characters."
            }));
        }
        Ok(value)
    }
}

/// Python's strict `cp1252` codec: five bytes are undefined.
fn windows_1252(bytes: &[u8]) -> Option<String> {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\0', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
        '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\0', '\u{017D}', '\0', '\0',
        '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
        '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\0', '\u{017E}', '\u{0178}',
    ];
    bytes
        .iter()
        .map(|&byte| match byte {
            0x80..=0x9F => Some(HIGH[(byte - 0x80) as usize]).filter(|c| *c != '\0'),
            _ => Some(byte as char),
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub header_version: u32,
    pub number: u32,
    pub player: String,
    pub level: u32,
    pub location: String,
    pub played: String,
    pub race: String,
    pub created: String,
    pub coverage: String,
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146097 + day_of_era - 719468
}

/// ISO-8601 UTC text of a Windows FILETIME tick count, or `None` past year 9999.
fn filetime_iso(ticks: u64) -> Option<String> {
    let micros = ticks / 10;
    let seconds = (micros / 1_000_000) as i64;
    let fraction = micros % 1_000_000;
    let epoch_days = days_from_civil(1601, 1, 1);
    let limit = (days_from_civil(10000, 1, 1) - epoch_days) * 86400;
    if seconds >= limit {
        return None;
    }
    let days = seconds / 86400 + epoch_days;
    let rest = seconds % 86400;
    let shifted = days + 719468;
    let era = shifted.div_euclid(146097);
    let day_of_era = shifted - era * 146097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let mut text = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    );
    if fraction != 0 {
        text.push_str(&format!(".{fraction:06}"));
    }
    text.push_str("+00:00");
    Some(text)
}

pub const BASIC_COVERAGE: &str =
    "Basic FO4 display fields only. Plugin compatibility and save-body validity are unverified.";

fn changed_since_inventory(before: Stamp, save: &Save) -> bool {
    (before.2, before.3) != (save.size, save.modified)
        || save
            .identity
            .is_some_and(|identity| identity != (before.0, before.1))
}

pub fn header(save: &Save, cancel: &CancelToken) -> Result<Header> {
    let path = PathBuf::from(&save.path);
    reject_links(&path)?;
    let before = stamp(&path)?;
    if changed_since_inventory(before, save) {
        return Err(Error::invalid(
            "Save changed after inventory. Refresh owned saves first.",
        ));
    }
    cancel.check()?;
    let mut file = File::open(&path)?;
    let mut reader = Reader {
        stream: &mut file,
        cancel,
        boundary: HEADER_LIMIT,
        basic: true,
        notices: Vec::new(),
    };
    if reader.read(12)? != b"FO4_SAVEGAME" {
        return Err(Error::invalid(
            "This file has no supported Fallout 4 save signature.",
        ));
    }
    let size = reader.u32()?;
    let version = reader.u32()?;
    let number = reader.u32()?;
    if size == 0 || size > 65536 {
        return Err(Error::invalid("Save declares an unsupported basic header size."));
    }
    let player = reader.text()?;
    let level = reader.u32()?;
    let location = reader.text()?;
    let played = reader.text()?;
    let race = reader.text()?;
    reader.read(10)?;
    let ticks = reader.u64()?;
    if reader.position()? > 16 + size as u64 {
        return Err(Error::invalid(
            "Save fields extend beyond the declared basic header.",
        ));
    }
    let created = filetime_iso(ticks)
        .ok_or_else(|| Error::invalid("Save declares an invalid creation timestamp."))?;
    drop(file);
    let after = stamp(&path)?;
    cancel.check()?;
    reject_links(&path)?;
    if (after.2, after.3) != (save.size, save.modified) || (after.0, after.1) != (before.0, before.1)
    {
        return Err(Error::invalid("Save changed while its header was inspected."));
    }
    Ok(Header {
        header_version: version,
        number,
        player,
        level,
        location,
        played,
        race,
        created,
        coverage: BASIC_COVERAGE.into(),
    })
}

const DEFAULT_GAME: &str = "fallout4";

/// `<Documents>/My Games/Fallout4/Saves` for a Fallout 4 profile.
pub fn global_folder(game: &str, documents: &Path) -> Result<PathBuf> {
    if game != DEFAULT_GAME {
        return Err(Error::invalid(
            "Default global save discovery currently supports Fallout 4. Choose another game's folder explicitly.",
        ));
    }
    if !documents.is_absolute() || !local_mod_target(documents)? {
        return Err(Error::invalid(
            "Windows Documents must be an ordinary absolute folder on a local drive. Choose a save folder explicitly.",
        ));
    }
    let candidate = documents.join("My Games").join("Fallout4").join("Saves");
    reject_links(&candidate)?;
    Ok(candidate)
}

/// `game` is re-read after the scan to catch a profile switched mid-discovery.
pub fn global_inventory(
    profile: &str,
    game: &dyn Fn() -> Result<String>,
    documents: &Path,
    op: &Op,
) -> Result<Index> {
    op.check()?;
    let candidate = global_folder(&game()?, documents)?;
    op.check()?;
    if !candidate.is_dir() {
        return Err(Error::invalid(
            "The default Fallout 4 global Saves folder is absent. Choose the configured save folder explicitly; no directory was created.",
        ));
    }
    let root = external_root(&candidate)?;
    let result = inventory(profile, &game()?, &root, true, op)?;
    if result.game != DEFAULT_GAME || game()? != DEFAULT_GAME {
        return Err(Error::invalid(
            "The profile game changed during global save discovery. Select the profile again.",
        ));
    }
    Ok(result)
}
