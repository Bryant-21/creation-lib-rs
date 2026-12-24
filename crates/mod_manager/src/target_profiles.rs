use crate::db::records;
use crate::encoding;
use crate::error::{Error, Result};
use crate::executables::text;
use crate::keys::transaction_key;
use crate::library_view::LibraryBase;
use crate::op::Op;
use crate::profile_state::validate_ini;
use crate::target_settings::{Target, options, preferences, targets};
use crate::text::fold;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const INIS: &[&str] = &["Fallout4.ini", "Fallout4Prefs.ini", "Fallout4Custom.ini"];
pub const FIELDS: &[&str] = &[
    "Fallout4.ini",
    "Fallout4Prefs.ini",
    "Fallout4Custom.ini",
    "plugins.txt",
    "loadorder.txt",
    "lockedorder.txt",
    "archives.txt",
    "_modbox_plugin_validation",
    "_modbox_plugin_backup",
    "_modbox_minimal_inis",
    "_modbox_ini_backup",
    "_modbox_ini_backup_minimal",
];

fn begin_read(connection: &Connection) -> Result<()> {
    if connection.is_autocommit() {
        connection.execute_batch("BEGIN")?;
    }
    Ok(())
}

fn fo4_profile(base: &Value) -> bool {
    matches!(
        fold(text(base, "_modbox_game")).as_str(),
        "" | "fo4" | "fallout 4" | "fallout4"
    )
}

pub fn target(connection: &Connection, id: &str) -> Result<Target> {
    targets(connection)?
        .into_iter()
        .find(|v| v.id == id)
        .ok_or_else(|| Error::invalid("This launch target no longer exists."))
}

fn target_value(connection: &Connection, id: &str) -> Result<Value> {
    serde_json::to_value(target(connection, id)?)
        .map_err(|e| Error::invalid(format!("Invalid target record: {e}")))
}

fn overlay(connection: &Connection, id: &str, profile: &str) -> Result<Value> {
    let row = records(
        connection,
        "SELECT files FROM launch_target_profiles WHERE target_id=? AND profile_id=?",
        params![id, profile],
    )?;
    row.first()
        .map(|v| encoding::parse_json(text(v, "files")))
        .unwrap_or_else(|| Ok(json!({})))
}

fn profile_files_row(connection: &Connection, profile: &str, message: &str) -> Result<Value> {
    records(
        connection,
        "SELECT files FROM profiles WHERE id=?",
        [profile],
    )?
    .into_iter()
    .next()
    .map(|row| encoding::parse_json(text(&row, "files")))
    .transpose()?
    .ok_or_else(|| Error::invalid(message))
}

