//! Reviewed deletion of one recovery backup (`.history/<id>/payload`), journaled in
//! `.history-prune` so an interruption either restores or finishes the deletion on reopen.

use crate::db::records;
use crate::error::{CommittedRecord, Error, Result};
use crate::fs::{fingerprint, reject_links, relative_path};
use crate::keys::transaction_key;
use crate::library_runtime::{Library, RecoveryEntry};
use crate::op::Op;
use crate::profile_state::read_text;
use crate::text::field as text;
use crate::{encoding, package, transactions};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const LIMIT: usize = 64 * 1024 * 1024;

/// What a reviewed deletion will remove; `token` guards against drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub operation_id: String,
    pub mod_id: String,
    pub name: String,
    pub kind: String,
    pub token: String,
    pub files: u64,
    pub bytes: u64,
}

fn paths(library: &Library, id: &str) -> Result<[PathBuf; 3]> {
    transaction_key(id)?;
    let root = library.root();
    let result = [
        root.join(".history").join(id).join("payload"),
        root.join(".history-prune").join(id).join("payload"),
        root.join(".history-prune").join(format!("{id}.json")),
    ];
    for path in &result {
        reject_links(path)?;
    }
    Ok(result)
}

/// `{name: {size, sha256}}` and the directory names of a folder that must not change meanwhile.
pub(crate) fn snapshot(path: &Path, op: &Op) -> Result<(Value, Vec<String>)> {
    let files = transactions::manifest(path, op)?;
    let package = package::directory(path, op.cancel)?;
    let listed: BTreeSet<String> = package.files().into_values().collect();
    let manifest: BTreeSet<String> = files
        .as_object()
        .map(|v| v.keys().cloned().collect())
        .unwrap_or_default();
    if listed != manifest {
        return Err(Error::invalid("Recovery backup changed while reviewing it."));
    }
    Ok((files, package.directories.iter().cloned().collect()))
}

pub(crate) fn totals(files: &Value) -> (u64, u64) {
    let files = files.as_object().expect("manifest is an object");
    (
        files.len() as u64,
        files.values().map(|v| v["size"].as_u64().unwrap_or(0)).sum(),
    )
}

fn operation(conn: &rusqlite::Connection, id: &str) -> Result<(Value, String)> {
    let record = records(conn, "SELECT * FROM operations WHERE id=?", [id])?
        .into_iter()
        .next()
        .ok_or_else(|| Error::invalid("Recovery entry no longer exists."))?;
    let malformed =
        || Error::invalid("Recovery metadata is malformed; preserve it for manual review.");
    let state = encoding::parse_json(text(&record, "snapshot")).map_err(|_| malformed())?;
    if !state.is_object() {
        return Err(malformed());
    }
    let item = &state["mod"];
    if !item.is_object()
        || item["kind"] != "owned"
        || transaction_key(text(item, "id"))? != transaction_key(text(&record, "mod_id"))?
        || !["reinstall", "uninstall", "restore"].contains(&text(&record, "kind"))
        || !item["name"].is_string()
    {
        return Err(Error::invalid(
            "This entry is not a removable owned recovery payload.",
        ));
    }
    Ok((record, text(item, "name").into()))
}

struct Reviewed {
    review: Review,
    operation: Value,
    files: Value,
    directories: Vec<String>,
}

fn review_inner(
    library: &Library,
    conn: &rusqlite::Connection,
    id: &str,
    op: &Op,
) -> Result<Reviewed> {
    let (operation, name) = operation(conn, id)?;
    let (files, directories) = snapshot(&paths(library, id)?[0], op)?;
    let token = encoding::digest(&json!([operation, files, directories]), true, false);
    let (count, bytes) = totals(&files);
    Ok(Reviewed {
        review: Review {
            operation_id: id.into(),
            mod_id: text(&operation, "mod_id").into(),
            name,
            kind: text(&operation, "kind").into(),
            token,
            files: count,
            bytes,
        },
        operation,
        files,
        directories,
    })
}

