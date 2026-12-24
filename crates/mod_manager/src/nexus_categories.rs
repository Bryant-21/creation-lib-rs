use crate::categories::{fold, name};
use crate::db::begin_immediate;
use crate::error::{Error, Result};
use crate::nexus::{NexusClient, mod_identity};
use crate::op::Op;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn catalog(data: &Value) -> Result<Vec<Value>> {
    let rows = data
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 5000)
        .ok_or_else(|| Error::invalid("Nexus category catalog must contain 1–5,000 categories."))?;
    let mut by_id = BTreeMap::new();
    for row in rows {
        let id = row["category_id"]
            .as_i64()
            .filter(|v| *v > 0 && *v <= 1_000_000)
            .ok_or_else(|| Error::invalid("Nexus category has an invalid ID."))?;
        let parent = if row["parent_category"] == false || row["parent_category"].is_null() {
            0
        } else {
            row["parent_category"]
                .as_i64()
                .filter(|v| *v >= 0)
                .ok_or_else(|| Error::invalid("Invalid category parent."))?
        };
        let label = row["name"]
            .as_str()
            .filter(|v| {
                !v.trim().is_empty() && v.chars().count() <= 200 && !v.chars().any(char::is_control)
            })
            .ok_or_else(|| Error::invalid("Invalid category name."))?;
        let segment: String = label
            .chars()
            .map(|c| if "<>:\"/\\|?*".contains(c) { ' ' } else { c })
            .collect();
        let segment = name(&json!(segment.trim().trim_end_matches('.')))?;
        if by_id
            .insert(id, (parent, label.to_owned(), segment))
            .is_some()
        {
            return Err(Error::invalid("Nexus catalog contains duplicate category IDs."));
        }
    }
    let mut result = Vec::new();
    let mut paths = BTreeSet::new();
    for (&id, (parent, label, _)) in &by_id {
        let mut cursor = id;
        let mut seen = BTreeSet::new();
        let mut parts = Vec::new();
        while cursor != 0 {
            if !seen.insert(cursor) || seen.len() > 32 {
                return Err(Error::invalid("Nexus category hierarchy is cyclic or too deep."));
            }
            let (parent, _, segment) = by_id
                .get(&cursor)
                .ok_or_else(|| Error::invalid("Nexus category parent is missing."))?;
            parts.push(segment.clone());
            cursor = *parent;
        }
        parts.reverse();
        let mut path = name(&json!(parts.join("/")))?;
        if !paths.insert(fold(&path)) {
            path = name(&json!(format!("{path} [{id}]")))?;
        }
        result.push(json!({"id":id,"parent_id":parent,"name":label,"path":path}));
    }
    Ok(result)
}

/// Fetches (`refresh`, needs `client`) or reads the cached category catalog of `game` and, with
/// `merge`, folds it into the local taxonomy. The writes join the caller's transaction (this
/// opens `BEGIN IMMEDIATE` when none is open): the caller commits, and runs the runtime write
/// guard first when `merge` is set.
pub fn nexus_catalog(
    connection: &Connection,
    client: Option<&NexusClient>,
    game: &str,
    refresh: bool,
    merge: bool,
    op: &Op,
) -> Result<Value> {
    mod_identity(game, &json!(1))?;
    op.check()?;
    let cached = connection
        .query_row(
            "SELECT data,fetched FROM nexus_category_catalog WHERE game=?",
            [game],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?;
    let (mut rows, fetched) = if refresh {
        let client = client.ok_or_else(|| {
            Error::invalid("Connect a Nexus account before refreshing categories.")
        })?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        (catalog(&client.categories(game)?)?, now)
    } else if let Some((data, fetched)) = cached {
        (
            serde_json::from_str::<Vec<Value>>(&data).map_err(|e| Error::invalid(e.to_string()))?,
            fetched,
        )
    } else {
        return Err(Error::invalid(
            "No cached Nexus categories for this game. Refresh while connected first.",
        ));
    };
    op.check()?;
    begin_immediate(connection)?;
    if refresh {
        connection.execute("INSERT INTO nexus_category_catalog VALUES (?,?,?) ON CONFLICT(game) DO UPDATE SET data=excluded.data,fetched=excluded.fetched",
            params![game, json!(rows).to_string(), fetched])?;
    }
    let mut imported = 0;
    for row in &mut rows {
        op.check()?;
        let id = row["id"].as_i64().expect("catalog rows carry ids");
        let mapped: Option<String> = connection
            .query_row(
                "SELECT local_name FROM nexus_category_mapping WHERE game=? AND category_id=?",
                params![game, id],
                |r| r.get(0),
            )
            .optional()?;
        let mut local =
            mapped.unwrap_or_else(|| row["path"].as_str().expect("catalog rows carry paths").into());
        if merge {
            let existing: Option<i64> = connection
                .query_row(
                    "SELECT nexus_id FROM categories WHERE name=?",
                    [&local],
                    |r| r.get(0),
                )
                .optional()?;
            if existing.is_some_and(|v| v != 0 && v != id) {
                local = name(&json!(format!("{local} [{game} {id}]")))?;
            }
            imported += connection.execute(
                "INSERT OR IGNORE INTO categories(name,nexus_id) VALUES (?,?)",
                params![local, id],
            )?;
            connection.execute(
                "UPDATE categories SET nexus_id=? WHERE name=? AND nexus_id=0",
                params![id, local],
            )?;
            connection.execute("INSERT INTO nexus_category_mapping VALUES (?,?,?) ON CONFLICT(game,category_id) DO UPDATE SET local_name=excluded.local_name",
                params![game,id,local])?;
        }
        row["local_name"] = json!(local);
    }
    let count: i64 = connection.query_row("SELECT count(*) FROM categories", [], |r| r.get(0))?;
    if count > 5000 {
        return Err(Error::invalid("Merged category taxonomy exceeds 5,000 names."));
    }
    op.check()?;
    Ok(json!({"game":game,"fetched":fetched,"categories":rows,"imported":imported}))
}
