use crate::error::{Error, Result};
use crate::db::records;
use crate::op::Op;
use crate::{categories, encoding, organization, fs::relative_path};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub use crate::library_runtime::Library;

fn decode(row: &mut Value, key: &str) -> Result<()> {
    row[key] = encoding::parse_json(
        row[key]
            .as_str()
            .ok_or_else(|| Error::invalid("Invalid encoded library metadata."))?,
    )?;
    Ok(())
}

pub fn overlays(connection: &Connection) -> Result<Vec<Value>> {
    if !connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='reference_overlays')",[],|r|r.get::<_,bool>(0))?{return Ok(vec![]);}
    crate::db::records(
        connection,
        "SELECT * FROM reference_overlays ORDER BY overlay_id",
        [],
    )
}

pub fn effective(rows: &[Value], links: &[Value], profile: &str, target: &str) -> Vec<bool> {
    let providers: BTreeMap<_, _> = rows
        .iter()
        .map(|row| (row["id"].as_str().unwrap_or(""), row))
        .collect();
    rows.iter()
        .map(|row| {
            let enabled = row["enabled"].as_bool().unwrap_or(false);
            let Some(link) = links.iter().find(|link| link["overlay_id"] == row["id"]) else {
                return enabled;
            };
            let base = providers.get(link["base_id"].as_str().unwrap_or(""));
            enabled
                && link["profile_id"] == profile
                && link["target_id"] == target
                && base.is_some_and(|base| {
                    matches!(base["kind"].as_str(), Some("external" | "reference"))
                        && base["source"] == link["source"]
                        && base["enabled"].as_bool() == Some(true)
                })
        })
        .collect()
}

pub fn raw_mod_rows(connection: &Connection, profile: &str) -> Result<Vec<Value>> {
    let mut rows = crate::db::records(
        connection,
        "SELECT m.id,m.name,m.source,m.kind,m.version,m.category,m.notes,m.tags,e.priority,e.enabled,e.group_name,m.nexus_game,m.nexus_mod_id,m.nexus_file_id,m.categories_json FROM mods m JOIN entries e ON e.mod_id=m.id WHERE e.profile_id=? AND m.kind!='foreign' ORDER BY e.priority,m.id",
        [profile],
    )?;
    for row in &mut rows {
        let memberships = categories::memberships(
            row["category"].as_str().unwrap(),
            row["categories_json"].as_str().unwrap(),
        )?;
        let object = row.as_object_mut().unwrap();
        object.remove("categories_json");
        let group = object.remove("group_name").unwrap();
        object.insert("group".into(), group);
        object.insert("categories".into(), json!(memberships));
        let enabled = object["enabled"].as_i64() != Some(0);
        object.insert("enabled".into(), json!(enabled));
    }
    Ok(rows)
}

pub fn mod_rows(connection: &Connection, profile: &str) -> Result<Vec<Value>> {
    let mut rows = raw_mod_rows(connection, profile)?;
    let enabled = effective(&rows, &overlays(connection)?, profile, "");
    for (row, enabled) in rows.iter_mut().zip(enabled) {
        row["enabled"] = json!(enabled);
    }
    Ok(rows)
}

