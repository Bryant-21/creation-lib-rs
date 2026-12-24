//! Bundled per-game Papyrus type universes.
//!
//! The compiler resolves every type from source, and the shipping games carry
//! only compiled `.pex`; the `.psc` are a Creation Kit deliverable. This ships
//! one `.tar.gz` of headers per game, expanded on first use into a cache keyed
//! by the archive content, so a rebuilt corpus never mixes generations.

use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const FLAGS_SUFFIX: &str = ".flg";
const COMPLETE_MARKER: &str = ".complete";

const FO4_ARCHIVE: &[u8] = include_bytes!("../data/corpus/fo4.tar.gz");
const SKYRIMSE_ARCHIVE: &[u8] = include_bytes!("../data/corpus/skyrimse.tar.gz");
const STARFIELD_ARCHIVE: &[u8] = include_bytes!("../data/corpus/starfield.tar.gz");
// Headers of F4SE 0.7.x's loose scripts (FO4 1.11.240), so conversions compile its natives without F4SE installed.
const FO4_F4SE_ARCHIVE: &[u8] = include_bytes!("../data/corpus/fo4_f4se.tar.gz");

/// Header-emitter manifest (argument defaults and event signatures) shipped for FO4.
pub fn default_manifest() -> serde_json::Value {
    let payload: serde_json::Value =
        serde_json::from_str(include_str!("../data/fo4_papyrus_defaults.json")).expect("bundled manifest");
    serde_json::json!({
        "defaults": payload.get("defaults").cloned().unwrap_or_else(|| serde_json::json!({})),
        "events": payload.get("events").cloned().unwrap_or_else(|| serde_json::json!({})),
    })
}

fn bundled_archive(game: &str) -> Option<&'static [u8]> {
    match game.to_lowercase().as_str() {
        "fo4" => Some(FO4_ARCHIVE),
        "skyrimse" => Some(SKYRIMSE_ARCHIVE),
        "starfield" => Some(STARFIELD_ARCHIVE),
        "fo4_f4se" => Some(FO4_F4SE_ARCHIVE),
        _ => None,
    }
}

pub fn cache_root() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default();
            PathBuf::from(home).join("AppData").join("Local")
        });
    base.join("modkit21").join("papyrus_corpus")
}

