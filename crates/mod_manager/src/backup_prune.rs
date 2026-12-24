//! Reviewed deletion of one retained save or overwrite backup bundle, journaled in `.backup-prune`
//! with a `backup_prunes` commit marker so an interruption restores or finishes it on reopen.

use crate::db::records;
use crate::error::{CommittedRecord, Error, Result};
use crate::fs::reject_links;
use crate::history_prune::{
    LIMIT, check_manifest, purge_at, remove_empty, rename_exclusive, snapshot, totals, write,
};
use crate::keys::transaction_key;
use crate::library_runtime::{Library, RecoveryEntry};
use crate::op::Op;
use crate::profile_state::read_text;
use crate::saves::{Identity, identity};
use crate::text::field as text;
use crate::{encoding, overwrite, save_backups};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub kind: String,
    pub profile_id: String,
    pub backup_id: String,
    pub name: String,
    pub token: String,
    pub files: u64,
    pub bytes: u64,
}

fn source(library: &Library, kind: &str, profile: &str, id: &str) -> Result<PathBuf> {
    if !["save", "overwrite"].contains(&kind) {
        return Err(Error::invalid("Choose an owned save or overwrite backup."));
    }
    let path = library
        .root()
        .join(if kind == "save" {
            ".save-history"
        } else {
            ".overwrite-history"
        })
        .join(transaction_key(profile)?)
        .join(transaction_key(id)?);
    reject_links(&path)?;
    Ok(path)
}

/// `[original bundle, trash bundle, receipt]` of a receipt record.
fn paths(library: &Library, record: &Value) -> Result<[PathBuf; 3]> {
    let id = transaction_key(text(record, "id"))?;
    let source = source(
        library,
        text(record, "kind"),
        text(record, "profile"),
        text(record, "backup"),
    )?;
    let base = library.root().join(".backup-prune");
    let trash = base.join(&id).join("bundle");
    let receipt = base.join(format!("{id}.json"));
    reject_links(&trash)?;
    reject_links(&receipt)?;
    Ok([source, trash, receipt])
}

struct Reviewed {
    review: Review,
    files: Value,
    directories: Vec<String>,
    identity: Identity,
}

