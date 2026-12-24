//! Recoverable transactions for strictly manager-owned mod payloads.
//!
//! The journal (`.transactions/`) and recovery history (`.history/`) formats are user data on
//! disk and must stay readable across versions.

use crate::db::records;
use crate::error::{CommittedRecord, Error, Result};
use crate::fs::{reject_links, relative_path};
use crate::lease::FileLease;
use crate::library_runtime::{Library, RecoveryEntry};
use crate::op::Op;
use crate::package::{self, Package};
use crate::payload::{self, CopySource};
use crate::text::{field as text, fold};
use crate::{encoding, organization};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub use crate::keys::{transaction_digest, transaction_key};

const MOD_COLUMNS: [&str; 13] = [
    "id",
    "name",
    "source",
    "kind",
    "version",
    "category",
    "notes",
    "tags",
    "nexus_game",
    "nexus_mod_id",
    "nexus_file_id",
    "manifest",
    "categories_json",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedReview {
    pub mod_id: String,
    pub name: String,
    pub token: String,
    pub profiles: Vec<String>,
    pub changed: Vec<String>,
    pub file_count: u64,
    pub bytes: u64,
}

/// One recoverable operation that still has a payload backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub mod_id: String,
    pub path: String,
    pub current: bool,
}

/// What `review_restore` shows for a recovery entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreEntry {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub mod_id: String,
    pub path: String,
    pub backup_token: String,
    pub file_count: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NexusOrigin {
    pub version: String,
    pub game: String,
    pub mod_id: i64,
    pub file_id: i64,
}

pub struct OwnedInstall<'a> {
    pub name: String,
    pub profile_id: String,
    pub enabled: bool,
    pub nexus: Option<NexusOrigin>,
    pub review: Option<OwnedReview>,
    pub restored: Option<Value>,
    pub expected_manifest_token: Option<String>,
    pub restore_directories: Vec<String>,
    pub empty_mod: bool,
    /// Insert the new empty mod after this mod id (empty mods only).
    pub after: String,
    pub validate_before_commit: Option<&'a (dyn Fn() -> Result<()> + Sync)>,
    pub attach_metadata: Option<&'a AttachMetadata>,
}

/// Runs inside the install transaction once the mod row exists.
pub type AttachMetadata = dyn Fn(&rusqlite::Transaction<'_>, &str) -> Result<()> + Sync;

impl OwnedInstall<'_> {
    pub fn new(name: &str, profile_id: &str) -> Self {
        Self {
            name: name.into(),
            profile_id: profile_id.into(),
            enabled: true,
            nexus: None,
            review: None,
            restored: None,
            expected_manifest_token: None,
            restore_directories: Vec::new(),
            empty_mod: false,
            after: String::new(),
            validate_before_commit: None,
            attach_metadata: None,
        }
    }
}

pub struct OwnedTransactions<'a> {
    library: &'a Library,
}

impl Library {
    pub fn owned(&self) -> OwnedTransactions<'_> {
        OwnedTransactions { library: self }
    }
}

pub(crate) fn record_operation(conn: &Connection, record: &Value, snapshot: &Value) -> Result<()> {
    conn.execute(
        "INSERT INTO operations(id,kind,mod_id,snapshot) VALUES (?,?,?,?)",
        params![
            text(record, "id"),
            text(record, "kind"),
            text(record, "mod_id"),
            snapshot.to_string()
        ],
    )?;
    Ok(())
}

fn restore_entries(conn: &Connection, entries: &Value, mod_id: &str) -> Result<()> {
    for entry in entries
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid recovery profile entries."))?
    {
        let profile = text(entry, "profile_id");
        if records(conn, "SELECT id FROM profiles WHERE id=?", [profile])?.is_empty() {
            continue;
        }
        let mut order: Vec<_> = records(
            conn,
            "SELECT mod_id FROM entries WHERE profile_id=? ORDER BY priority,mod_id",
            [profile],
        )?
        .into_iter()
        .map(|v| text(&v, "mod_id").to_string())
        .collect();
        let priority = entry["priority"]
            .as_i64()
            .unwrap_or(0)
            .max(0)
            .min(order.len() as i64) as usize;
        order.insert(priority, mod_id.into());
        conn.execute(
            "INSERT INTO entries VALUES (?,?,?,?,?)",
            params![
                profile,
                mod_id,
                priority,
                entry["enabled"].as_i64().unwrap_or(0),
                text(entry, "group_name")
            ],
        )?;
        for (index, id) in order.iter().enumerate() {
            conn.execute(
                "UPDATE entries SET priority=? WHERE profile_id=? AND mod_id=?",
                params![index, profile, id],
            )?;
        }
    }
    Ok(())
}

