use crate::encoding;
use crate::error::{Error, Result};
use crate::executables::{Executable, definition};
use crate::library_runtime::Library;
use crate::op::Op;
use crate::text::fold;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Preferences {
    #[serde(default)]
    pub order: Vec<String>,
    #[serde(default)]
    pub default: String,
}

fn preferences_in(connection: &Connection, instance: &str) -> Result<Preferences> {
    let present: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='executable_preferences')",
        [],
        |row| row.get(0),
    )?;
    if present {
        let stored = connection
            .query_row(
                "SELECT configuration FROM executable_preferences WHERE instance_id=?",
                [instance],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(stored) = stored {
            return serde_json::from_value(encoding::parse_json(&stored)?)
                .map_err(|_| Error::invalid("Executable preferences are invalid."));
        }
    }
    Ok(Preferences::default())
}

fn snapshot_in(connection: &Connection, instance: &str) -> Result<String> {
    let rows = connection
        .prepare("SELECT id,instance_id,configuration,removed FROM executables WHERE instance_id='' OR instance_id=? ORDER BY id")?
        .query_map([instance], |row| {
            Ok(json!([
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?
            ]))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(encoding::digest(
        &json!([rows, preferences_in(connection, instance)?]),
        false,
        false,
    ))
}

pub fn preferences(library: &Library, instance: &str) -> Result<Preferences> {
    library.db(|db| preferences_in(db.conn(), instance))
}

/// A digest of the instance's definitions and preferences; `save` refuses a stale one.
pub fn snapshot(library: &Library, instance: &str) -> Result<String> {
    library.db(|db| snapshot_in(db.conn(), instance))
}

/// Saved order first, then the rest by title and id.
pub fn ordered(
    library: &Library,
    items: Vec<Executable>,
    instance: &str,
) -> Result<Vec<Executable>> {
    let preferences = preferences(library, instance)?;
    let ranks: BTreeMap<_, _> = preferences
        .order
        .iter()
        .enumerate()
        .map(|(rank, id)| (id.as_str(), rank))
        .collect();
    let mut items: Vec<_> = items
        .into_iter()
        .map(|item| {
            (
                ranks.get(item.id.as_str()).copied().unwrap_or(ranks.len()),
                fold(&item.title),
                item,
            )
        })
        .collect();
    items.sort_by(|a, b| (&a.0, &a.1, &a.2.id).cmp(&(&b.0, &b.1, &b.2.id)));
    Ok(items.into_iter().map(|item| item.2).collect())
}

/// Replaces the instance's executable list and order; returns the validated definitions.
pub fn save(
    library: &Library,
    instance: &str,
    expected: &str,
    items: &[Executable],
    default: &str,
    op: &Op,
) -> Result<Vec<Executable>> {
    let mut values = Vec::new();
    let mut ids = BTreeSet::new();
    let mut visible = false;
    for item in items {
        let item = definition(item.clone())?;
        ids.insert(item.id.clone());
        visible |= item.id == default && !item.hidden;
        values.push(item);
    }
    if values.len() > 256 || ids.len() != values.len() {
        return Err(Error::invalid(
            "Use at most 256 unique executable definitions.",
        ));
    }
    for item in &values {
        if !item.instance_id.is_empty() && item.instance_id != instance {
            return Err(Error::invalid(
                "An executable belongs to a different imported instance.",
            ));
        }
    }
    if !default.is_empty() && !visible {
        return Err(Error::invalid(
            "The default executable must be a visible entry in this list.",
        ));
    }
    library.runtime_write_guard()?;
    library.db(|db| {
        db.immediate(|tx| {
            if snapshot_in(tx, instance)? != expected {
                return Err(Error::invalid(
                    "Executable definitions changed while this dialog was open. Reopen it before saving.",
                ));
            }
            tx.execute(
                "UPDATE executables SET removed=1 WHERE instance_id='' OR instance_id=?",
                [instance],
            )?;
            let mut order = Vec::new();
            for item in &values {
                let owner = tx
                    .query_row(
                        "SELECT instance_id FROM executables WHERE id=?",
                        [&item.id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?;
                if owner.is_some_and(|owner| !owner.is_empty() && owner != instance) {
                    return Err(Error::invalid(
                        "Executable identity is owned by another instance.",
                    ));
                }
                tx.execute(
                    "INSERT INTO executables VALUES (?,?,?,0) ON CONFLICT(id) DO UPDATE SET configuration=excluded.configuration,removed=0",
                    params![item.id, item.instance_id, encoding::encode(&item.json(), true, true)],
                )?;
                order.push(item.id.clone());
            }
            tx.execute_batch("CREATE TABLE IF NOT EXISTS executable_preferences(instance_id TEXT PRIMARY KEY,configuration TEXT NOT NULL)")?;
            tx.execute(
                "INSERT INTO executable_preferences VALUES (?,?) ON CONFLICT(instance_id) DO UPDATE SET configuration=excluded.configuration",
                params![instance, json!({"order":order,"default":default}).to_string()],
            )?;
            op.hit("executable_catalog")?;
            op.check()?;
            library.runtime_write_guard()
        })
    })?;
    Ok(values)
}
