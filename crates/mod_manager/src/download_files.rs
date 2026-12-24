//! Per-archive actions of the Downloads tab: hide/unhide (MO2's `removed=true` in the `.meta`),
//! delete, and status. Every path is confined to `<library>/downloads`.

use crate::error::{Error, Result};
use crate::fs::reject_links;
use crate::library_runtime::Library;
use rusqlite::params;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Downloaded,
    Installed,
    Missing,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Downloaded => "Downloaded",
            Status::Installed => "Installed",
            Status::Missing => "Missing",
        }
    }
}

pub fn status(archive: &Path, installed: bool) -> Status {
    match (archive.is_file(), installed) {
        (false, _) => Status::Missing,
        (true, true) => Status::Installed,
        (true, false) => Status::Downloaded,
    }
}

pub fn meta_path(archive: &Path) -> PathBuf {
    let mut name = archive.as_os_str().to_owned();
    name.push(".meta");
    name.into()
}

fn is_removed_line(line: &str) -> bool {
    line.split_once('=').is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("removed"))
}

pub fn is_hidden(archive: &Path) -> bool {
    std::fs::read_to_string(meta_path(archive)).is_ok_and(|text| {
        text.lines().any(|l| is_removed_line(l) && l.split_once('=').is_some_and(|(_, v)| v.trim().eq_ignore_ascii_case("true")))
    })
}

/// The archive's absolute path, proven to be an existing file inside `<root>/downloads`.
fn confined(root: &Path, archive: &Path) -> Result<PathBuf> {
    let escape = || Error::invalid("The download is outside the library downloads folder.");
    let base = root.join("downloads").canonicalize().map_err(|_| escape())?;
    reject_links(archive)?;
    let path = archive.canonicalize().map_err(|_| escape())?;
    if path.starts_with(&base) && path.is_file() { Ok(path) } else { Err(escape()) }
}

pub fn set_hidden(root: &Path, archive: &Path, hidden: bool) -> Result<()> {
    let archive = confined(root, archive)?;
    let meta = meta_path(&archive);
    let mut lines: Vec<String> = std::fs::read_to_string(&meta)
        .unwrap_or_default()
        .lines()
        .filter(|l| !is_removed_line(l))
        .map(str::to_owned)
        .collect();
    if !lines.iter().any(|l| l.trim() == "[General]") {
        lines.insert(0, "[General]".into());
    }
    let at = lines.iter().position(|l| l.trim() == "[General]").unwrap_or(0) + 1;
    lines.insert(at, format!("removed={hidden}"));
    std::fs::write(meta, lines.join("\r\n") + "\r\n")?;
    Ok(())
}