fn restore_links(conn: &Connection, snapshot: &Value) -> Result<()> {
    let Some(links) = snapshot.get("overlays") else {
        return Ok(());
    };
    let invalid = || Error::invalid("Recovery additive-update association is invalid.");
    let keys: BTreeSet<_> = ["overlay_id", "profile_id", "target_id", "base_id", "source"]
        .into_iter()
        .collect();
    for link in links.as_array().ok_or_else(invalid)? {
        if link
            .as_object()
            .map(|v| v.keys().map(String::as_str).collect::<BTreeSet<_>>())
            != Some(keys.clone())
            || link["overlay_id"] != snapshot["mod"]["id"]
        {
            return Err(invalid());
        }
        conn.execute(
            "INSERT OR REPLACE INTO reference_overlays VALUES (?,?,?,?,?)",
            params![
                text(link, "overlay_id"),
                text(link, "profile_id"),
                text(link, "target_id"),
                text(link, "base_id"),
                text(link, "source")
            ],
        )?;
    }
    Ok(())
}

fn insert_restored(conn: &Connection, value: &Value) -> Result<()> {
    let values: Vec<_> = MOD_COLUMNS
        .iter()
        .map(|key| match &value[*key] {
            Value::String(v) => rusqlite::types::Value::Text(v.clone()),
            Value::Number(v) => rusqlite::types::Value::Integer(v.as_i64().unwrap_or(0)),
            _ => rusqlite::types::Value::Null,
        })
        .collect();
    conn.execute(
        &format!(
            "INSERT INTO mods ({}) VALUES ({})",
            MOD_COLUMNS.join(","),
            vec!["?"; MOD_COLUMNS.len()].join(",")
        ),
        rusqlite::params_from_iter(values),
    )?;
    Ok(())
}

fn paths(root: &Path, library: &str, record: &Value) -> Result<[PathBuf; 4]> {
    let operation = transaction_key(text(record, "id"))?;
    let identifier = transaction_key(text(record, "mod_id"))?;
    let kind = text(record, "kind");
    let origin = text(record, "origin");
    if record["format"] != 1
        || record["library"] != library
        || !matches!(
            kind,
            "install" | "reinstall" | "uninstall" | "restore" | "migrate"
        )
        || !record["old_present"].is_boolean()
        || (matches!(kind, "install" | "migrate") && record["old_present"] == true)
        || (kind == "migrate"
            && (origin.len() != 64
                || !origin
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))))
        || (matches!(kind, "reinstall" | "uninstall") && record["old_present"] != true)
    {
        return Err(Error::invalid(
            "Invalid or foreign owned transaction journal; manual review is required.",
        ));
    }
    let result = [
        root.join(".transactions").join(format!("{operation}.json")),
        root.join(".staging")
            .join(format!("transaction-{operation}")),
        root.join("mods").join(identifier),
        root.join(".history").join(operation).join("payload"),
    ];
    for path in &result {
        reject_links(path)?;
    }
    Ok(result)
}

/// Journal paths: `[journal, stage, destination, backup]`.
pub(crate) fn journal_paths(root: &Path, library: &str, record: &Value) -> Result<[PathBuf; 4]> {
    paths(root, library, record)
}

/// Writes the durable journal record and returns it.
pub(crate) fn begin(
    root: &Path,
    library: &str,
    kind: &str,
    mod_id: &str,
    old_present: bool,
    origin: Option<&str>,
) -> Result<Value> {
    let mut record = json!({"format":1,"library":library,"id":uuid::Uuid::new_v4().simple().to_string(),"kind":kind,"mod_id":transaction_key(mod_id)?,"old_present":old_present});
    if kind == "migrate" {
        record["origin"] = json!(origin);
    }
    let [journal, stage, _, backup] = paths(root, library, &record)?;
    if journal.exists() || stage.exists() || backup.parent().expect("backup has a parent").exists() {
        return Err(Error::invalid("Transaction path is already occupied."));
    }
    let temporary = journal.with_extension("tmp");
    reject_links(&temporary)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    file.write_all(record.to_string().as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temporary, journal)?;
    Ok(record)
}

pub(crate) fn finish(root: &Path, library: &str, record: &Value) -> Result<()> {
    let [journal, _, _, _] = paths(root, library, record)?;
    match std::fs::remove_file(journal) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn quarantine(root: &Path, path: &Path, record: &Value, label: &str) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    reject_links(path)?;
    let target = root
        .join(".history")
        .join(transaction_key(text(record, "id"))?)
        .join(relative_path(label, false)?);
    reject_links(&target)?;
    std::fs::create_dir_all(target.parent().expect("target has a parent"))?;
    if target.exists() {
        return Err(Error::invalid(
            "Recovery destination is occupied; no content was overwritten.",
        ));
    }
    std::fs::rename(path, target)?;
    Ok(())
}

