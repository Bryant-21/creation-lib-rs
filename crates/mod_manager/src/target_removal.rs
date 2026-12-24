//! Reversible metadata-only target removal; all owned and external files remain retained.

use crate::db::records;
use crate::encoding;
use crate::error::{Error, Result};
use crate::f4se_root_setup;
use crate::fs::reject_links;
use crate::keys::transaction_key;
use crate::library_runtime::Library;
use crate::op::Op;
use crate::target_settings::{Target, targets};
use crate::text::{field as text, fold};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalReview {
    pub library_id: String,
    pub target_id: String,
    pub name: String,
    pub retained_root: String,
    pub expected: String,
    #[serde(default)]
    pub restore: bool,
    #[serde(default)]
    pub root_history: String,
}

fn removed_in(connection: &Connection) -> Result<Vec<Target>> {
    if records(
        connection,
        "SELECT 1 FROM sqlite_master WHERE name='removed_launch_targets'",
        [],
    )?
    .is_empty()
    {
        return Ok(Vec::new());
    }
    let mut values = Vec::new();
    for row in records(
        connection,
        "SELECT id,record FROM removed_launch_targets ORDER BY name COLLATE NOCASE,id LIMIT 257",
        [],
    )? {
        let mut value = encoding::parse_json(text(&row, "record"))?;
        if transaction_key(text(&value, "id"))? != text(&row, "id")
            || text(&value, "name").chars().count() > 200
            || !value["defaults"].is_object()
        {
            return Err(Error::invalid("Removed target metadata is invalid."));
        }
        if value.get("f4se").is_none() {
            value["f4se"] = json!({});
        }
        values.push(
            serde_json::from_value(value)
                .map_err(|_| Error::invalid("Removed target metadata is invalid."))?,
        );
    }
    if values.len() > 256 {
        return Err(Error::invalid(
            "Retained target metadata exceeds its 256-target limit.",
        ));
    }
    Ok(values)
}

/// Targets whose metadata was removed and can be restored.
pub fn removed(library: &Library) -> Result<Vec<Target>> {
    library.db(|db| removed_in(db.conn()))
}

fn state(connection: &Connection, id: &str, restore: bool) -> Result<(Target, String)> {
    let active = targets(connection)?;
    let retired = removed_in(connection)?;
    let target = (if restore { &retired } else { &active })
        .iter()
        .find(|v| v.id == id)
        .cloned()
        .ok_or_else(|| Error::invalid("This active/removed target changed; review it again."))?;
    let mut overlays = json!({});
    for (table, fields) in [
        (
            "launch_target_profiles",
            &["target_id", "profile_id", "files"][..],
        ),
        ("launch_target_options", &["target_id", "arguments"]),
        (
            "launch_target_mod_sources",
            &["target_id", "mod_id", "record"],
        ),
        ("launch_target_preferences", &["target_id", "record"]),
    ] {
        if !records(
            connection,
            "SELECT 1 FROM sqlite_master WHERE name=?",
            [table],
        )?
        .is_empty()
        {
            let rows = records(
                connection,
                &format!("SELECT * FROM {table} WHERE target_id=?"),
                [id],
            )?;
            let mut rows: Vec<Vec<String>> = rows
                .iter()
                .map(|row| fields.iter().map(|k| text(row, k).into()).collect())
                .collect();
            rows.sort();
            overlays[table] = json!(rows);
        }
    }
    let signature = encoding::digest(&json!([active, retired, overlays]), false, false);
    Ok((target, signature))
}

fn history_digest(library: &Library, id: &str) -> Result<String> {
    let root = library
        .root()
        .join(".launch-targets")
        .join(transaction_key(id)?)
        .join("f4se-root-history");
    reject_links(&root)?;
    let mut values = Vec::new();
    if root.is_dir() {
        for (index, folder) in std::fs::read_dir(root)?.enumerate() {
            if index >= 64 {
                return Err(Error::invalid("Retained root history exceeds its limit."));
            }
            let folder = folder?;
            let receipt = folder.path().join("receipt.json");
            reject_links(&receipt)?;
            if !receipt.is_file() || std::fs::metadata(&receipt)?.len() > 128 * 1024 {
                return Err(Error::invalid("Retained root receipt changed or is invalid."));
            }
            values.push((
                folder.file_name().to_string_lossy().into_owned(),
                format!("{:x}", Sha256::digest(std::fs::read(receipt)?)),
            ));
        }
    }
    values.sort();
    Ok(encoding::digest(&json!(values), false, false))
}