pub fn signature(connection: &Connection, profile: &str) -> Result<String> {
    let files = connection
        .query_row("SELECT files FROM profiles WHERE id=?", [profile], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .ok_or_else(|| Error::invalid("Select a local profile first."))?;
    let files = encoding::parse_json(&files)?;
    let mut statement=connection.prepare("SELECT m.id,m.source,e.priority,e.enabled,m.kind FROM mods m JOIN entries e ON e.mod_id=m.id WHERE e.profile_id=? AND m.kind!='foreign' ORDER BY e.priority,m.id")?;
    let rows = statement
        .query_map([profile], |r| {
            Ok(json!([
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?
            ]))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let instance = connection
        .query_row(
            "SELECT configuration FROM instances WHERE id=?",
            [files
                .get("_modbox_instance_id")
                .and_then(Value::as_str)
                .unwrap_or("")],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let configuration = instance
        .map(|v| encoding::parse_json(&v))
        .transpose()?
        .unwrap_or(json!({}));
    Ok(encoding::digest(
        &json!([files, rows, configuration, overlays(connection)?]),
        true,
        true,
    ))
}


pub fn records_of(connection: &Connection, kind: &str) -> Result<Vec<Value>> {
    let (sql, encoded) = match kind {
        "profiles" => (
            "SELECT * FROM profiles ORDER BY name COLLATE NOCASE,id",
            Some("files"),
        ),
        "migrations" => (
            "SELECT * FROM mo2_migrations ORDER BY updated DESC,id",
            Some("report"),
        ),
        "deleted_profiles" => (
            "SELECT id,name,removed FROM deleted_profiles ORDER BY removed DESC,id",
            None,
        ),
        "configurations" => ("SELECT * FROM instances", Some("configuration")),
        "origins" => ("SELECT * FROM origins", None),
        "downloads" => ("SELECT * FROM downloads ORDER BY game,mod_id,file_id", None),
        _ => return Err(Error::invalid("Unknown library record collection.")),
    };
    let mut rows = crate::db::records(connection, sql, [])?;
    if let Some(key) = encoded {
        for row in &mut rows {
            decode(row, key)?;
        }
    }
    Ok(rows)
}

pub fn unmanaged_names(connection: &Connection, profile: &str) -> Result<Vec<String>> {
    let files = connection
        .query_row("SELECT files FROM profiles WHERE id=?", [profile], |r| {
            r.get::<_, String>(0)
        })
        .optional()?;
    let files = files
        .map(|v| encoding::parse_json(&v))
        .transpose()?
        .unwrap_or(json!({}));
    let names = encoding::parse_json(
        files
            .get("_modbox_game_content")
            .and_then(Value::as_str)
            .unwrap_or("[]"),
    )?;
    let mut names: BTreeSet<String> = names
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid unmanaged game content."))?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let mut statement=connection.prepare("SELECT m.name FROM mods m JOIN entries e ON e.mod_id=m.id WHERE e.profile_id=? AND m.kind='foreign'")?;
    for name in statement.query_map([profile], |r| r.get::<_, String>(0))? {
        names.insert(name?);
    }
    Ok(names.into_iter().collect())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub source: String,
    pub files: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModRow {
    pub id: String,
    pub name: String,
    pub source: String,
    pub kind: String,
    pub version: String,
    pub category: String,
    pub notes: String,
    pub tags: String,
    pub priority: i64,
    pub enabled: bool,
    pub group: String,
    #[serde(default)]
    pub nexus_game: String,
    #[serde(default)]
    pub nexus_mod_id: i64,
    #[serde(default)]
    pub nexus_file_id: i64,
    #[serde(default)]
    pub categories: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeletedProfile {
    pub id: String,
    pub name: String,
    pub removed: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Origin {
    pub mod_id: String,
    pub source: String,
    pub identity: String,
    pub copied: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub game: String,
    pub mod_id: i64,
    pub file_id: i64,
    pub path: String,
    pub version: String,
    pub checksum: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MigrationRun {
    pub id: String,
    pub source: String,
    pub state: String,
    pub report: Value,
    pub updated: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceConfiguration {
    pub id: String,
    pub source: String,
    pub configuration: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProfileSnapshot {
    pub profile: Profile,
    pub rows: Vec<ModRow>,
    pub configuration: Value,
    pub signature: Option<String>,
}

/// `customize` changes: `None` leaves the field alone.
#[derive(Debug, Clone, Default)]
pub struct ModChange {
    pub enabled: Option<bool>,
    pub group: Option<String>,
    pub tags: Option<String>,
    pub notes: Option<String>,
}

fn typed<T: serde::de::DeserializeOwned>(rows: Vec<Value>) -> Result<Vec<T>> {
    rows.into_iter()
        .map(|row| {
            serde_json::from_value(row)
                .map_err(|e| Error::invalid(format!("Invalid library metadata: {e}")))
        })
        .collect()
}

pub fn profiles(connection: &Connection) -> Result<Vec<Profile>> {
    typed(records_of(connection, "profiles")?)
}

pub fn rows(connection: &Connection, profile: &str) -> Result<Vec<ModRow>> {
    typed(mod_rows(connection, profile)?)
}

pub fn deleted_profiles(connection: &Connection) -> Result<Vec<DeletedProfile>> {
    typed(records_of(connection, "deleted_profiles")?)
}

pub fn origins(connection: &Connection) -> Result<BTreeMap<String, Origin>> {
    Ok(typed::<Origin>(records_of(connection, "origins")?)?
        .into_iter()
        .map(|origin| (origin.mod_id.clone(), origin))
        .collect())
}

pub fn downloads(connection: &Connection) -> Result<Vec<DownloadRecord>> {
    typed(records_of(connection, "downloads")?)
}

pub fn migration_runs(connection: &Connection) -> Result<Vec<MigrationRun>> {
    typed(records_of(connection, "migrations")?)
}

pub fn configurations(connection: &Connection) -> Result<Vec<InstanceConfiguration>> {
    typed(records_of(connection, "configurations")?)
}

/// Reads inside one transaction so the profile, rows and signature agree.
pub fn profile_snapshot(
    connection: &Connection,
    profile: &str,
    include_signature: bool,
) -> Result<ProfileSnapshot> {
    let mut record = records(connection, "SELECT * FROM profiles WHERE id=?", [profile])?
        .into_iter()
        .next()
        .ok_or_else(|| Error::invalid("Select an existing local profile first."))?;
    decode(&mut record, "files")?;
    let configuration = connection
        .query_row(
            "SELECT configuration FROM instances WHERE id=?",
            [record["files"]
                .get("_modbox_instance_id")
                .and_then(Value::as_str)
                .unwrap_or("")],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let configuration = configuration
        .map(|v| encoding::parse_json(&v))
        .transpose()?
        .unwrap_or(json!({}));
    Ok(ProfileSnapshot {
        profile: typed(vec![record])?.remove(0),
        rows: rows(connection, profile)?,
        configuration,
        signature: if include_signature {
            Some(signature(connection, profile)?)
        } else {
            None
        },
    })
}

/// Checkpoint `library`: after logical and target metadata are staged, before commit.
pub fn create_profile(
    connection: &Connection,
    name: &str,
    clone: &str,
    template: &str,
    op: &Op,
) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::invalid("Profile name cannot be empty."));
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    crate::db::begin_immediate(connection)?;
    if !clone.is_empty() {
        let source = connection
            .query_row("SELECT files FROM profiles WHERE id=?", [clone], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .ok_or_else(|| Error::invalid("Profile to clone no longer exists."))?;
        connection.execute(
            "INSERT INTO profiles VALUES (?,?,?,?)",
            params![id, name, "", source],
        )?;
        connection.execute("INSERT INTO entries SELECT ?,mod_id,priority,enabled,group_name FROM entries WHERE profile_id=?",params![id,clone])?;
        if connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='launch_target_profiles')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            connection.execute("INSERT INTO launch_target_profiles SELECT target_id,?,files FROM launch_target_profiles WHERE profile_id=?",params![id,clone])?;
        }
    } else {
        let source = if template.is_empty() {
            None
        } else {
            connection
                .query_row("SELECT files FROM profiles WHERE id=?", [template], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
        };
        let mut files = source
            .map(|v| encoding::parse_json(&v))
            .transpose()?
            .unwrap_or(json!({}));
        let object = files
            .as_object_mut()
            .ok_or_else(|| Error::invalid("Invalid profile files."))?;
        for (key, value) in object.iter_mut() {
            if ["plugins.txt", "loadorder.txt", "lockedorder.txt"]
                .contains(&crate::text::fold(key).as_str())
            {
                *value = json!("");
            }
        }
        object.remove("_modbox_plugin_validation");
        object.remove("_modbox_plugin_backup");
        connection.execute(
            "INSERT INTO profiles(id,name,files) VALUES (?,?,?)",
            params![id, name, files.to_string()],
        )?;
        connection.execute("INSERT INTO entries SELECT ?,id,ROW_NUMBER() OVER (ORDER BY name)-1,0,'' FROM mods WHERE kind IN ('owned','external')",[&id])?;
    }
    op.hit("library")?;
    op.check()?;
    Ok(id)
}

pub fn delete_profile(connection: &Connection, profile: &str, op: &Op) -> Result<()> {
    crate::db::begin_immediate(connection)?;
    let record = records(connection, "SELECT * FROM profiles WHERE id=?", [profile])?
        .into_iter()
        .next()
        .ok_or_else(|| Error::invalid("Profile no longer exists in this library."))?;
    let entries = records(
        connection,
        "SELECT * FROM entries WHERE profile_id=? ORDER BY priority,mod_id",
        [profile],
    )?;
    op.check()?;
    connection.execute(
        "INSERT INTO deleted_profiles(id,name,snapshot) VALUES (?,?,?)",
        params![
            profile,
            record["name"].as_str(),
            json!({"profile":record,"entries":entries}).to_string()
        ],
    )?;
    connection.execute("DELETE FROM entries WHERE profile_id=?", [profile])?;
    connection.execute("DELETE FROM profiles WHERE id=?", [profile])?;
    op.check()
}

pub fn restore_profile(connection: &Connection, profile: &str, op: &Op) -> Result<()> {
    crate::db::begin_immediate(connection)?;
    let snapshot = connection
        .query_row(
            "SELECT snapshot FROM deleted_profiles WHERE id=?",
            [profile],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| Error::invalid("Removed profile is no longer available to restore."))?;
    let snapshot = encoding::parse_json(&snapshot)?;
    let entries = snapshot["entries"]
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid removed profile snapshot."))?;
    for row in entries {
        if !connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM mods WHERE id=?)",
            [row["mod_id"].as_str()],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::invalid(
                "Restore removed mod content from Recovery before restoring this profile. Its saved organization remains retained.",
            ));
        }
    }
    let saved = &snapshot["profile"];
    connection.execute(
        "INSERT INTO profiles VALUES (?,?,?,?)",
        params![
            saved["id"].as_str(),
            saved["name"].as_str(),
            saved["source"].as_str(),
            saved["files"].as_str()
        ],
    )?;
    for row in entries {
        connection.execute(
            "INSERT INTO entries VALUES (?,?,?,?,?)",
            params![
                row["profile_id"].as_str(),
                row["mod_id"].as_str(),
                row["priority"].as_i64(),
                row["enabled"].as_i64(),
                row["group_name"].as_str()
            ],
        )?;
    }
    op.check()?;
    connection.execute("DELETE FROM deleted_profiles WHERE id=?", [profile])?;
    Ok(())
}

pub fn customize(connection: &Connection, profile: &str, id: &str, change: &ModChange) -> Result<()> {
    crate::db::begin_immediate(connection)?;
    let before = organization::entries(connection, profile)?;
    if let Some(enabled) = change.enabled {
        connection.execute("UPDATE entries SET enabled=? WHERE profile_id=? AND mod_id=? AND mod_id IN (SELECT id FROM mods WHERE kind!='separator')",params![enabled,profile,id])?;
    }
    if let Some(group) = &change.group {
        connection.execute(
            "UPDATE entries SET group_name=? WHERE profile_id=? AND mod_id=?",
            params![relative_path(group.trim(), true)?, profile, id],
        )?;
    }
    if let Some(tags) = &change.tags {
        connection.execute(
            "UPDATE mods SET tags=? WHERE id=?",
            params![tags.trim(), id],
        )?;
    }
    if let Some(notes) = &change.notes {
        connection.execute("UPDATE mods SET notes=? WHERE id=?", params![notes, id])?;
    }
    organization::sync_plugins(connection, profile, &before)?;
    organization::history(connection, profile, &before, "organization")
}

pub fn reorder(connection: &Connection, profile: &str, id: &str, priority: i64) -> Result<()> {
    crate::db::begin_immediate(connection)?;
    let rows = organization::entries(connection, profile)?;
    if !rows.iter().any(|r| r["mod_id"] == id) {
        return Err(Error::invalid("Mod no longer belongs to this profile."));
    }
    let mut order: Vec<_> = rows
        .iter()
        .filter_map(|r| r["mod_id"].as_str())
        .filter(|v| *v != id)
        .collect();
    order.insert(priority.clamp(0, order.len() as i64) as usize, id);
    for (index, id) in order.into_iter().enumerate() {
        connection.execute(
            "UPDATE entries SET priority=? WHERE profile_id=? AND mod_id=?",
            params![index as i64, profile, id],
        )?;
    }
    Ok(())
}