pub(crate) fn rollback(conn: &Connection, root: &Path, library: &str, record: &Value) -> Result<()> {
    let [_, stage, destination, backup] = paths(root, library, record)?;
    let rows = records(
        conn,
        "SELECT kind,source FROM mods WHERE id=?",
        [text(record, "mod_id")],
    )?;
    let row = rows.first();
    if record["old_present"] == true {
        if !row.is_some_and(|row| {
            row["kind"] == "owned"
                && std::path::absolute(text(row, "source")).ok().as_ref() == Some(&destination)
        }) {
            return Err(Error::invalid(
                "Original owned metadata does not match the recovery journal; no payload was moved.",
            ));
        }
    } else if record["kind"] == "migrate" {
        if !row.is_some_and(|row| {
            row["kind"] == "external"
                && encoding::digest(&row["source"], true, false) == text(record, "origin")
        }) {
            return Err(Error::invalid(
                "Imported source identity does not match the migration journal; no source files were changed.",
            ));
        }
    } else if row.is_some() {
        return Err(Error::invalid(
            "Recovery would conflict with an existing mod identity; no payload was moved.",
        ));
    }
    if record["old_present"] == true {
        if backup.exists() {
            if destination.exists() {
                quarantine(root, &destination, record, "uncommitted-new")?;
            }
            std::fs::rename(backup, destination)?;
        } else if !destination.is_dir() {
            return Err(Error::invalid(
                "Original payload and backup are missing; transaction recovery requires manual review.",
            ));
        }
    } else if destination.exists() {
        quarantine(root, &destination, record, "uncommitted-new")?;
    }
    quarantine(root, &stage, record, "abandoned-stage")?;
    finish(root, library, record)
}

/// True when the operation had already committed; otherwise rolls the files back.
pub(crate) fn abort(library: &Library, record: &Value) -> Result<bool> {
    library.db(|db| {
        let committed = !records(
            db.conn(),
            "SELECT id FROM operations WHERE id=?",
            [text(record, "id")],
        )?
        .is_empty();
        if !committed {
            rollback(db.conn(), library.root(), library.id(), record)?;
        }
        Ok(committed)
    })
}

pub(crate) fn recover(conn: &Connection, root: &Path, library: &str) -> Result<Vec<String>> {
    let directory = root.join(".transactions");
    reject_links(&directory)?;
    let mut journals = std::fs::read_dir(directory)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    journals.sort();
    let mut messages = Vec::new();
    for journal in journals {
        reject_links(&journal)?;
        if journal.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        transaction_key(journal.file_stem().and_then(|v| v.to_str()).unwrap_or(""))?;
        let file = std::fs::File::open(&journal)?;
        if file.metadata()?.len() > 4096 {
            return Err(Error::invalid(
                "Oversized transaction journal; manual review is required.",
            ));
        }
        let mut contents = String::new();
        file.take(4097).read_to_string(&mut contents)?;
        let malformed = || {
            Error::invalid(
                "Malformed transaction journal; no payload was moved. Manual review is required.",
            )
        };
        let record = encoding::parse_json(&contents).map_err(|_| malformed())?;
        let [expected, stage, destination, backup] =
            paths(root, library, &record).map_err(|_| malformed())?;
        if expected != journal {
            return Err(Error::invalid(
                "Transaction journal identity mismatch; manual review is required.",
            ));
        }
        let committed = records(
            conn,
            "SELECT kind,mod_id FROM operations WHERE id=?",
            [text(&record, "id")],
        )?;
        if let Some(committed) = committed.first() {
            if committed["kind"] != record["kind"] || committed["mod_id"] != record["mod_id"] {
                return Err(Error::invalid(
                    "Transaction commit identity mismatch; manual review is required.",
                ));
            }
            let present = if record["kind"] == "uninstall" {
                backup.is_dir()
            } else {
                destination.is_dir()
            };
            if !present {
                return Err(Error::invalid(
                    "Committed transaction payload is missing; backups were preserved for manual review.",
                ));
            }
            quarantine(root, &stage, &record, "abandoned-stage")?;
            finish(root, library, &record)?;
            messages.push(format!(
                "Completed interrupted {} transaction {}.",
                text(&record, "kind"),
                text(&record, "id")
            ));
        } else {
            rollback(conn, root, library, &record)?;
            messages.push(format!("Rolled back interrupted {}; any new partial files were retained in recovery history.",text(&record,"kind")));
        }
    }
    Ok(messages)
}