fn hex12(digest: &[u8]) -> String {
    digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// Build `target` through `fill` in a sibling staging directory and move it into
/// place, so a killed run never leaves a half-corpus that looks finished: a partial
/// type universe resolves some calls and mistypes the rest on the caller's lines.
fn publish_dir(target: &Path, fill: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<Option<PathBuf>> {
    if source_vfs::is_file(&target.join(COMPLETE_MARKER)) {
        return Ok(Some(target.to_path_buf()));
    }
    static STAGING_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let staging = target.with_file_name(format!(
        "{}.{}.{}.part",
        target.file_name().unwrap().to_string_lossy(),
        std::process::id(),
        STAGING_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    let built = fill(&staging).and_then(|()| fs::write(staging.join(COMPLETE_MARKER), b""));
    if let Err(e) = built {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }
    if fs::rename(&staging, target).is_err() {
        // Another process finished first; its copy is equivalent.
        let _ = fs::remove_dir_all(&staging);
    }
    Ok(source_vfs::is_file(&target.join(COMPLETE_MARKER)).then(|| target.to_path_buf()))
}

fn unpack(archive: &[u8], dest: &Path) -> io::Result<()> {
    let gz = flate2::read::GzDecoder::new(archive);
    tar::Archive::new(gz).unpack(dest)
}

/// Expand the shipped corpus for `game` and return its root; `None` when none ships.
pub fn bundled_corpus_root(game: &str) -> io::Result<Option<PathBuf>> {
    bundled_corpus_root_in(game, &cache_root())
}

pub fn bundled_corpus_root_in(game: &str, cache: &Path) -> io::Result<Option<PathBuf>> {
    let Some(archive) = bundled_archive(game) else { return Ok(None) };
    let flags = bundled_flags(game);
    let mut digest = Sha256::new();
    digest.update(archive);
    if let Some((name, text)) = flags {
        digest.update(name);
        digest.update(text);
    }
    let key = hex12(&digest.finalize());
    fs::create_dir_all(cache)?;
    publish_dir(&cache.join(format!("{}-{key}", game.to_lowercase())), |staging| {
        unpack(archive, staging)?;
        match flags {
            Some((name, text)) => fs::write(staging.join(name), text),
            None => Ok(()),
        }
    })
}

/// The `.flg` written beside a game's headers: the archives carry declarations only, never the game's own file.
fn bundled_flags(game: &str) -> Option<(&'static str, &'static str)> {
    match game.to_lowercase().as_str() {
        "fo4" => Some((crate::headers::FLAGS_FILE_NAME, crate::headers::FLAGS)),
        "skyrimse" => Some(("TESV_Papyrus_Flags.flg", crate::headers::SKYRIM_FLAGS)),
        "starfield" => Some(("Starfield_Papyrus_Flags.flg", crate::headers::FLAGS)),
        _ => None,
    }
}

/// Headers for the loose `.pex` in the install's `Data/Scripts`, or `None` without any.
///
/// Script extenders (F4SE) ship their extended Form, ObjectReference, ... as loose `.pex`
/// only; the bundled corpus is vanilla, so these headers go ahead of it.
pub fn install_headers_root(game: &str, scripts_dir: &Path) -> Result<Option<PathBuf>, String> {
    install_headers_root_in(game, scripts_dir, &cache_root())
}

pub fn install_headers_root_in(game: &str, scripts_dir: &Path, cache: &Path) -> Result<Option<PathBuf>, String> {
    let io_err = |e: io::Error| e.to_string();
    let mut pex_paths = pex_files(scripts_dir, false).map_err(io_err)?;
    if pex_paths.is_empty() {
        return Ok(None);
    }
    pex_paths.sort();
    let mut digest = Sha256::new();
    for path in &pex_paths {
        let meta = fs::metadata(path).map_err(io_err)?;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        digest.update(format!("{}|{}|{}
", path.file_name().unwrap().to_string_lossy(), meta.len(), mtime_ns));
    }
    fs::create_dir_all(cache).map_err(io_err)?;
    let target = cache.join(format!("{}-install-{}", game.to_lowercase(), hex12(&digest.finalize())));
    let manifest = default_manifest();
    let mut failure = None;
    let root = publish_dir(&target, |staging| {
        for path in &pex_paths {
            write_headers_for_file(path, &manifest, staging, false).map_err(|e| {
                failure = Some(e);
                io::Error::other("header emit failed")
            })?;
        }
        Ok(())
    });
    match root {
        Ok(root) => Ok(root),
        Err(e) => Err(failure.unwrap_or_else(|| e.to_string())),
    }
}

/// Every `.pex` file under `root` (unsorted); an unreadable `root` is an error, unreadable subdirectories are skipped.
pub fn pex_files(root: &Path, recursive: bool) -> io::Result<Vec<PathBuf>> {
    let is_pex = |path: &PathBuf| path.extension().is_some_and(|x| x.eq_ignore_ascii_case("pex"));
    // A tree with a game's archives mounted at it lists through the VFS (real files still win).
    if source_vfs::overlaps_mount(root) {
        let files = if recursive { source_vfs::walk_files(root) } else { source_vfs::read_dir(root)? };
        return Ok(files.into_iter().filter(|path| is_pex(path) && source_vfs::is_file(path)).collect());
    }
    let mut pending = vec![root.to_owned()];
    let mut paths = Vec::new();
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(e) if directory == root => return Err(e),
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // The listing already carries each entry's type; only a link needs a stat (a file open on Windows).
            let listed = entry.file_type().ok().filter(|kind| !kind.is_symlink());
            if recursive && listed.map_or_else(|| source_vfs::is_dir(&path), |kind| kind.is_dir()) {
                pending.push(path.clone());
            }
            if path.extension().is_some_and(|x| x.eq_ignore_ascii_case("pex")) && listed.map_or_else(|| source_vfs::is_file(&path), |kind| kind.is_file()) {
                paths.push(path);
            }
        }
    }
    Ok(paths)
}

/// Emit the `.psc` headers of one `.pex` under `out_root` (`Ns:Name` -> `Ns/Name.psc`); returns how many were written.
pub fn write_headers_for_file(pex: &Path, manifest: &serde_json::Value, out_root: &Path, crlf: bool) -> Result<usize, String> {
    let headers = crate::headers::emit_headers_for_file(pex, manifest)?;
    let count = headers.len();
    for (name, text) in headers {
        let dest = name.split(':').fold(out_root.to_path_buf(), |p, part| p.join(part)).with_extension("psc");
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let text = if crlf { text.replace('\n', "\r\n") } else { text };
        fs::write(dest, text).map_err(|e| e.to_string())?;
    }
    Ok(count)
}

/// The user-flag definitions shipped alongside a corpus.
pub fn bundled_flags_file(root: &Path) -> Option<PathBuf> {
    fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(FLAGS_SUFFIX)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_once_and_reuses_the_cache() {
        let cache = tempfile::tempdir().unwrap();
        let first = bundled_corpus_root_in("fo4", cache.path()).unwrap().unwrap();
        assert!(first.join(COMPLETE_MARKER).is_file());
        assert!(first.join("Actor.psc").is_file());
        assert_eq!(fs::read_to_string(bundled_flags_file(&first).unwrap()).unwrap(), crate::headers::FLAGS);
        let marker = fs::metadata(first.join(COMPLETE_MARKER)).unwrap().modified().unwrap();
        let second = bundled_corpus_root_in("FO4", cache.path()).unwrap().unwrap();
        assert_eq!(first, second);
        assert_eq!(fs::metadata(second.join(COMPLETE_MARKER)).unwrap().modified().unwrap(), marker);
        assert!(bundled_corpus_root_in("fo76", cache.path()).unwrap().is_none());
    }

    #[test]
    fn install_headers_match_the_golden_listing() {
        let pex = tempfile::tempdir().unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/codegen_golden");
        for name in ["GAnd", "GBool", "GCast", "GArrLen"] {
            source_vfs::copy(fixtures.join(format!("{name}.pex")), pex.path().join(format!("{name}.pex"))).unwrap();
        }
        let cache = tempfile::tempdir().unwrap();
        let root = install_headers_root_in("fo4", pex.path(), cache.path()).unwrap().unwrap();
        let mut listing: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| format!("{} {:x}", e.file_name().to_string_lossy(), Sha256::digest(source_vfs::read(e.path()).unwrap())))
            .collect();
        listing.sort();
        assert_eq!(listing, include_str!("../tests/header_cache_golden.txt").lines().collect::<Vec<_>>());
    }
}
