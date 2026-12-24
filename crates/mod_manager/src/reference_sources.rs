use crate::db::records;
use crate::encoding;
use crate::error::{Error, Result};
use crate::executables::{local_mod_target, resolve, text};
use crate::fs::{FileTree, fingerprint, reject_links, relative_path};
use crate::library_view::{LIBRARY_MARKER, LibraryBase};
use crate::op::Op;
use crate::text::fold;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub type DirectoryIdentity = (u64, u64);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReferenceReview {
    pub library_id: String,
    pub profile_id: String,
    pub mod_id: String,
    pub name: Value,
    pub old_source: Value,
    pub source: String,
    pub files: usize,
    pub bytes: u64,
    pub profiles: u64,
    pub expected: String,
    pub fingerprint: String,
    pub directory_identity: DirectoryIdentity,
}

/// Case-insensitive `is_relative_to`, as `PureWindowsPath` compares.
pub fn within(child: &Path, parent: &Path) -> bool {
    let child = fold(&child.to_string_lossy()).replace('\\', "/");
    let parent = fold(&parent.to_string_lossy()).replace('\\', "/");
    child == parent || child.starts_with(&format!("{}/", parent.trim_end_matches('/')))
}

/// `(st_dev, st_ino)` of a directory: volume serial and file index.
pub fn directory_identity(path: &Path) -> Result<DirectoryIdentity> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
        };
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is owned by `handle` and `info` is a valid out pointer.
        if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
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

pub fn directory(base: &dyn LibraryBase, source: &str) -> Result<(PathBuf, DirectoryIdentity)> {
    if source.trim().is_empty() {
        return Err(Error::invalid("Choose an existing source folder first."));
    }
    let path = std::path::absolute(source)?;
    if !local_mod_target(&path)? {
        return Err(Error::invalid(
            "Choose an ordinary local source folder; network/drive roots are unsupported.",
        ));
    }
    reject_links(&path)?;
    if !path.is_dir() {
        return Err(Error::invalid("The selected source folder is unavailable."));
    }
    let root = resolve(&path)?;
    let owned = base.root();
    if within(&root, owned) || within(owned, &root) {
        return Err(Error::invalid(
            "Reference folders must be separate from the manager-owned library.",
        ));
    }
    if root
        .ancestors()
        .any(|parent| parent.join(LIBRARY_MARKER).is_file())
    {
        return Err(Error::invalid(
            "Reference folders must be outside manager-owned libraries.",
        ));
    }
    let identity = directory_identity(&root)?;
    Ok((root, identity))
}