pub(crate) fn snapshot(conn: &Connection, root: &Path, mod_id: &str) -> Result<Value> {
    transaction_key(mod_id)?;
    let rows = records(conn, "SELECT * FROM mods WHERE id=?", [mod_id])?;
    let Some(row) = rows.first().filter(|row| row["kind"] == "owned") else {
        return Err(Error::invalid(
            "This operation only supports manager-owned installed mods; imported sources are read-only.",
        ));
    };
    let destination = root.join("mods").join(mod_id);
    if std::path::absolute(text(row, "source"))? != destination {
        return Err(Error::invalid(
            "Owned mod path does not match its library identity; no files were changed.",
        ));
    }
    reject_links(&destination)?;
    if !destination.is_dir() {
        return Err(Error::invalid(
            "Owned mod folder is missing. Restore it or review recovery history first.",
        ));
    }
    let entries = records(
        conn,
        "SELECT * FROM entries WHERE mod_id=? ORDER BY profile_id",
        [mod_id],
    )?;
    let overlays: Vec<_> = crate::library::overlays(conn)?
        .into_iter()
        .filter(|v| v["overlay_id"] == mod_id)
        .collect();
    let mut result = json!({"mod":row,"entries":entries});
    if !overlays.is_empty() {
        result["overlays"] = json!(overlays);
    }
    Ok(result)
}

/// `{relative name: {size, sha256}}` of an owned folder; fails if it changes while hashing.
pub fn manifest(source: &Path, op: &Op) -> Result<Value> {
    let package = package::directory(source, op.cancel)?;
    let sizes = package.sizes();
    let total_bytes = sizes.values().sum::<u64>().max(1);
    let mut read_bytes = 0u64;
    let mut result = BTreeMap::new();
    for name in package.files().values() {
        op.check()?;
        package.source(name, false)?;
        let mut reader = std::fs::File::open(source.join(name))?;
        let mut checksum = Sha256::new();
        let mut buffer = vec![0u8; 1024 * 1024];
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            op.check()?;
            checksum.update(&buffer[..count]);
            read_bytes += count as u64;
            op.report(
                Some(read_bytes as f64 / total_bytes as f64),
                &format!("Hashing {name}"),
            );
        }
        package.source(name, true)?;
        result.insert(
            name.clone(),
            json!({"size":sizes[&fold(name)],"sha256":format!("{:x}",checksum.finalize())}),
        );
    }
    let latest = package::directory(source, op.cancel)?;
    if latest.signatures() != package.signatures() || latest.files() != package.files() {
        return Err(Error::invalid(
            "Owned files changed during review; review them again.",
        ));
    }
    Ok(json!(result))
}

fn totals(manifest: &Value) -> (u64, u64) {
    let files = manifest.as_object().expect("manifest is an object");
    (
        files.len() as u64,
        files.values().map(|v| v["size"].as_u64().unwrap_or(0)).sum(),
    )
}

/// The review of an owned mod and the snapshot its token covers.
pub(crate) fn review_with_snapshot(
    conn: &Connection,
    root: &Path,
    mod_id: &str,
    op: &Op,
) -> Result<(OwnedReview, Value)> {
    let snapshot = snapshot(conn, root, mod_id)?;
    let manifest = manifest(Path::new(text(&snapshot["mod"], "source")), op)?;
    let raw = text(&snapshot["mod"], "manifest");
    let baseline = encoding::parse_json(if raw.is_empty() { "{}" } else { raw })?;
    let mut changes = Vec::new();
    if baseline.as_object().is_none_or(|v| v.is_empty()) {
        changes.push("Baseline unavailable; all current files will be backed up.".to_string());
    } else {
        let folded = |value: &Value| -> BTreeMap<String, Value> {
            value
                .as_object()
                .expect("manifest is an object")
                .iter()
                .map(|(k, v)| (fold(k), v.clone()))
                .collect()
        };
        let actual = folded(&manifest);
        let original = folded(&baseline);
        for (name, value) in &actual {
            match original.get(name) {
                None => changes.push(format!("Added: {name}")),
                Some(old) if old != value => changes.push(format!("Modified: {name}")),
                _ => (),
            }
        }
        for name in original.keys().filter(|k| !actual.contains_key(*k)) {
            changes.push(format!("Removed: {name}"));
        }
    }
    changes.sort();
    let profiles = records(conn,"SELECT p.name FROM profiles p JOIN entries e ON e.profile_id=p.id WHERE e.mod_id=? ORDER BY p.id",[mod_id])?
        .into_iter()
        .map(|v| text(&v, "name").to_string())
        .collect();
    let (file_count, bytes) = totals(&manifest);
    let review = OwnedReview {
        mod_id: mod_id.into(),
        name: text(&snapshot["mod"], "name").into(),
        token: encoding::digest(&json!({"snapshot":snapshot,"files":manifest}), true, false),
        profiles,
        changed: changes,
        file_count,
        bytes,
    };
    Ok((review, snapshot))
}

fn verify(conn: &Connection, root: &Path, review: &OwnedReview, op: &Op) -> Result<Value> {
    let (current, snapshot) = review_with_snapshot(conn, root, &review.mod_id, op)?;
    if current.token != review.token {
        return Err(Error::invalid(
            "Owned files, metadata, or profile references changed after review. Review this operation again.",
        ));
    }
    Ok(snapshot)
}