pub fn reveal(root: &Path, archive: &Path) -> Result<()> {
    let real = confined(root, archive)?;
    std::process::Command::new("explorer.exe").arg(format!("/select,{}", real.to_string_lossy().trim_start_matches(r"\\?\"))).spawn()?;
    Ok(())
}

/// `YYYY-MM-DD HH:MM` in the machine's local time zone for a unix timestamp.
pub fn format_time(seconds: u64) -> String {
    format_utc(local_seconds(seconds))
}

#[cfg(windows)]
fn local_seconds(seconds: u64) -> u64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
    const EPOCH_GAP_SECONDS: u64 = 11_644_473_600;
    let ticks = (seconds + EPOCH_GAP_SECONDS) * 10_000_000;
    let utc = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut local = utc;
    // SAFETY: both pointers are valid FILETIMEs on the stack.
    if unsafe { FileTimeToLocalFileTime(&utc, &mut local) } == 0 {
        return seconds;
    }
    ((u64::from(local.dwHighDateTime) << 32 | u64::from(local.dwLowDateTime)) / 10_000_000).saturating_sub(EPOCH_GAP_SECONDS)
}

#[cfg(not(windows))]
fn local_seconds(seconds: u64) -> u64 {
    seconds
}

fn format_utc(seconds: u64) -> String {
    let (days, rest) = ((seconds / 86_400) as i64, seconds % 86_400);
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}", rest / 3600, rest % 3600 / 60)
}

/// Deletes the archive, its `.meta` and its library record; never touches mods.
pub fn delete(library: &Library, archive: &Path) -> Result<()> {
    let real = confined(library.root(), archive)?;
    library.db(|db| {
        db.immediate(|tx| {
            tx.execute("DELETE FROM downloads WHERE path=?", params![archive.to_string_lossy()])?;
            Ok(())
        })
    })?;
    std::fs::remove_file(&real)?;
    match std::fs::remove_file(meta_path(&real)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Installer name suggestion: the `.meta`'s `modName=`/`name=`, else the archive name with
/// Nexus's `<name>-<modid>-<version>-<timestamp>` (or space-separated) decoration removed.
pub fn suggested_mod_name(archive: &Path) -> String {
    if let Ok(text) = std::fs::read_to_string(meta_path(archive)) {
        for wanted in ["modname", "name"] {
            let found = text.lines().filter_map(|l| l.split_once('=')).find_map(|(k, v)| {
                (k.trim().eq_ignore_ascii_case(wanted) && !v.trim().is_empty()).then(|| v.trim().to_owned())
            });
            if let Some(found) = found {
                return found;
            }
        }
    }
    let stem = archive.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    strip_nexus_decoration(&stem)
}

/// `(name length, mod id, version)` of a Nexus-decorated archive stem, if it has the decoration.
fn nexus_parts(stem: &str) -> Option<(usize, u64, String)> {
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let dashed: Vec<&str> = stem.split('-').collect();
    // name-modid-version(-version parts)-timestamp
    if let Some(i) = (1..dashed.len().saturating_sub(2)).find(|&i| {
        digits(dashed[i]) && dashed[i + 1..].iter().all(|t| digits(t)) && dashed.last().is_some_and(|t| t.len() >= 9)
    }) {
        let version = dashed[i + 1..dashed.len() - 1].join(".");
        return Some((dashed[..i].join("-").len(), dashed[i].parse().ok()?, version));
    }
    let spaced: Vec<&str> = stem.split(' ').collect();
    let version = |t: &str| {
        let t = t.trim_start_matches(['v', 'V']);
        !t.is_empty() && t.split('.').all(digits)
    };
    let timestamp = |t: &str| t.len() >= 16 && t.as_bytes()[4] == b'-' && t.contains('T') && digits(&t[..4]);
    if spaced.iter().any(|t| timestamp(t))
        && let Some(i) = (1..spaced.len().saturating_sub(1)).find(|&i| version(spaced[i]) && digits(spaced[i + 1]))
    {
        return Some((spaced[..i].join(" ").len(), spaced[i + 1].parse().ok()?, spaced[i].trim_start_matches(['v', 'V']).to_owned()));
    }
    None
}

fn strip_nexus_decoration(stem: &str) -> String {
    nexus_parts(stem).map_or_else(|| stem.to_owned(), |(name_len, ..)| stem[..name_len].to_owned())
}

/// What an archive's `.meta` (read-only) or, failing that, its file name says about its Nexus origin.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArchiveInfo {
    pub name: String,
    pub game: String,
    pub mod_id: i64,
    pub file_id: i64,
    pub version: String,
}

pub fn archive_info(archive: &Path) -> ArchiveInfo {
    let text = std::fs::read_to_string(meta_path(archive)).unwrap_or_default();
    let get = |wanted: &str| {
        text.lines()
            .filter_map(|l| l.split_once('='))
            .find_map(|(k, v)| (k.trim().eq_ignore_ascii_case(wanted) && !v.trim().is_empty()).then(|| v.trim().to_owned()))
            .unwrap_or_default()
    };
    let number = |wanted: &str| get(wanted).parse::<i64>().unwrap_or(0);
    let stem = archive.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let name = [get("modName"), get("name")].into_iter().find(|n| !n.is_empty()).unwrap_or_else(|| strip_nexus_decoration(&stem));
    let mut info = ArchiveInfo { name, game: get("gameName"), mod_id: number("modID"), file_id: number("fileID"), version: get("version") };
    if info.mod_id == 0
        && let Some((_, mod_id, version)) = nexus_parts(&stem)
    {
        info.mod_id = mod_id as i64;
        if info.version.is_empty() {
            info.version = version;
        }
    }
    info
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn nexus_decoration_is_stripped_in_both_variants_and_plain_names_are_left_alone() {
        assert_eq!(strip_nexus_decoration("Addictol 1.6 84214 1.6 2026-09-09T05-50Z Hbu637d2q"), "Addictol");
        assert_eq!(strip_nexus_decoration("Some Mod Name v2.1 123 2.1 2026-09-09T05-50Z x"), "Some Mod Name");
        assert_eq!(strip_nexus_decoration("Addictol-84214-1-6-1725861000"), "Addictol");
        assert_eq!(strip_nexus_decoration("Sim-Settlements-1234-2-0-1725861000"), "Sim-Settlements");
        assert_eq!(strip_nexus_decoration("My Mod 2.0"), "My Mod 2.0");
        assert_eq!(strip_nexus_decoration("Mod-2-3"), "Mod-2-3");
    }

    #[test]
    fn info_reads_meta_then_filename() {
        let dir = std::env::temp_dir().join(format!("mm_info_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("Cool Mod-555-2-1-1725861000.7z");
        std::fs::write(meta_path(&archive), "[General]\ngameName=fallout4\nmodID=77\nfileID=88\nversion=3.0\nmodName=Cool\n").unwrap();
        let info = archive_info(&archive);
        assert_eq!((info.mod_id, info.file_id, info.version.as_str(), info.game.as_str(), info.name.as_str()), (77, 88, "3.0", "fallout4", "Cool"));
        let info = archive_info(&dir.join("Cool Mod-555-2-1-1725861000.zip"));
        assert_eq!((info.mod_id, info.file_id, info.version.as_str(), info.name.as_str()), (555, 0, "2.1", "Cool Mod"));
        assert_eq!(archive_info(&dir.join("plain.zip")).mod_id, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