fn root_lock(target: &Target) -> Result<()> {
    let lock = PathBuf::from(&target.game_root).join(f4se_root_setup::LOCK);
    reject_links(&lock)?;
    if lock.exists() {
        return Err(Error::invalid(
            "Resolve pending game-root ownership before removing/restoring target metadata.",
        ));
    }
    Ok(())
}

fn guard(connection: &Connection, library: &Library, target: &Target, restore: bool) -> Result<()> {
    root_lock(target)?;
    if restore {
        let stored = records(
            connection,
            "SELECT root_history FROM removed_launch_targets WHERE id=?",
            [&target.id],
        )?;
        let current = history_digest(library, &target.id)?;
        if stored.first().is_none_or(|v| v["root_history"] != current) {
            return Err(Error::invalid(
                "Retained root history changed after target removal; preserve it for review.",
            ));
        }
    } else {
        let message = "Restore/recover this target's managed game-root setup before removing its metadata.";
        if target.root_setup() {
            return Err(Error::invalid(message));
        }
        for receipt in f4se_root_setup::history(library, &target.id)? {
            if !matches!(receipt.state.as_str(), "restored" | "rolled-back") {
                return Err(Error::invalid(message));
            }
        }
    }
    Ok(())
}

pub fn review(library: &Library, id: &str, restore: bool, op: &Op) -> Result<RemovalReview> {
    let (target, expected) = library.db(|db| state(db.conn(), id, restore))?;
    library.db(|db| guard(db.conn(), library, &target, restore))?;
    op.check()?;
    Ok(RemovalReview {
        library_id: library.id().into(),
        target_id: id.into(),
        name: target.name,
        retained_root: library
            .root()
            .join(".launch-targets")
            .join(id)
            .to_string_lossy()
            .into_owned(),
        expected,
        restore,
        root_history: history_digest(library, id)?,
    })
}

/// Moves the target's metadata to or from the retained table; returns its id.
pub fn apply(library: &Library, plan: &RemovalReview, op: &Op) -> Result<String> {
    if plan.library_id != library.id() {
        return Err(Error::invalid(
            "Library changed after target removal/restore review.",
        ));
    }
    library.runtime_write_guard()?;
    library.db(|db| {
        db.immediate(|tx| {
            let id = plan.target_id.as_str();
            let (target, signature) = state(tx, id, plan.restore)?;
            if signature != plan.expected {
                return Err(Error::invalid(
                    "Target configuration/overlays changed after review.",
                ));
            }
            guard(tx, library, &target, plan.restore)?;
            if history_digest(library, id)? != plan.root_history {
                return Err(Error::invalid(
                    "Root history changed after target removal/restore review.",
                ));
            }
            tx.execute_batch("CREATE TABLE IF NOT EXISTS removed_launch_targets(id TEXT PRIMARY KEY,name TEXT NOT NULL,record TEXT NOT NULL,root_history TEXT NOT NULL)")?;
            op.check()?;
            let record = json!(target).to_string();
            if plan.restore {
                let active = targets(tx)?;
                let name = fold(&target.name);
                if active.len() >= 32 || active.iter().any(|v| v.id == id || fold(&v.name) == name) {
                    return Err(Error::invalid(
                        "The active target limit or a conflicting target name prevents restore.",
                    ));
                }
                tx.execute(
                    "INSERT INTO launch_targets VALUES (?,?,?)",
                    params![id, target.name, record],
                )?;
                tx.execute("DELETE FROM removed_launch_targets WHERE id=?", [id])?;
            } else {
                if removed_in(tx)?.len() >= 256 {
                    return Err(Error::invalid(
                        "The retained target limit prevents further removal; no files were deleted.",
                    ));
                }
                let history = history_digest(library, id)?;
                tx.execute(
                    "INSERT INTO removed_launch_targets VALUES (?,?,?,?)",
                    params![id, target.name, record, history],
                )?;
                tx.execute("DELETE FROM launch_targets WHERE id=?", [id])?;
            }
            op.hit("target_removal")?;
            op.check()?;
            root_lock(&target)?;
            if history_digest(library, id)? != plan.root_history {
                return Err(Error::invalid("Root history changed before metadata commit."));
            }
            library.runtime_write_guard()?;
            Ok(id.to_string())
        })
    })
}