/// The profile's `files` metadata as the selected target sees it.
pub fn files(connection: &Connection, id: &str, profile: &str, base: &Value) -> Result<Value> {
    if !fo4_profile(base) {
        return Err(Error::invalid(
            "FO4 launch targets require a Fallout 4 logical profile; other game profiles retain their original executables.",
        ));
    }
    let target = target_value(connection, id)?;
    let overlay = overlay(connection, id, profile)?;
    if !overlay
        .as_object()
        .is_some_and(|v| v.keys().all(|k| FIELDS.contains(&k.as_str())))
    {
        return Err(Error::invalid(
            "Target profile settings contain unsupported fields.",
        ));
    }
    let base_map = base
        .as_object()
        .ok_or_else(|| Error::invalid("Invalid profile file metadata."))?;
    let mut files = base_map.clone();
    for key in [
        "_modbox_plugin_validation",
        "_modbox_plugin_backup",
        "_modbox_game_content",
        "_modbox_ini_backup",
        "_modbox_ini_backup_minimal",
    ] {
        files.remove(key);
    }
    files.retain(|k, _| !INIS.iter().any(|name| fold(k) == fold(name)));
    files.extend(target["defaults"].as_object().unwrap().clone());
    files.extend(overlay.as_object().unwrap().clone());
    let scopes = preferences(connection, id)?;
    if scopes["ini"] == "shared" {
        let mut found = BTreeSet::new();
        for name in INIS {
            if let Some(value) = base_map
                .iter()
                .find(|(key, _)| fold(key) == fold(name))
                .map(|(_, v)| v)
                .filter(|v| !v.is_null())
            {
                validate_ini(
                    name,
                    value
                        .as_str()
                        .ok_or_else(|| Error::invalid("Invalid profile INI content."))?,
                )?;
                files.insert((*name).into(), value.clone());
                found.insert(*name);
            }
        }
        let minimal = encoding::parse_json(
            target["defaults"]["_modbox_minimal_inis"]
                .as_str()
                .unwrap_or("[]"),
        )?;
        let minimal: Vec<_> = minimal
            .as_array()
            .ok_or_else(|| Error::invalid("Invalid minimal INI metadata."))?
            .iter()
            .filter(|v| !found.contains(v.as_str().unwrap_or_default()))
            .cloned()
            .collect();
        files.insert(
            "_modbox_minimal_inis".into(),
            encoding::encode(&json!(minimal), true, true).into(),
        );
    }
    files.insert("_modbox_game".into(), "Fallout 4".into());
    files.insert("_modbox_target_id".into(), id.into());
    files.insert(
        "_modbox_target_signature".into(),
        encoding::digest(&json!([target, overlay]), false, false).into(),
    );
    files.insert(
        "_modbox_target_options".into(),
        encoding::encode(&options(connection, id)?, true, true).into(),
    );
    files.insert(
        "_modbox_target_preferences".into(),
        encoding::encode(&scopes, true, true).into(),
    );
    Ok(Value::Object(files))
}

pub fn write_files(connection: &Connection, id: &str, profile: &str, value: &Value) -> Result<()> {
    target(connection, id)?;
    let mut stored = value
        .as_object()
        .ok_or_else(|| Error::invalid("Invalid target profile metadata."))?
        .clone();
    stored.retain(|name, _| FIELDS.contains(&name.as_str()));
    if preferences(connection, id)?["ini"] == "shared" {
        let base = profile_files_row(connection, profile, "This local profile no longer exists.")?;
        let current = files(connection, id, profile, &base)?;
        if INIS.iter().any(|name| value[*name] != current[*name]) {
            return Err(Error::invalid(
                "Shared manager INIs are read-only in target view. Select Original executables to edit/restore them, or select target-local INIs first.",
            ));
        }
        let previous = overlay(connection, id, profile)?;
        for name in INIS.iter().copied().chain([
            "_modbox_ini_backup",
            "_modbox_ini_backup_minimal",
            "_modbox_minimal_inis",
        ]) {
            stored.remove(name);
            if let Some(value) = previous.get(name) {
                stored.insert(name.into(), value.clone());
            }
        }
    }
    connection.execute("INSERT INTO launch_target_profiles VALUES (?,?,?) ON CONFLICT(target_id,profile_id) DO UPDATE SET files=excluded.files",params![id,profile,Value::Object(stored).to_string()])?;
    Ok(())
}

/// Drops the target's own plugin files, so it shows the profile's again.
pub fn reset_plugins(connection: &Connection, id: &str, profile: &str) -> Result<()> {
    connection.execute(
        r#"UPDATE launch_target_profiles SET files=json_remove(files,'$."plugins.txt"','$."loadorder.txt"','$."lockedorder.txt"','$."archives.txt"','$._modbox_plugin_validation') WHERE target_id=? AND profile_id=?"#,
        [id, profile],
    )?;
    Ok(())
}