fn review_inner(
    library: &Library,
    kind: &str,
    profile: &str,
    id: &str,
    op: &Op,
) -> Result<Reviewed> {
    let source = source(library, kind, profile, id)?;
    if !source.is_dir() {
        return Err(Error::invalid("This retained backup no longer exists."));
    }
    let before = identity(&source)?;
    let backup = (kind == "save")
        .then(|| save_backups::read(library, profile, id))
        .transpose()?;
    let name = if let Some(backup) = &backup {
        backup.names[0].clone()
    } else {
        let receipt = overwrite::history(library, profile)?
            .into_iter()
            .find(|v| v.id == id)
            .ok_or_else(|| {
                Error::invalid("Choose a completed or restored owned overwrite backup.")
            })?;
        let payload = overwrite::paths(library, &receipt)?[1].clone();
        let complete = receipt.state == "complete";
        if complete {
            overwrite::verify(&payload, &receipt.token, op)?;
        } else if payload.exists() {
            return Err(Error::invalid(
                "A restored overwrite receipt has unexpected retained payload; preserve it for review.",
            ));
        }
        let allowed: BTreeSet<String> = if complete {
            ["receipt.json".to_string(), "payload".into()].into()
        } else {
            ["receipt.json".to_string()].into()
        };
        let present = std::fs::read_dir(&source)?
            .map(|v| v.map(|v| v.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<BTreeSet<_>>>()?;
        if present != allowed {
            return Err(Error::invalid(
                "Overwrite backup has unexpected bundle members; preserve them for review.",
            ));
        }
        format!("Overwrite {}", receipt.created)
    };
    let (files, directories) = snapshot(&source, op)?;
    if let Some(backup) = backup {
        if backup.names.len() != backup.sizes.len() || backup.names.len() != backup.checksums.len()
        {
            return Err(Error::invalid("Invalid owned save receipt."));
        }
        for (index, name) in backup.names.iter().enumerate() {
            if files[name] != json!({"size":backup.sizes[index],"sha256":backup.checksums[index]}) {
                return Err(Error::invalid(
                    "Save backup bytes no longer match its owned receipt.",
                ));
            }
        }
        if save_backups::read(library, profile, id)? != backup {
            return Err(Error::invalid(
                "Save backup receipt changed while reviewing deletion.",
            ));
        }
    }
    reject_links(&source)?;
    let after = identity(&source)?;
    if before != after {
        return Err(Error::invalid(
            "Retained backup identity changed while reviewing it.",
        ));
    }
    let token = encoding::digest(
        &json!([library.id(), kind, profile, id, files, directories, [before.0, before.1]]),
        true,
        false,
    );
    let (count, bytes) = totals(&files);
    Ok(Reviewed {
        review: Review {
            kind: kind.into(),
            profile_id: profile.into(),
            backup_id: id.into(),
            name,
            token,
            files: count,
            bytes,
        },
        files,
        directories,
        identity: before,
    })
}

fn record(library: &Library, path: &Path) -> Result<Value> {
    let result = (|| -> Result<Value> {
        let value = encoding::parse_json(&read_text(path, LIMIT as u64)?)?;
        let fields: BTreeSet<_> = value
            .as_object()
            .ok_or_else(|| Error::invalid("structure"))?
            .keys()
            .map(String::as_str)
            .collect();
        if fields
            != BTreeSet::from([
                "version",
                "library",
                "id",
                "kind",
                "profile",
                "backup",
                "manifest",
                "directories",
                "identity",
                "token",
            ])
            || value["version"] != 1
            || text(&value, "library") != library.id()
            || paths(library, &value)?[2] != path
        {
            return Err(Error::invalid("identity or structure"));
        }
        value["identity"]
            .as_array()
            .filter(|v| v.len() == 2 && v.iter().all(|n| n.as_u64().is_some()))
            .ok_or_else(|| Error::invalid("identity"))?;
        check_manifest(&value["manifest"], &value["directories"])?;
        if encoding::digest(
            &json!([
                value["library"],
                value["kind"],
                value["profile"],
                value["backup"],
                value["manifest"],
                value["directories"],
                value["identity"]
            ]),
            true,
            false,
        ) != text(&value, "token")
        {
            return Err(Error::invalid("receipt digest"));
        }
        Ok(value)
    })();
    result.map_err(|_| {
        Error::invalid("Invalid retained-backup deletion receipt; preserve it for manual review.")
    })
}

fn rollback(library: &Library, record: &Value) -> Result<()> {
    let [source, trash, receipt] = paths(library, record)?;
    if trash.exists() {
        if source.exists() || !trash.is_dir() {
            return Err(Error::invalid(
                "Backup deletion rollback has conflicting locations; both were preserved.",
            ));
        }
        std::fs::create_dir_all(source.parent().unwrap())?;
        rename_exclusive(&trash, &source)?;
    } else if !source.is_dir() {
        return Err(Error::invalid(
            "Backup deletion rollback has no intact bundle; preserve the receipt.",
        ));
    }
    std::fs::remove_file(receipt)?;
    remove_empty(trash.parent().unwrap())
}

fn purge(library: &Library, record: &Value, op: &Op) -> Result<()> {
    let locations = paths(library, record)?;
    if locations[0].exists() {
        return Err(Error::invalid(
            "Committed backup deletion has an unexpected original bundle; preserve both locations.",
        ));
    }
    if locations[1].exists() {
        let (device, index) = identity(&locations[1])?;
        if json!([device, index]) != record["identity"] {
            return Err(Error::invalid(
                "Pending backup cleanup bundle identity changed; preserve it for review.",
            ));
        }
    }
    purge_at(record, op, "backup_prune", locations)?;
    op.hit("backup_prune.receipt-removed")?;
    library.db(|db| {
        db.conn().execute(
            "DELETE FROM backup_prunes WHERE id=? AND token=?",
            [text(record, "id"), text(record, "token")],
        )?;
        Ok(())
    })
}

fn recover_locked(library: &Library, op: &Op) -> Result<Vec<String>> {
    let base = library.root().join(".backup-prune");
    reject_links(&base)?;
    if !base.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries = std::fs::read_dir(&base)?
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
                "Retained-backup cleanup exceeds its 100-receipt recovery limit.",
            ));
        }
        let record = record(library, &path)?;
        let marker = library.db(|db| {
            Ok(records(
                db.conn(),
                "SELECT token FROM backup_prunes WHERE id=?",
                [text(&record, "id")],
            )?
            .into_iter()
            .next())
        })?;
        if let Some(marker) = marker {
            if marker["token"] != record["token"] {
                return Err(Error::invalid(
                    "Backup deletion commit marker differs from its receipt; preserve it for review.",
                ));
            }
            purge(library, &record, op)?;
            messages.push("Finished a committed retained-backup deletion.".into());
        } else {
            rollback(library, &record)?;
            messages.push("Restored an uncommitted retained-backup deletion.".into());
        }
    }
    library.db(|db| {
        for marker in records(db.conn(), "SELECT id FROM backup_prunes", [])? {
            let id = transaction_key(text(&marker, "id"))?;
            if !base.join(format!("{id}.json")).exists() && !base.join(&id).exists() {
                db.conn()
                    .execute("DELETE FROM backup_prunes WHERE id=?", [id])?;
            }
        }
        Ok(())
    })?;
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