pub fn history(conn: &Connection, root: &Path) -> Result<Vec<HistoryEntry>> {
    let current: BTreeSet<_> = records(conn, "SELECT id FROM mods WHERE kind='owned'", [])?
        .into_iter()
        .map(|v| text(&v, "id").to_string())
        .collect();
    let mut result = Vec::new();
    for row in records(
        conn,
        "SELECT * FROM operations ORDER BY created DESC, rowid DESC",
        [],
    )? {
        let backup = root
            .join(".history")
            .join(transaction_key(text(&row, "id"))?)
            .join("payload");
        reject_links(&backup)?;
        let snapshot = encoding::parse_json(text(&row, "snapshot"))?;
        if backup.is_dir() && snapshot["mod"].is_object() {
            result.push(HistoryEntry {
                id: text(&row, "id").into(),
                kind: text(&row, "kind").into(),
                name: text(&snapshot["mod"], "name").into(),
                mod_id: text(&row, "mod_id").into(),
                path: backup.to_string_lossy().into_owned(),
                current: current.contains(text(&row, "mod_id")),
            });
        }
    }
    Ok(result)
}

fn operation(conn: &Connection, id: &str) -> Result<(Value, Value)> {
    transaction_key(id)?;
    let row = records(conn, "SELECT * FROM operations WHERE id=?", [id])?
        .into_iter()
        .next()
        .ok_or_else(|| Error::invalid("Recovery entry no longer exists."))?;
    let snapshot = encoding::parse_json(text(&row, "snapshot"))?;
    Ok((row, snapshot))
}

fn mod_exists(conn: &Connection, id: &str) -> Result<bool> {
    Ok(!records(conn, "SELECT id FROM mods WHERE id=?", [id])?.is_empty())
}

pub(crate) fn review_restore(
    conn: &Connection,
    root: &Path,
    operation_id: &str,
    op: &Op,
) -> Result<(RestoreEntry, Option<OwnedReview>)> {
    let (operation, snapshot) = operation(conn, operation_id)?;
    if !snapshot["mod"].is_object() {
        return Err(Error::invalid("This entry has no restorable payload."));
    }
    let backup = root.join(".history").join(operation_id).join("payload");
    reject_links(&backup)?;
    let manifest = manifest(&backup, op)?;
    let review = if mod_exists(conn, text(&operation, "mod_id"))? {
        Some(review_with_snapshot(conn, root, text(&operation, "mod_id"), op)?.0)
    } else {
        None
    };
    let (file_count, bytes) = totals(&manifest);
    let entry = RestoreEntry {
        id: operation_id.into(),
        name: text(&snapshot["mod"], "name").into(),
        kind: text(&operation, "kind").into(),
        mod_id: text(&operation, "mod_id").into(),
        path: backup.to_string_lossy().into_owned(),
        backup_token: encoding::digest(&manifest, true, false),
        file_count,
        bytes,
    };
    Ok((entry, review))
}

/// What a restore installs: the reviewed backup, the saved mod record and its references.
struct RestorePlan {
    backup: PathBuf,
    name: String,
    plan: BTreeMap<String, String>,
    nexus: NexusOrigin,
    restored: Value,
    directories: Vec<String>,
}

fn restore_plan(
    conn: &Connection,
    root: &Path,
    operation_id: &str,
    review: Option<&OwnedReview>,
    backup_token: Option<&str>,
    op: &Op,
) -> Result<RestorePlan> {
    let (operation, mut snapshot) = operation(conn, operation_id)?;
    if snapshot["mod"]["kind"] != "owned" {
        return Err(Error::invalid("This transaction has no restorable owned payload."));
    }
    let columns: BTreeSet<_> = MOD_COLUMNS.into_iter().collect();
    let keys = |snapshot: &Value| -> BTreeSet<String> {
        snapshot["mod"]
            .as_object()
            .expect("mod record is an object")
            .keys()
            .cloned()
            .collect()
    };
    let current_keys = keys(&snapshot);
    if current_keys.len() == columns.len() - 1
        && !current_keys.contains("categories_json")
        && current_keys.iter().all(|k| columns.contains(k.as_str()))
    {
        snapshot["mod"]["categories_json"] = json!("");
    }
    if keys(&snapshot).iter().map(String::as_str).collect::<BTreeSet<_>>() != columns
        || transaction_key(text(&snapshot["mod"], "id"))? != text(&operation, "mod_id")
    {
        return Err(Error::invalid(
            "Recovery metadata identity is invalid; no payload was changed.",
        ));
    }
    let current = mod_exists(conn, text(&operation, "mod_id"))?;
    if current && review.is_none_or(|r| r.mod_id != text(&operation, "mod_id")) {
        return Err(Error::invalid(
            "Review the current owned mod before restoring an older version over it.",
        ));
    }
    if !current && review.is_some() {
        return Err(Error::invalid(
            "The reviewed mod was removed; review restoration again.",
        ));
    }
    let backup = root.join(".history").join(operation_id).join("payload");
    reject_links(&backup)?;
    if let Some(token) = backup_token
        && encoding::digest(&manifest(&backup, op)?, true, false) != token
    {
        return Err(Error::invalid(
            "Recovery backup changed after review. Review restoration again.",
        ));
    }
    let origin = &snapshot["mod"];
    let nexus = NexusOrigin {
        version: text(origin, "version").into(),
        game: text(origin, "nexus_game").into(),
        mod_id: origin["nexus_mod_id"].as_i64().unwrap_or(0),
        file_id: origin["nexus_file_id"].as_i64().unwrap_or(0),
    };
    let inventory = package::directory(&backup, op.cancel)?;
    let plan = inventory
        .files()
        .into_values()
        .map(|name| (name.clone(), name))
        .collect();
    let mut directories: Vec<String> = inventory.directories.iter().cloned().collect();
    directories.sort_by_key(|v| (v.matches('/').count(), v.clone()));
    Ok(RestorePlan {
        name: text(origin, "name").into(),
        backup,
        plan,
        nexus,
        restored: snapshot,
        directories,
    })
}

