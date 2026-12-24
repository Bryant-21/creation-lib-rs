use crate::db::records;
use crate::error::{Error, Result};
use crate::op::Op;
use crate::text::field as text;
use crate::{encoding, organization, target_sources};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub fn digest(value: &Value) -> String {
    encoding::digest(value, false, false)
}

/// The library hooks a backup can call (the launch target's `profile_files` /
/// `write_profile_fields` overrides), when the library provides them.
pub type ProfileFilesHook<'a> = &'a dyn Fn(&str, &Value) -> Result<Value>;
pub type WriteFieldsHook<'a> = &'a dyn Fn(&str, &Value) -> Result<()>;

pub struct ProfileHooks<'a> {
    pub target: &'a str,
    pub profile_files: Option<ProfileFilesHook<'a>>,
    pub write_profile_fields: Option<WriteFieldsHook<'a>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BackupReview {
    pub profile_id: String,
    pub backup_id: String,
    pub expected: String,
    pub backup_digest: String,
    pub name: Value,
    pub entries: usize,
    pub files: usize,
}

pub fn snapshot(connection: &Connection, profile: &str) -> Result<Value> {
    let rows = records(
        connection,
        "SELECT name,source,files FROM profiles WHERE id=?",
        [profile],
    )?;
    let row = rows
        .first()
        .ok_or_else(|| Error::invalid("The local profile no longer exists."))?;
    Ok(
        json!({"version":1,"profile_id":profile,"name":row["name"],"source":row["source"],"files":encoding::parse_json(text(row,"files"))?,"entries":organization::entries(connection,profile)?}),
    )
}

fn scoped(connection: &Connection, hooks: &ProfileHooks, profile: &str) -> Result<Value> {
    let mut data = snapshot(connection, profile)?;
    if let Some(profile_files) = hooks.profile_files {
        data["files"] = profile_files(profile, &data["files"])?;
    }
    if !hooks.target.is_empty() {
        data["target_switches"] = target_sources::switches(connection, hooks.target, profile)?;
    }
    Ok(data)
}