/// Saves a target-local FO4 INI and returns the stored text.
#[allow(clippy::too_many_arguments)]
pub fn save_ini(
    connection: &Connection,
    base: &dyn LibraryBase,
    id: &str,
    profile: &str,
    name: &str,
    content: &str,
    expected: &Value,
    op: &Op,
) -> Result<String> {
    if preferences(connection, id)?["ini"] == "shared" {
        return Err(Error::invalid(
            "Shared manager INIs are read-only in target view. Select Original executables to edit the logical profile INI, or choose target-local INIs.",
        ));
    }
    let name = validate_ini(name, content)?;
    let name = INIS
        .iter()
        .copied()
        .find(|v| fold(v) == fold(&name))
        .ok_or_else(|| Error::invalid("Choose a supported target-local FO4 INI."))?;
    base.runtime_write_guard()?;
    connection.execute_batch("BEGIN IMMEDIATE")?;
    let current = profile_files_row(connection, profile, "This local profile no longer exists.")?;
    let mut fields = files(connection, id, profile, &current)?;
    if fields[name] != *expected {
        return Err(Error::invalid(
            "Target profile configuration changed after review.",
        ));
    }
    let mut backups = encoding::parse_json(fields["_modbox_ini_backup"].as_str().unwrap_or("{}"))?;
    backups[name] = fields.get(name).cloned().unwrap_or(json!(""));
    fields["_modbox_ini_backup"] = encoding::encode(&backups, true, true).into();
    fields[name] = content.into();
    let minimal = encoding::parse_json(fields["_modbox_minimal_inis"].as_str().unwrap_or("[]"))?;
    let minimal = minimal
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid minimal INI metadata."))?;
    let mut backup_minimal = encoding::parse_json(
        fields["_modbox_ini_backup_minimal"]
            .as_str()
            .unwrap_or("{}"),
    )?;
    backup_minimal[name] = minimal.iter().any(|v| v == name).into();
    fields["_modbox_ini_backup_minimal"] = encoding::encode(&backup_minimal, true, true).into();
    let minimal: Vec<_> = minimal
        .iter()
        .filter(|v| fold(v.as_str().unwrap_or_default()) != fold(name))
        .cloned()
        .collect();
    fields["_modbox_minimal_inis"] = encoding::encode(&json!(minimal), true, true).into();
    op.check()?;
    write_files(connection, id, profile, &fields)?;
    op.hit("target_profiles.save_ini")?;
    op.check()?;
    base.runtime_write_guard()?;
    Ok(content.into())
}

/// Every Fallout 4 logical profile with the target's file metadata applied.
pub fn profiles(connection: &Connection, id: &str) -> Result<Vec<Value>> {
    begin_read(connection)?;
    let mut result = Vec::new();
    for mut row in records(
        connection,
        "SELECT * FROM profiles ORDER BY name COLLATE NOCASE,id",
        [],
    )? {
        let base = encoding::parse_json(text(&row, "files"))?;
        if fo4_profile(&base) {
            row["files"] = files(connection, id, text(&row, "id"), &base)?;
            result.push(row);
        }
    }
    Ok(result)
}

pub fn save_namespace(connection: &Connection, id: &str, profile: &str) -> Result<String> {
    let profile = transaction_key(profile)?;
    Ok(if preferences(connection, id)?["saves"] == "shared" {
        profile
    } else {
        format!("{profile}_{id}")
    })
}

pub fn save_root(
    connection: &Connection,
    id: &str,
    profile: &str,
    base: &Path,
    root: &Path,
) -> Result<PathBuf> {
    let profile = transaction_key(profile)?;
    let owner = if preferences(connection, id)?["saves"] == "shared" {
        base
    } else {
        root
    };
    Ok(owner.join("runtime/profiles").join(profile).join("saves"))
}

fn configuration(
    connection: &Connection,
    files: &Value,
    target: &Value,
    variants: &Value,
) -> Result<Value> {
    let row = records(
        connection,
        "SELECT configuration FROM instances WHERE id=?",
        [text(files, "_modbox_instance_id")],
    )?;
    let mut value = row
        .first()
        .map(|v| encoding::parse_json(text(v, "configuration")))
        .unwrap_or_else(|| Ok(json!({})))?;
    if value.get("game").is_none() {
        value["game"] = json!({});
    }
    value["game"]["id"] = "fo4".into();
    value["game"]["gamepath"] = target["game_root"].clone();
    value["target"] = target.clone();
    value["target_sources"] = variants.clone();
    Ok(value)
}