impl OwnedTransactions<'_> {
    fn root(&self) -> &Path {
        self.library.root()
    }

    /// Exclusive (or shared) lease on `<root>/.library.lock`.
    pub fn lock(&self, shared: bool) -> Result<FileLease> {
        self.library.lock(shared)
    }

    pub(crate) fn recover_locked(&self) -> Result<Vec<RecoveryEntry>> {
        Ok(self
            .library
            .db(|db| recover(db.conn(), self.root(), self.library.id()))?
            .into_iter()
            .map(RecoveryEntry::Message)
            .collect())
    }

    pub fn recover(&self) -> Result<Vec<RecoveryEntry>> {
        let _lease = self.lock(false)?;
        self.recover_locked()
    }

    pub fn review(&self, mod_id: &str, op: &Op) -> Result<OwnedReview> {
        let _lease = self.lock(false)?;
        self.recover_locked()?;
        self.library
            .db(|db| Ok(review_with_snapshot(db.conn(), self.root(), mod_id, op)?.0))
    }

    pub fn history(&self) -> Result<Vec<HistoryEntry>> {
        self.library
            .db(|db| history(db.conn(), self.root()))
    }

    pub fn review_restore(
        &self,
        operation: &str,
        op: &Op,
    ) -> Result<(RestoreEntry, Option<OwnedReview>)> {
        let _lease = self.lock(false)?;
        self.recover_locked()?;
        self.library
            .db(|db| review_restore(db.conn(), self.root(), operation, op))
    }

    pub fn install(
        &self,
        package: Option<&Package>,
        plan: &BTreeMap<String, String>,
        opts: &OwnedInstall<'_>,
        op: &Op,
    ) -> Result<String> {
        let _lease = self.lock(false)?;
        self.install_locked(package, plan, opts, op)
    }

    /// Installs a new empty owned mod after `after` (or at the end).
    pub fn empty_mod(
        &self,
        profile: &str,
        name: &str,
        after: &str,
        op: &Op,
    ) -> Result<String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 200 || name.chars().any(|c| c < ' ') {
            return Err(Error::invalid(
                "Give the mod a short name without control characters.",
            ));
        }
        self.library.runtime_write_guard()?;
        let _lease = self.lock(false)?;
        let mut options = OwnedInstall::new(name, profile);
        options.empty_mod = true;
        options.after = after.into();
        self.install_locked(None, &BTreeMap::new(), &options, op)
    }

    pub(crate) fn install_locked(
        &self,
        package: Option<&Package>,
        plan: &BTreeMap<String, String>,
        opts: &OwnedInstall<'_>,
        op: &Op,
    ) -> Result<String> {
        let library = self.library;
        let name = opts.name.trim();
        let review = opts.review.as_ref();
        let restored = opts.restored.as_ref();
        if name.is_empty() || (plan.is_empty() && restored.is_none() && !opts.empty_mod) {
            return Err(Error::invalid("Install needs a name and at least one file."));
        }
        package::validate_destinations(&plan.keys().cloned().collect::<Vec<_>>())?;
        let mod_id = if let Some(review) = review {
            transaction_key(&review.mod_id)?
        } else if let Some(restored) = restored {
            transaction_key(text(&restored["mod"], "id"))?
        } else {
            uuid::Uuid::new_v4().simple().to_string()
        };
        let kind = if restored.is_some() {
            "restore"
        } else if review.is_some() {
            "reinstall"
        } else {
            "install"
        };
        let (root, library_id) = (library.root(), library.id());
        self.recover_locked()?;
        let destination = root.join("mods").join(&mod_id);
        reject_links(&destination)?;
        if review.is_none() && destination.exists() {
            return Err(Error::invalid(
                "Owned destination is occupied; no content was overwritten.",
            ));
        }
        if review.is_some() {
            library.db(|db| snapshot(db.conn(), root, &mod_id).map(drop))?;
        }
        let record = begin(root, library_id, kind, &mod_id, review.is_some(), None)?;
        op.hit("transactions.journal")?;
        let [_, stage, destination, backup] = paths(root, library_id, &record)?;
        let mut committed = false;
        let result = (|| -> Result<String> {
            std::fs::create_dir(&stage)?;
            let sources = plan
                .iter()
                .map(|(target, source)| {
                    package
                        .map(|package| CopySource {
                            target,
                            package,
                            source,
                        })
                        .ok_or_else(|| Error::invalid("Install needs a package."))
                })
                .collect::<Result<Vec<_>>>()?;
            let copied = payload::copy_plan(&sources, &stage, op, false)?;
            let contents = serde_json::to_value(&copied)
                .map_err(|e| Error::invalid(format!("Invalid install manifest: {e}")))?;
            let mut directories: Vec<&str> =
                opts.restore_directories.iter().map(String::as_str).collect();
            directories.sort_by_key(|v| (v.matches('/').count(), *v));
            for directory in directories {
                op.check()?;
                let path = stage.join(relative_path(directory, false)?);
                reject_links(&path)?;
                std::fs::create_dir_all(path)?;
            }
            if let Some(token) = &opts.expected_manifest_token
                && encoding::digest(&contents, true, false) != *token
            {
                return Err(Error::invalid(
                    "Recovery backup changed while copying; review restoration again.",
                ));
            }
            op.hit("transactions.prepared")?;
            op.check()?;
            let origin = opts.nexus.clone().unwrap_or_default();
            library.db(|db| {
                db.immediate(|tx| {
                    if let Some(validate) = opts.validate_before_commit {
                        validate()?;
                    }
                    let old = if let Some(review) = review {
                        verify(tx, root, review, op)?
                    } else {
                        json!({"mod":null,"entries":[]})
                    };
                    let profile = opts.profile_id.as_str();
                    if restored.is_none()
                        && review.is_none()
                        && records(tx, "SELECT id FROM profiles WHERE id=?", [profile])?
                            .is_empty()
                    {
                        return Err(Error::invalid(
                            "Choose an existing target profile before installing.",
                        ));
                    }
                    if review.is_none()
                        && records(tx, "SELECT name FROM mods WHERE kind='owned'", [])?
                            .iter()
                            .any(|row| fold(text(row, "name")) == fold(name))
                    {
                        return Err(Error::invalid(
                            "An installed mod already has this name. Review a reinstall instead; replacement is not automatic.",
                        ));
                    }
                    if restored.is_some() && review.is_none() && mod_exists(tx, &mod_id)? {
                        return Err(Error::invalid(
                            "This mod already exists; restoration cannot overwrite it without review.",
                        ));
                    }
                    op.check()?;
                    if let Some(review) = review {
                        std::fs::create_dir(backup.parent().expect("backup has a parent"))?;
                        std::fs::rename(&destination, &backup)?;
                        op.hit("transactions.old-moved")?;
                        if encoding::digest(
                            &json!({"snapshot":old,"files":manifest(&backup, op)?}),
                            true,
                            false,
                        ) != review.token
                        {
                            return Err(Error::invalid(
                                "Owned content changed during replacement; the original content will be restored.",
                            ));
                        }
                    }
                    std::fs::rename(&stage, &destination)?;
                    op.hit("transactions.placed")?;
                    if review.is_some() {
                        tx.execute("UPDATE mods SET manifest=?,version=?,nexus_game=?,nexus_mod_id=?,nexus_file_id=? WHERE id=?",params![contents.to_string(),origin.version,origin.game,origin.mod_id,origin.file_id,mod_id])?;
                    } else if let Some(restored) = restored {
                        let mut mod_record = restored["mod"].clone();
                        mod_record["source"] = json!(destination.to_string_lossy());
                        mod_record["manifest"] = json!(contents.to_string());
                        insert_restored(tx, &mod_record)?;
                        restore_entries(tx, &restored["entries"], &mod_id)?;
                        restore_links(tx, restored)?;
                    } else {
                        let priority: i64 = tx.query_row(
                            "SELECT COALESCE(MAX(priority),-1)+1 FROM entries WHERE profile_id=?",
                            [profile],
                            |r| r.get(0),
                        )?;
                        tx.execute("INSERT INTO mods(id,name,source,kind,version,nexus_game,nexus_mod_id,nexus_file_id,manifest) VALUES (?,?,?,'owned',?,?,?,?,?)",params![mod_id,name,destination.to_string_lossy(),origin.version,origin.game,origin.mod_id,origin.file_id,contents.to_string()])?;
                        tx.execute(
                            "INSERT INTO entries VALUES (?,?,?,?, '')",
                            params![profile, mod_id, priority, opts.enabled],
                        )?;
                    }
                    if let Some(attach) = opts.attach_metadata {
                        attach(tx, &mod_id)?;
                    }
                    if opts.empty_mod {
                        if !opts.after.is_empty() {
                            place_after(tx, &opts.profile_id, &mod_id, &opts.after)?;
                        }
                        library.runtime_write_guard()?;
                    }
                    record_operation(tx, &record, &old)?;
                    op.hit("transactions.before-commit")?;
                    op.check()
                })
            })?;
            committed = true;
            op.hit("transactions.committed")?;
            finish(root, library_id, &record)?;
            Ok(mod_id.clone())
        })();
        if let Err(error) = result {
            if committed || abort(library, &record)? {
                return Err(Error::Committed(CommittedRecord {
                    mod_id: text(&record, "mod_id").into(),
                    kind: text(&record, "kind").into(),
                }));
            }
            return Err(error);
        }
        result
    }

    pub fn uninstall(&self, review: &OwnedReview, op: &Op) -> Result<String> {
        let _lease = self.lock(false)?;
        let library = self.library;
        let (root, library_id) = (library.root(), library.id());
        self.recover_locked()?;
        library.db(|db| snapshot(db.conn(), root, &review.mod_id).map(drop))?;
        let record = begin(root, library_id, "uninstall", &review.mod_id, true, None)?;
        op.hit("transactions.journal")?;
        let [_, _, destination, backup] = paths(root, library_id, &record)?;
        let mut committed = false;
        let result = (|| -> Result<String> {
            library.db(|db| {
                db.immediate(|tx| {
                    let snapshot = verify(tx, root, review, op)?;
                    op.check()?;
                    std::fs::create_dir(backup.parent().expect("backup has a parent"))?;
                    std::fs::rename(&destination, &backup)?;
                    op.hit("transactions.old-moved")?;
                    if encoding::digest(
                        &json!({"snapshot":snapshot,"files":manifest(&backup, op)?}),
                        true,
                        false,
                    ) != review.token
                    {
                        return Err(Error::invalid(
                            "Owned content changed during uninstall; the original content will be restored.",
                        ));
                    }
                    tx.execute("DELETE FROM entries WHERE mod_id=?", [&review.mod_id])?;
                    tx.execute("DELETE FROM mods WHERE id=?", [&review.mod_id])?;
                    record_operation(tx, &record, &snapshot)?;
                    op.hit("transactions.before-commit")?;
                    op.check()
                })
            })?;
            committed = true;
            op.hit("transactions.committed")?;
            finish(root, library_id, &record)?;
            Ok(text(&record, "id").into())
        })();
        if let Err(error) = result {
            if committed || abort(library, &record)? {
                return Err(Error::Committed(CommittedRecord {
                    mod_id: text(&record, "mod_id").into(),
                    kind: text(&record, "kind").into(),
                }));
            }
            return Err(error);
        }
        result
    }

    /// Restores a recovery entry; returns the restored mod id.
    pub fn restore(
        &self,
        operation: &str,
        review: Option<&OwnedReview>,
        backup_token: Option<&str>,
        op: &Op,
    ) -> Result<String> {
        let plan = self.library.db(|db| {
            restore_plan(db.conn(), self.root(), operation, review, backup_token, op)
        })?;
        let package = Package::open(&plan.backup, op.cancel, &package::OWNED_LIMITS, false)?;
        let mut options = OwnedInstall::new(&plan.name, "");
        options.nexus = Some(plan.nexus);
        options.review = review.cloned();
        options.restored = Some(plan.restored);
        options.expected_manifest_token = backup_token.map(str::to_owned);
        options.restore_directories = plan.directories;
        self.install(Some(&package), &plan.plan, &options, op)
    }
}

fn place_after(
    conn: &Connection,
    profile: &str,
    mod_id: &str,
    after: &str,
) -> Result<()> {
    let mut rows = organization::entries(conn, profile)?;
    rows.retain(|row| text(row, "mod_id") != mod_id);
    let position = rows
        .iter()
        .position(|row| text(row, "mod_id") == after)
        .ok_or_else(|| {
            Error::invalid("The insertion mod is no longer in this profile. Refresh and try again.")
        })?;
    let group = text(&rows[position], "group_name").to_string();
    rows.insert(position + 1, json!({"mod_id":mod_id}));
    for (priority, row) in rows.iter().enumerate() {
        conn.execute(
            "UPDATE entries SET priority=? WHERE profile_id=? AND mod_id=?",
            params![priority as i64, profile, text(row, "mod_id")],
        )?;
    }
    conn.execute(
        "UPDATE entries SET group_name=? WHERE profile_id=? AND mod_id=?",
        params![group, profile, mod_id],
    )?;
    Ok(())
}