pub fn review(library: &Library, kind: &str, profile: &str, id: &str, op: &Op) -> Result<Review> {
    library.runtime_write_guard()?;
    let _lease = library.lock(false)?;
    recover_locked(library, op)?;
    Ok(review_inner(
        library,
        kind,
        &transaction_key(profile)?,
        &transaction_key(id)?,
        op,
    )?
    .review)
}

/// Deletes the reviewed backup bundle; returns its backup id.
pub fn remove(library: &Library, plan: &Review, op: &Op) -> Result<String> {
    library.runtime_write_guard()?;
    let _lease = library.lock(false)?;
    recover_locked(library, op)?;
    let current = review_inner(library, &plan.kind, &plan.profile_id, &plan.backup_id, op)?;
    if current.review != *plan {
        return Err(Error::invalid(
            "Retained backup changed after deletion review. Review it again.",
        ));
    }
    let record = json!({
        "version": 1,
        "library": library.id(),
        "id": uuid::Uuid::new_v4().simple().to_string(),
        "kind": plan.kind,
        "profile": plan.profile_id,
        "backup": plan.backup_id,
        "manifest": current.files,
        "directories": current.directories,
        "identity": [current.identity.0, current.identity.1],
        "token": plan.token,
    });
    let [source, trash, receipt] = paths(library, &record)?;
    let did_commit = Cell::new(false);
    library.db(|db| {
        let conn = db.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            op.check()?;
            write(&receipt, &record, LIMIT)?;
            op.hit("backup_prune.receipt")?;
            op.check()?;
            std::fs::create_dir(trash.parent().unwrap())?;
            rename_exclusive(&source, &trash)?;
            op.hit("backup_prune.moved")?;
            op.check()?;
            let (files, directories) = snapshot(&trash, op)?;
            if files != record["manifest"] || json!(directories) != record["directories"] {
                return Err(Error::invalid(
                    "Retained backup changed while staging deletion. Its complete bundle was preserved.",
                ));
            }
            conn.execute(
                "INSERT INTO backup_prunes(id,token) VALUES (?,?)",
                [text(&record, "id"), text(&record, "token")],
            )?;
            op.hit("backup_prune.metadata")?;
            op.check()?;
            library.runtime_write_guard()?;
            conn.execute_batch("COMMIT")?;
            did_commit.set(true);
            op.hit("backup_prune.committed")?;
            purge(library, &record, op)
        })();
        let Err(original) = result else {
            return Ok(());
        };
        if !conn.is_autocommit() {
            conn.execute_batch("ROLLBACK")?;
        }
        let committed = library.db(|check| {
            Ok(!records(
                check.conn(),
                "SELECT token FROM backup_prunes WHERE id=?",
                [text(&record, "id")],
            )?
            .is_empty())
        })?;
        if did_commit.get() || committed {
            return Err(Error::Committed(CommittedRecord {
                mod_id: String::new(),
                kind: "backup-prune".into(),
            }));
        }
        if receipt.exists() {
            rollback(library, &record)?;
        }
        Err(original)
    })?;
    Ok(plan.backup_id.clone())
}