pub(crate) fn remove_empty(path: &Path) -> Result<()> {
    reject_links(path)?;
    if path.is_dir() && std::fs::read_dir(path)?.next().is_none() {
        std::fs::remove_dir(path)?;
    }
    Ok(())
}

/// Renames without replacing an existing destination (Windows `MoveFileW` semantics).
pub(crate) fn rename_exclusive(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileW;
        let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain(Some(0)).collect() };
        // SAFETY: both buffers are NUL terminated and outlive the call.
        if unsafe { MoveFileW(wide(from).as_ptr(), wide(to).as_ptr()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::fs::hard_link(from, to)?;
        std::fs::remove_file(from)
    }
}

/// Writes a new durable file next to `path` and moves it into place; fails if `path` exists.
pub(crate) fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or(Path::new(""));
    reject_links(parent)?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_file_name(format!(
        "{}.{}.tmp",
        path.file_stem().unwrap_or_default().to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        Ok(rename_exclusive(&temporary, path)?)
    })();
    let _ = std::fs::remove_file(&temporary);
    result
}

pub(crate) fn write(path: &Path, record: &Value, limit: usize) -> Result<()> {
    let encoded = encoding::encode(record, true, true);
    if encoded.len() > limit {
        return Err(Error::invalid(
            "Recovery deletion receipt exceeds its 64 MiB safety limit.",
        ));
    }
    write_new(path, encoded.as_bytes())
}

pub(crate) fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v))
}

/// Shape check shared by the two receipts' `manifest`/`directories` members.
pub(crate) fn check_manifest(files: &Value, directories: &Value) -> Result<()> {
    let files = files
        .as_object()
        .filter(|v| v.len() <= 500_000)
        .ok_or_else(|| Error::invalid("file manifest"))?;
    for (name, item) in files {
        let fields = item
            .as_object()
            .ok_or_else(|| Error::invalid("file manifest"))?;
        if relative_path(name, false)? != *name
            || fields.len() != 2
            || !fields.contains_key("size")
            || !fields.contains_key("sha256")
            || item["size"]
                .as_u64()
                .is_none_or(|v| v > 64 * 1024 * 1024 * 1024)
            || !valid_digest(text(item, "sha256"))
        {
            return Err(Error::invalid("file manifest"));
        }
    }
    let directories = directories
        .as_array()
        .filter(|v| v.len() <= 1_000_000)
        .ok_or_else(|| Error::invalid("directory manifest"))?;
    let mut seen = BTreeSet::new();
    for dir in directories {
        let name = dir
            .as_str()
            .ok_or_else(|| Error::invalid("directory manifest"))?;
        if !seen.insert(name) || relative_path(name, false)? != name {
            return Err(Error::invalid("directory manifest"));
        }
    }
    package::validate_destinations(&files.keys().cloned().collect::<Vec<_>>())
}

fn record(library: &Library, path: &Path, limit: usize) -> Result<Value> {
    let result = (|| -> Result<Value> {
        let record = encoding::parse_json(&read_text(path, limit as u64)?)?;
        let fields: BTreeSet<_> = record
            .as_object()
            .ok_or_else(|| Error::invalid("structure"))?
            .keys()
            .map(String::as_str)
            .collect();
        if fields
            != BTreeSet::from([
                "version",
                "library",
                "operation",
                "manifest",
                "directories",
                "token",
            ])
            || record["version"] != 1
            || text(&record, "library") != library.id()
        {
            return Err(Error::invalid("identity or structure"));
        }
        let op = &record["operation"];
        if op
            .as_object()
            .ok_or_else(|| Error::invalid("operation"))?
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>()
            != BTreeSet::from(["id", "kind", "mod_id", "snapshot", "created"])
        {
            return Err(Error::invalid("operation structure"));
        }
        let id = transaction_key(text(op, "id"))?;
        let mod_id = transaction_key(text(op, "mod_id"))?;
        let state = encoding::parse_json(text(op, "snapshot"))?;
        if state["mod"]["kind"] != "owned"
            || transaction_key(text(&state["mod"], "id"))? != mod_id
            || !["reinstall", "uninstall", "restore"].contains(&text(op, "kind"))
            || paths(library, &id)?[2] != path
        {
            return Err(Error::invalid("operation identity"));
        }
        check_manifest(&record["manifest"], &record["directories"])?;
        if encoding::digest(
            &json!([op, record["manifest"], record["directories"]]),
            true,
            false,
        ) != text(&record, "token")
        {
            return Err(Error::invalid("receipt digest"));
        }
        Ok(record)
    })();
    result.map_err(|_| {
        Error::invalid("Invalid recovery deletion receipt; preserve it for manual review.")
    })
}