fn scope(target: &str, data: &Value) -> Result<()> {
    if data["files"]
        .get("_modbox_target_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        != target
    {
        return Err(Error::invalid(
            "This metadata backup belongs to another launch target.",
        ));
    }
    Ok(())
}

fn count(connection: &Connection, target: &str, profile: &str) -> Result<i64> {
    Ok(connection.query_row("SELECT count(*) FROM profile_backups WHERE profile_id=? AND coalesce(json_extract(snapshot,'$.files._modbox_target_id'),'')=?",params![profile,target],|r|r.get(0))?)
}

fn validate_sources(connection: &Connection, data: &Value, profile: &str) -> Result<()> {
    if data["version"] != 1 || data["profile_id"] != profile || !data["files"].is_object() {
        return Err(Error::invalid("Unsupported profile backup format or identity."));
    }
    let entries = data["entries"]
        .as_array()
        .ok_or_else(|| Error::invalid("Unsupported profile backup format or identity."))?;
    let ids: BTreeSet<_> = entries.iter().map(|entry| text(entry, "mod_id")).collect();
    let available: BTreeSet<_> = records(connection, "SELECT id FROM mods", [])?
        .into_iter()
        .map(|row| text(&row, "id").to_string())
        .collect();
    if ids.len() != entries.len() || ids.iter().any(|id| !available.contains(*id)) {
        return Err(Error::invalid(
            "A mod needed by this backup is missing. Restore its owned content before restoring the profile.",
        ));
    }
    Ok(())
}

fn saved_backup(connection: &Connection, profile: &str, backup: &str) -> Result<Option<Value>> {
    records(
        connection,
        "SELECT snapshot FROM profile_backups WHERE id=? AND profile_id=?",
        params![backup, profile],
    )?
    .first()
    .map(|row| encoding::parse_json(text(row, "snapshot")))
    .transpose()
}

pub fn history(connection: &Connection, target: &str, profile: &str) -> Result<Vec<Value>> {
    records(connection,"SELECT id,created,length(snapshot) AS characters FROM profile_backups WHERE profile_id=? AND coalesce(json_extract(snapshot,'$.files._modbox_target_id'),'')=? ORDER BY created DESC,rowid DESC",params![profile,target])
}

/// Returns the new backup id.
pub fn capture(connection: &Connection, hooks: &ProfileHooks, profile: &str, op: &Op) -> Result<String> {
    crate::db::begin_immediate(connection)?;
    op.check()?;
    if count(connection, hooks.target, profile)? >= 100 {
        return Err(Error::invalid(
            "This profile has 100 metadata backups. Remove an old backup before creating another.",
        ));
    }
    let data = encoding::encode(&scoped(connection, hooks, profile)?, false, false);
    if data.len() > 64 * 1024 * 1024 {
        return Err(Error::invalid("Profile backup exceeds the 64 MiB metadata limit."));
    }
    op.check()?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    connection.execute(
        "INSERT INTO profile_backups(id,profile_id,snapshot) VALUES (?,?,?)",
        params![id, profile, data],
    )?;
    op.check()?;
    Ok(id)
}

pub fn remove(connection: &Connection, hooks: &ProfileHooks, profile: &str, backup: &str, op: &Op) -> Result<()> {
    crate::db::begin_immediate(connection)?;
    op.check()?;
    if let Some(saved) = saved_backup(connection, profile, backup)? {
        scope(hooks.target, &saved)?;
    }
    op.check()?;
    if connection.execute(
        "DELETE FROM profile_backups WHERE id=? AND profile_id=?",
        params![backup, profile],
    )? == 0
    {
        return Err(Error::invalid("This local metadata backup is unavailable."));
    }
    op.check()
}

pub fn review(connection: &Connection, hooks: &ProfileHooks, profile: &str, backup: &str, op: &Op) -> Result<BackupReview> {
    connection.execute_batch("BEGIN")?;
    op.check()?;
    let saved = saved_backup(connection, profile, backup)?
        .ok_or_else(|| Error::invalid("Choose an existing backup of this local profile."))?;
    scope(hooks.target, &saved)?;
    validate_sources(connection, &saved, profile)?;
    let current = scoped(connection, hooks, profile)?;
    op.check()?;
    Ok(BackupReview {
        profile_id: profile.into(),
        backup_id: backup.into(),
        expected: digest(&current),
        backup_digest: digest(&saved),
        name: saved["name"].clone(),
        entries: saved["entries"].as_array().unwrap().len(),
        files: saved["files"].as_object().unwrap().len(),
    })
}

pub fn apply(
    connection: &Connection,
    hooks: &ProfileHooks,
    profile: &str,
    backup: &str,
    plan: &Value,
    op: &Op,
) -> Result<()> {
    crate::db::begin_immediate(connection)?;
    op.check()?;
    let saved = saved_backup(connection, profile, backup)?;
    let current = scoped(connection, hooks, profile)?;
    if digest(&current) != text(plan, "expected") {
        return Err(Error::invalid(
            "Profile changed after backup restore review. Review it again before restoring.",
        ));
    }
    let saved = saved.ok_or_else(|| Error::invalid("The reviewed profile backup is unavailable."))?;
    scope(hooks.target, &saved)?;
    validate_sources(connection, &saved, profile)?;
    if digest(&saved) != text(plan, "backup_digest") {
        return Err(Error::invalid("The profile backup changed after review."));
    }
    if saved["files"]["_modbox_instance_id"] != current["files"]["_modbox_instance_id"] {
        return Err(Error::invalid(
            "Profile backup game/instance context differs from the current profile.",
        ));
    }
    if count(connection, hooks.target, profile)? >= 100 {
        return Err(Error::invalid(
            "Remove an old backup first; restoring retains a backup of the current state.",
        ));
    }
    op.check()?;
    let encoded = encoding::encode(&current, false, false);
    if encoded.len() > 64 * 1024 * 1024 {
        return Err(Error::invalid(
            "Current profile backup exceeds the 64 MiB safety limit.",
        ));
    }
    connection.execute(
        "INSERT INTO profile_backups(id,profile_id,snapshot) VALUES (?,?,?)",
        params![uuid::Uuid::new_v4().simple().to_string(), profile, encoded],
    )?;
    if let Some(write_profile_fields) = hooks.write_profile_fields {
        write_profile_fields(profile, &saved["files"])?;
        connection.execute(
            "UPDATE profiles SET name=? WHERE id=?",
            params![text(&saved, "name"), profile],
        )?;
    } else {
        connection.execute(
            "UPDATE profiles SET name=?,files=? WHERE id=?",
            params![
                text(&saved, "name"),
                encoding::encode(&saved["files"], false, false),
                profile
            ],
        )?;
    }
    connection.execute("DELETE FROM entries WHERE profile_id=?", [profile])?;
    for row in saved["entries"].as_array().unwrap() {
        connection.execute(
            "INSERT INTO entries VALUES (?,?,?,?,?)",
            params![
                profile,
                text(row, "mod_id"),
                row["priority"].as_i64().unwrap_or(0),
                row["enabled"].as_i64().unwrap_or(0),
                text(row, "group_name")
            ],
        )?;
    }
    // Backups made before the switches were saved leave the current ones alone.
    if let Some(switches) = saved.get("target_switches") {
        target_sources::replace_switches(connection, hooks.target, profile, switches)?;
    }
    op.check()
}
