//! Reviewed profile-local metadata removal; source payloads are never opened.

use crate::db::records;
use crate::error::{Error, Result};
use crate::library_runtime::Library;
use crate::op::Op;
use crate::text::field as text;
use crate::{encoding, organization};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub profile_id: String,
    pub profile_name: String,
    pub mod_ids: Vec<String>,
    pub names: Vec<String>,
    pub kinds: Vec<String>,
    pub expected: String,
}

const SELECTION: &str = "Select referenced mods or separators in one local profile.";
const STALE_SELECTION: &str = "Selected entries no longer belong to this profile.";

/// `[profile row, entries, selected mod rows]`; its digest is the review's `expected` token.
fn state(conn: &Connection, profile: &str, selected: &[String], op: &Op) -> Result<Value> {
    let profile_row = records(
        conn,
        "SELECT id,name,source FROM profiles WHERE id=?",
        [profile],
    )?
    .into_iter()
    .next();
    let before = organization::entries(conn, profile)?;
    let selected: BTreeSet<&str> = selected.iter().map(String::as_str).collect();
    let Some(profile_row) =
        profile_row.filter(|_| !selected.is_empty() && selected.len() <= 100_000)
    else {
        return Err(Error::invalid(SELECTION));
    };
    let available: BTreeSet<&str> = before.iter().map(|v| text(v, "mod_id")).collect();
    if !selected.is_subset(&available) {
        return Err(Error::invalid(STALE_SELECTION));
    }
    let mut mods = Vec::new();
    for row in &before {
        op.check()?;
        if !selected.contains(text(row, "mod_id")) {
            continue;
        }
        let record = records(
            conn,
            "SELECT id,name,source,kind FROM mods WHERE id=?",
            [text(row, "mod_id")],
        )?
        .into_iter()
        .next()
        .ok_or_else(|| Error::invalid(STALE_SELECTION))?;
        if !matches!(text(&record, "kind"), "external" | "separator") {
            return Err(Error::invalid(
                "Metadata removal accepts references and separators. Owned mods use Remove owned mod with recovery.",
            ));
        }
        mods.push(record);
    }
    Ok(json!([profile_row, before, mods]))
}

pub fn review(library: &Library, profile: &str, selected: &[String], op: &Op) -> Result<Review> {
    op.check()?;
    let value = library.db(|db| state(db.conn(), profile, selected, op))?;
    op.check()?;
    let mods = value[2].as_array().expect("state builds the mod list");
    let column =
        |key: &str| -> Vec<String> { mods.iter().map(|v| text(v, key).to_owned()).collect() };
    Ok(Review {
        profile_id: profile.to_owned(),
        profile_name: text(&value[0], "name").to_owned(),
        mod_ids: column("id"),
        names: column("name"),
        kinds: column("kind"),
        expected: encoding::digest(&value, true, true),
    })
}

pub fn apply(library: &Library, plan: &Review, op: &Op) -> Result<()> {
    let _lease = library.lock(false)?;
    if library.runtime_active()? {
        return Err(Error::invalid(
            "Close the recorded runtime before removing local profile entries.",
        ));
    }
    let profile = plan.profile_id.as_str();
    library.db(|db| {
        db.immediate(|tx| {
            let value = state(tx, profile, &plan.mod_ids, op)?;
            if encoding::digest(&value, true, true) != plan.expected {
                return Err(Error::invalid(
                    "Profile entries or selected metadata changed. Review removal again.",
                ));
            }
            op.check()?;
            for id in &plan.mod_ids {
                tx.execute(
                    "INSERT OR IGNORE INTO reference_exclusions(profile_id,mod_id) VALUES (?,?)",
                    params![profile, id],
                )?;
                tx.execute(
                    "DELETE FROM entries WHERE profile_id=? AND mod_id=?",
                    params![profile, id],
                )?;
            }
            for (index, row) in organization::entries(tx, profile)?.iter().enumerate() {
                tx.execute(
                    "UPDATE entries SET priority=? WHERE profile_id=? AND mod_id=?",
                    params![index as i64, profile, text(row, "mod_id")],
                )?;
            }
            let removed = value[2].as_array().expect("state builds the mod list");
            let mut snapshot = value[1]
                .as_array()
                .expect("state builds the entries")
                .clone();
            for row in &mut snapshot {
                if let Some(record) = removed.iter().find(|v| v["id"] == row["mod_id"]) {
                    row["removed_metadata"] =
                        json!({"source": record["source"], "kind": record["kind"]});
                }
            }
            organization::history(tx, profile, &snapshot, "reference-removal")?;
            op.hit("reference_removal")?;
            op.check()
        })
    })
}