fn validate_destinations(paths: &[String]) -> Result<()> {
    let mut known = BTreeSet::new();
    for raw in paths {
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

/// `(file count, total bytes, digest)` of a source folder.
pub fn inventory(root: &Path, op: &Op, validate: bool) -> Result<(usize, u64, String)> {
    let mut tree = FileTree::new(root)?
        .with_cancel(op.cancel)
        .collect_directories(FileTree::DIRECTORY_LIMIT);
    let mut files = Vec::new();
    let mut size = 0;
    let mut names = Vec::new();
    for entry in tree.by_ref() {
        let (name, path) = entry?;
        let stamp = fingerprint(&path)?;
        size += stamp.size;
        names.push(name.clone());
        files.push((name, stamp));
        if files.len() > 200000 {
            return Err(Error::invalid(if validate {
                "Target source review exceeds 200,000 files."
            } else {
                "Source review exceeds its 200,000-file limit."
            }));
        }
    }
    if files.is_empty() {
        return Err(Error::invalid(
            "Choose a source folder containing mod files.",
        ));
    }
    op.check()?;
    if validate {
        validate_destinations(&names)?;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let files: Vec<Value> = files
        .iter()
        .map(|(name, s)| json!([name, s.device, s.index, s.size, s.mtime_ns as i64]))
        .collect();
    let directories: Vec<&String> = tree.directories().into_iter().flatten().collect();
    Ok((
        files.len(),
        size,
        encoding::digest(&json!([files, directories]), false, false),
    ))
}

fn state(connection: &Connection, profile: &str, id: &str) -> Result<Value> {
    records(connection, "SELECT m.id,m.name,m.source,m.kind FROM mods m JOIN entries e ON e.mod_id=m.id WHERE e.profile_id=? AND m.id=?", params![profile, id])?.into_iter().next().filter(|v| v["kind"] == "external").ok_or_else(|| Error::invalid("Choose a referenced source mod in this local profile."))
}

pub fn review(
    connection: &Connection,
    base: &dyn LibraryBase,
    profile: &str,
    id: &str,
    source: &str,
    op: &Op,
) -> Result<ReferenceReview> {
    let (root, identity) = directory(base, source)?;
    let data = state(connection, profile, id)?;
    let profiles =
        connection.query_row("SELECT count(*) FROM entries WHERE mod_id=?", [id], |row| {
            row.get::<_, u64>(0)
        })?;
    let (count, size, fingerprint) = inventory(&root, op, false)?;
    let source = root.to_string_lossy().into_owned();
    if directory(base, &source)?.1 != identity {
        return Err(Error::invalid(
            "Source folder changed during review. Review it again.",
        ));
    }
    Ok(ReferenceReview {
        library_id: base.id().into(),
        profile_id: profile.into(),
        mod_id: id.into(),
        name: data["name"].clone(),
        old_source: data["source"].clone(),
        source,
        files: count,
        bytes: size,
        profiles,
        expected: encoding::digest(&data, false, false),
        fingerprint,
        directory_identity: identity,
    })
}

pub fn apply(
    connection: &Connection,
    base: &dyn LibraryBase,
    plan: &ReferenceReview,
    accept: bool,
    op: &Op,
) -> Result<()> {
    if !accept {
        return Err(Error::invalid(
            "Confirm that this folder is the same referenced mod before relinking it.",
        ));
    }
    if plan.library_id != base.id() {
        return Err(Error::invalid("Library changed; review the source again."));
    }
    base.runtime_write_guard()?;
    let source = &plan.source;
    let (root, identity) = directory(base, source)?;
    if identity != plan.directory_identity || inventory(&root, op, false)?.2 != plan.fingerprint {
        return Err(Error::invalid(
            "Source files changed after review. Review this folder again.",
        ));
    }
    connection.execute_batch("BEGIN IMMEDIATE")?;
    let (profile, id) = (&plan.profile_id, &plan.mod_id);
    let old = state(connection, profile, id)?;
    if encoding::digest(&old, false, false) != plan.expected
        || directory(base, source)?.1 != identity
    {
        return Err(Error::invalid(
            "Reference metadata or source identity changed. Review it again.",
        ));
    }
    op.check()?;
    connection.execute_batch("CREATE TABLE IF NOT EXISTS reference_relinks(sequence INTEGER PRIMARY KEY AUTOINCREMENT, profile_id TEXT NOT NULL,mod_id TEXT NOT NULL,before_state TEXT NOT NULL,expected TEXT NOT NULL)")?;
    connection.execute("UPDATE mods SET source=? WHERE id=?", params![source, id])?;
    let expected = encoding::digest(&state(connection, profile, id)?, false, false);
    connection.execute(
        "INSERT INTO reference_relinks(profile_id,mod_id,before_state,expected) VALUES (?,?,?,?)",
        params![profile, id, old.to_string(), expected],
    )?;
    op.hit("reference_sources.apply")?;
    op.check()?;
    if directory(base, source)?.1 != identity {
        return Err(Error::invalid("Source directory changed before commit."));
    }
    base.runtime_write_guard()
}

fn has_history(connection: &Connection) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='reference_relinks' AND type='table')",
        [],
        |r| r.get(0),
    )?)
}

pub fn undoable(connection: &Connection, profile: &str) -> Result<Vec<String>> {
    if !has_history(connection)? {
        return Ok(Vec::new());
    }
    Ok(records(connection, "SELECT DISTINCT r.mod_id FROM reference_relinks r JOIN entries e ON r.mod_id=e.mod_id WHERE r.profile_id=? AND e.profile_id=?", params![profile,profile])?.iter().map(|v| text(v,"mod_id").into()).collect())
}

pub fn undo(
    connection: &Connection,
    base: &dyn LibraryBase,
    profile: &str,
    id: &str,
    op: &Op,
) -> Result<()> {
    base.runtime_write_guard()?;
    connection.execute_batch("BEGIN IMMEDIATE")?;
    if !has_history(connection)? {
        return Err(Error::invalid(
            "This reference has no source relink to undo.",
        ));
    }
    let blocked = || {
        Error::invalid("Reference changed since relinking, or no relink exists. Undo is blocked.")
    };
    let saved = records(connection, "SELECT * FROM reference_relinks WHERE profile_id=? AND mod_id=? ORDER BY sequence DESC LIMIT 1", params![profile,id])?.into_iter().next().ok_or_else(blocked)?;
    if encoding::digest(&state(connection, profile, id)?, false, false) != text(&saved, "expected")
    {
        return Err(blocked());
    }
    let old = encoding::parse_json(text(&saved, "before_state"))?;
    op.check()?;
    connection.execute(
        "UPDATE mods SET source=? WHERE id=?",
        params![text(&old, "source"), id],
    )?;
    connection.execute(
        "DELETE FROM reference_relinks WHERE sequence=?",
        [saved["sequence"].as_i64().unwrap_or_default()],
    )?;
    op.hit("reference_sources.undo")?;
    op.check()?;
    base.runtime_write_guard()
}