fn rollback(library: &Library, record: &Value) -> Result<()> {
    let [source, trash, journal] = paths(library, text(&record["operation"], "id"))?;
    if trash.exists() {
        if source.exists() || !trash.is_dir() {
            return Err(Error::invalid(
                "Recovery deletion rollback has conflicting locations; both were preserved.",
            ));
        }
        std::fs::create_dir_all(source.parent().unwrap())?;
        rename_exclusive(&trash, &source)?;
    } else if !source.is_dir() {
        return Err(Error::invalid(
            "Recovery deletion rollback has no intact payload; preserve the receipt.",
        ));
    }
    std::fs::remove_file(journal)?;
    remove_empty(trash.parent().unwrap())
}

pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let mut stream = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut block = vec![0u8; 1024 * 1024];
    loop {
        let count = stream.read(&mut block)?;
        if count == 0 {
            return Ok(format!("{:x}", digest.finalize()));
        }
        digest.update(&block[..count]);
    }
}

fn purge(library: &Library, record: &Value, op: &Op, prefix: &str) -> Result<()> {
    purge_at(
        record,
        op,
        prefix,
        paths(library, text(&record["operation"], "id"))?,
    )
}

/// Removes the reviewed content from the trash folder, file by file, then the journal.
/// Anything not in the receipt aborts the cleanup and is preserved.
pub(crate) fn purge_at(
    record: &Value,
    op: &Op,
    prefix: &str,
    [source, trash, journal]: [PathBuf; 3],
) -> Result<()> {
    if source.exists() {
        return Err(Error::invalid(
            "Committed recovery deletion has an unexpected original payload; preserve both locations.",
        ));
    }
    if trash.exists() {
        let (files, mut dirs) = snapshot(&trash, &Op::none())?;
        let approved = record["directories"].as_array().unwrap();
        if dirs.iter().any(|v| !approved.contains(&json!(v)))
            || files
                .as_object()
                .unwrap()
                .iter()
                .any(|(name, value)| record["manifest"].get(name) != Some(value))
        {
            return Err(Error::invalid(
                "Pending recovery cleanup contains changed or unexpected content. It was preserved for manual review.",
            ));
        }
        let mut names: Vec<_> = files.as_object().unwrap().keys().collect();
        names.sort();
        for name in names {
            let path = trash.join(name);
            reject_links(&path)?;
            let before = fingerprint(&path)?;
            let checksum = sha256_file(&path)?;
            reject_links(&path)?;
            let after = fingerprint(&path)?;
            if before != after
                || after.size != files[name]["size"].as_u64().unwrap()
                || checksum != text(&files[name], "sha256")
            {
                return Err(Error::invalid(
                    "Pending recovery file changed during cleanup. It was preserved.",
                ));
            }
            std::fs::remove_file(&path)?;
            op.hit(&format!("{prefix}.file-removed"))?;
        }
        dirs.sort_by(|a, b| (b.matches('/').count(), b).cmp(&(a.matches('/').count(), a)));
        for dir in dirs {
            let path = trash.join(dir);
            reject_links(&path)?;
            std::fs::remove_dir(path)?;
        }
        reject_links(&trash)?;
        std::fs::remove_dir(&trash)?;
    }
    remove_empty(trash.parent().unwrap())?;
    remove_empty(source.parent().unwrap())?;
    std::fs::remove_file(journal)?;
    Ok(())
}