fn f4se_baseline(target: &Value) -> bool {
    target["f4se"]["managed"].as_bool().unwrap_or_default()
        && !text(&target["f4se"], "data").is_empty()
}

pub fn signature(connection: &Connection, id: &str, profile: &str) -> Result<String> {
    let base = profile_files_row(connection, profile, "Select a local profile first.")?;
    let files = files(connection, id, profile, &base)?;
    let target = target_value(connection, id)?;
    let variants = crate::target_sources::sources(connection, id)?;
    let records = records(
        connection,
        "SELECT m.id,m.source,e.priority,e.enabled,m.kind FROM mods m JOIN entries e ON e.mod_id=m.id WHERE e.profile_id=? AND m.kind!='foreign' ORDER BY e.priority,m.id",
        [profile],
    )?;
    let mut rows = Vec::new();
    for row in records {
        let variant = &variants[text(&row, "id")];
        let source = text(variant, "source");
        let enabled = variant["enabled"]
            .as_bool()
            .map(|v| json!(if v { 1 } else { 0 }))
            .unwrap_or_else(|| row["enabled"].clone());
        rows.push(json!([
            row["id"],
            if source.is_empty() {
                &row["source"]
            } else {
                &variant["source"]
            },
            row["priority"],
            enabled,
            if source.is_empty() {
                text(&row, "kind")
            } else {
                "reference"
            }
        ]));
    }
    if f4se_baseline(&target) {
        rows.insert(
            0,
            json!([
                format!("f4se-target-{id}"),
                target["f4se"]["data"],
                -1,
                1,
                "reference"
            ]),
        );
    }
    let config = configuration(connection, &files, &target, &variants)?;
    Ok(encoding::digest(
        &json!([files, rows, config, crate::library::overlays(connection)?]),
        true,
        true,
    ))
}

/// `[profile record, mod rows, instance configuration]` plus the signature on request.
pub fn snapshot(
    connection: &Connection,
    id: &str,
    profile: &str,
    include_signature: bool,
) -> Result<Vec<Value>> {
    begin_read(connection)?;
    let mut record = records(connection, "SELECT * FROM profiles WHERE id=?", [profile])?
        .into_iter()
        .next()
        .ok_or_else(|| Error::invalid("Select an existing local profile first."))?;
    let base = encoding::parse_json(text(&record, "files"))?;
    let target = target_value(connection, id)?;
    let variants = crate::target_sources::sources(connection, id)?;
    record["files"] = files(connection, id, profile, &base)?;
    let mut rows: Vec<Value> = crate::library::raw_mod_rows(connection, profile)?
        .iter()
        .map(|row| crate::target_sources::effective(row, &variants[text(row, "id")]))
        .collect();
    let enabled =
        crate::library::effective(&rows, &crate::library::overlays(connection)?, profile, id);
    for (row, value) in rows.iter_mut().zip(enabled) {
        row["enabled"] = value.into();
    }
    if f4se_baseline(&target) {
        rows.insert(0,json!({"id":format!("f4se-target-{id}"),"name":"F4SE target scripts","source":target["f4se"]["data"],"kind":"reference","version":text(&target["f4se"],"version"),"category":"","notes":"Target runtime baseline","tags":"","priority":-1,"enabled":true,"group":"","nexus_game":"","nexus_mod_id":0,"nexus_file_id":0,"categories":[]}));
    }
    let config = configuration(connection, &base, &target, &variants)?;
    let mut result = vec![record, json!(rows), config];
    if include_signature {
        result.push(signature(connection, id, profile)?.into());
    }
    Ok(result)
}