fn recover_locked(library: &Library, op: &Op) -> Result<Vec<String>> {
    let base = library.root().join(".history-prune");
    reject_links(&base)?;
    if !base.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries = std::fs::read_dir(base)?
        .map(|v| v.map(|v| v.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();
    let mut count = 0;
    let mut messages = Vec::new();
    for path in entries {
        reject_links(&path)?;
        if path.extension().is_none_or(|v| v != "json") {
            continue;
        }
        count += 1;
        if count > 100 {
            return Err(Error::invalid(
                "Recovery deletion exceeds its 100-receipt recovery limit.",
            ));
        }
        let record = record(library, &path, LIMIT)?;
        let row = library.db(|db| {
            Ok(records(
                db.conn(),
                "SELECT * FROM operations WHERE id=?",
                [text(&record["operation"], "id")],
            )?
            .into_iter()
            .next())
        })?;
        if let Some(row) = row {
            if row != record["operation"] {
                return Err(Error::invalid(
                    "Recovery deletion metadata changed; preserve both locations for manual review.",
                ));
            }
            rollback(library, &record)?;
            messages.push("Restored an interrupted, uncommitted recovery-backup deletion.".into());
        } else {
            purge(library, &record, op, "history_prune")?;
            messages.push("Finished a committed deletion of reviewed recovery content.".into());
        }
    }
    Ok(messages)
}

pub fn recover(library: &Library, op: &Op) -> Result<Vec<RecoveryEntry>> {
    library.runtime_write_guard()?;
    let _lease = library.lock(false)?;
    Ok(recover_locked(library, op)?
        .into_iter()
        .map(RecoveryEntry::Message)
        .collect())
}

pub fn review(library: &Library, id: &str, op: &Op) -> Result<Review> {
    library.runtime_write_guard()?;
    let _lease = library.lock(false)?;
    library.owned().recover_locked()?;
    recover_locked(library, op)?;
    let id = transaction_key(id)?;
    library.db(|db| Ok(review_inner(library, db.conn(), &id, op)?.review))
}

/// Deletes the reviewed recovery backup; returns its operation id.
pub fn remove(library: &Library, plan: &Review, op: &Op) -> Result<String> {
    library.runtime_write_guard()?;
    let _lease = library.lock(false)?;
    library.runtime_write_guard()?;
    library.owned().recover_locked()?;
    recover_locked(library, op)?;
    let id = transaction_key(&plan.operation_id)?;
    library.db(|db| {
        let conn = db.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let current = review_inner(library, conn, &id, op)?;
        if current.review != *plan {
            return Err(Error::invalid(
                "Recovery entry or payload changed after review. Review deletion again.",
            ));
        }
        let [source, trash, journal] = paths(library, &id)?;
        if trash.parent().unwrap().exists() || journal.exists() {
            return Err(Error::invalid(
                "Recovery deletion destination is already occupied.",
            ));
        }
        let record = json!({
            "version": 1,
            "library": library.id(),
            "operation": current.operation,
            "manifest": current.files,
            "directories": current.directories,
            "token": plan.token,
        });
        op.check()?;
        let result = (|| -> Result<()> {
            write(&journal, &record, LIMIT)?;
            op.hit("history_prune.receipt")?;
            op.check()?;
            std::fs::create_dir(trash.parent().unwrap())?;
            rename_exclusive(&source, &trash)?;
            op.hit("history_prune.moved")?;
            op.check()?;
            conn.execute("DELETE FROM operations WHERE id=?", [&id])?;
            op.hit("history_prune.metadata")?;
            op.check()?;
            library.runtime_write_guard()?;
            conn.execute_batch("COMMIT")?;
            op.hit("history_prune.committed")?;
            purge(library, &record, op, "history_prune")
        })();
        let Err(original) = result else {
            return Ok(id.clone());
        };
        if !conn.is_autocommit() {
            conn.execute_batch("ROLLBACK")?;
        }
        let gone = library.db(|check| {
            Ok(records(check.conn(), "SELECT 1 FROM operations WHERE id=?", [&id])?.is_empty())
        })?;
        if gone {
            return Err(Error::Committed(CommittedRecord {
                mod_id: plan.mod_id.clone(),
                kind: "prune".into(),
            }));
        }
        if journal.exists() {
            rollback(library, &record)?;
        }
        Err(original)
    })
}
