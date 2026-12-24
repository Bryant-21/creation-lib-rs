use crate::db::records;
use crate::encoding;
use crate::error::{Error, Result};
use crate::executables::{resolve, text};
use crate::library_view::LibraryBase;
use crate::op::Op;
use crate::reference_sources::{DirectoryIdentity, directory, inventory, within};
use crate::target_profiles;
use crate::target_settings::targets;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceReview {
    pub library_id: String,
    pub target_id: String,
    pub profile_id: String,
    pub mod_id: String,
    pub name: Value,
    pub shared_source: Value,
    pub record: Value,
    pub expected: String,
    pub identity: Vec<u64>,
    pub inventory: String,
    pub files: usize,
    pub bytes: u64,
}

fn invalid_file_id(file: &Value) -> bool {
    !file.is_null() && file.as_u64().is_none_or(|v| v >= 1_000_000_000_000)
}

/// Per-mod override records of one target, keyed by mod id.
pub fn sources(connection: &Connection, target: &str) -> Result<Value> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='launch_target_mod_sources' AND type='table')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(json!({}));
    }
    let mut result = json!({});
    for row in records(
        connection,
        "SELECT mod_id,record FROM launch_target_mod_sources WHERE target_id=? ORDER BY mod_id LIMIT 50001",
        [target],
    )? {
        let value = encoding::parse_json(text(&row, "record"))?;
        let keys = value
            .as_object()
            .map(|v| v.keys().map(String::as_str).collect::<BTreeSet<_>>())
            .unwrap_or_default();
        let basic: BTreeSet<_> = ["source", "version", "enabled"].into_iter().collect();
        let extended: BTreeSet<_> = [
            "source",
            "version",
            "enabled",
            "nexus_file_id",
            "nexus_game",
            "nexus_mod_id",
        ]
        .into_iter()
        .collect();
        if (keys != basic && keys != extended)
            || !value["source"].is_string()
            || (!text(&value, "source").is_empty()
                && !Path::new(text(&value, "source")).is_absolute())
            || !value["version"].is_string()
            || text(&value, "version").chars().count() > 200
            || !(value["enabled"].is_null() || value["enabled"].is_boolean())
        {
            return Err(Error::invalid("Target mod source metadata is invalid."));
        }
        if value.get("nexus_file_id").is_some() {
            let file = &value["nexus_file_id"];
            if invalid_file_id(file)
                || !value["nexus_game"].is_string()
                || !(value["nexus_mod_id"].is_i64() || value["nexus_mod_id"].is_u64())
                || (file.as_u64().unwrap_or_default() != 0
                    && (text(&value, "nexus_game").is_empty()
                        || !value["nexus_mod_id"]
                            .as_u64()
                            .is_some_and(|v| v > 0 && v < 1_000_000_000_000)))
            {
                return Err(Error::invalid("Target Nexus file identity is invalid."));
            }
        }
        result[text(&row, "mod_id")] = value;
    }
    if result.as_object().unwrap().len() > 50000 {
        return Err(Error::invalid(
            "Target source overrides exceed the 50,000-mod limit.",
        ));
    }
    Ok(result)
}

/// A shared mod row with the target's override applied.
pub fn effective(row: &Value, value: &Value) -> Value {
    let mut row = row.clone();
    if value.is_null() || value.as_object().is_some_and(|v| v.is_empty()) {
        return row;
    }
    if !value["enabled"].is_null() {
        row["enabled"] = value["enabled"].clone();
    }
    let source = text(value, "source");
    let file = &value["nexus_file_id"];
    row["nexus_file_id"] = if file.is_null() {
        if source.is_empty() {
            row["nexus_file_id"].clone()
        } else {
            json!(0)
        }
    } else if file.as_u64().unwrap_or_default() != 0
        && (value["nexus_game"] != row["nexus_game"]
            || value["nexus_mod_id"] != row["nexus_mod_id"])
    {
        json!(0)
    } else {
        file.clone()
    };
    if !source.is_empty() {
        row["source"] = source.into();
        row["kind"] = "reference".into();
        row["version"] = if text(value, "version").is_empty() {
            json!("Target source")
        } else {
            value["version"].clone()
        };
    } else if !text(value, "version").is_empty() {
        row["version"] = value["version"].clone();
    }
    row
}

fn state(connection: &Connection, target_id: &str, profile: &str, id: &str) -> Result<Value> {
    let target = targets(connection)?
        .into_iter()
        .find(|v| v.id == target_id);
    let row = records(
        connection,
        "SELECT m.* FROM mods m JOIN entries e ON m.id=e.mod_id WHERE e.profile_id=? AND m.id=?",
        params![profile, id],
    )?
    .into_iter()
    .next();
    let message = || Error::invalid("Choose a real mod in this profile and an active FO4 target.");
    let target = target.ok_or_else(message)?;
    let row = row
        .filter(|v| !matches!(text(v, "kind"), "separator" | "foreign"))
        .ok_or_else(message)?;
    let links: Vec<_> = records(
        connection,
        "SELECT * FROM entries WHERE mod_id=? ORDER BY profile_id",
        [id],
    )?
    .iter()
    .map(|v| {
        json!([
            v["profile_id"],
            v["mod_id"],
            v["priority"],
            v["enabled"],
            v["group_name"]
        ])
    })
    .collect();
    Ok(json!([
        target,
        row,
        links,
        sources(connection, target_id)?[id]
    ]))
}

fn source(
    connection: &Connection,
    base: &dyn LibraryBase,
    raw: &str,
) -> Result<(PathBuf, DirectoryIdentity)> {
    let (root, identity) = directory(base, raw)?;
    let mut games: Vec<String> = targets(connection)?
        .iter()
        .map(|v| v.game_root.clone())
        .collect();
    for row in records(connection, "SELECT configuration FROM instances", [])? {
        let config = encoding::parse_json(text(&row, "configuration"))?;
        games.push(text(&config["game"], "gamepath").into());
    }
    for game in games {
        if game.is_empty() || !Path::new(&game).is_absolute() {
            continue;
        }
        let game = resolve(Path::new(&game))?;
        if within(&root, &game) || within(&game, &root) {
            return Err(Error::invalid(
                "A target source cannot contain or reside inside a game folder.",
            ));
        }
    }
    Ok((root, identity))
}

pub fn review(
    connection: &Connection,
    base: &dyn LibraryBase,
    target: &str,
    profile: &str,
    id: &str,
    request: &Value,
    op: &Op,
) -> Result<SourceReview> {
    let enabled = &request["enabled"];
    let version = text(request, "version");
    if !(enabled.is_boolean() || enabled.is_null())
        || !request["version"].is_string()
        || version.chars().count() > 200
        || version.chars().any(|c| c < ' ')
    {
        return Err(Error::invalid(
            "Use a short version label and an explicit shared/enabled/disabled choice.",
        ));
    }
    let state = state(connection, target, profile, id)?;
    let reset = request["reset"].as_bool().unwrap_or(false);
    let mut record = if reset {
        json!({})
    } else {
        json!({"source":text(request,"source").trim(),"version":version.trim(),"enabled":enabled})
    };
    let provided = request.get("nexus_file_id").is_some();
    if !reset && provided {
        let file = &request["nexus_file_id"];
        if invalid_file_id(file) {
            return Err(Error::invalid(
                "Use a positive Nexus file ID, 0 for unknown, or leave it blank to inherit.",
            ));
        }
        let game = &state[1]["nexus_game"];
        let mod_id = &state[1]["nexus_mod_id"];
        if file.as_u64().unwrap_or_default() != 0 {
            crate::nexus::mod_identity(game.as_str().unwrap_or_default(), mod_id)?;
        }
        record["nexus_file_id"] = file.clone();
        record["nexus_game"] = game.clone();
        record["nexus_mod_id"] = mod_id.clone();
    }
    let mut identity = vec![];
    let mut signature = String::new();
    let (mut count, mut size) = (0, 0);
    if !reset && !text(&record, "source").is_empty() {
        let (root, stamp) = source(connection, base, text(&record, "source"))?;
        identity = vec![stamp.0, stamp.1];
        record["source"] = root.to_string_lossy().into_owned().into();
        (count, size, signature) = inventory(&root, op, true)?;
        if source(connection, base, text(&record, "source"))?.1 != stamp {
            return Err(Error::invalid(
                "Target source directory changed while reviewing it.",
            ));
        }
    } else if !reset && !provided && (!text(&record, "version").is_empty() || enabled.is_null()) {
        return Err(Error::invalid(
            "Choose a variant folder, an explicit enable override, or reset to shared defaults.",
        ));
    }
    op.check()?;
    Ok(SourceReview {
        library_id: base.id().into(),
        target_id: target.into(),
        profile_id: profile.into(),
        mod_id: id.into(),
        name: state[1]["name"].clone(),
        shared_source: state[1]["source"].clone(),
        record,
        expected: encoding::digest(&state, false, false),
        identity,
        inventory: signature,
        files: count,
        bytes: size,
    })
}

fn tables(connection: &Connection) -> Result<()> {
    Ok(connection.execute_batch("CREATE TABLE IF NOT EXISTS launch_target_mod_sources(target_id TEXT NOT NULL,mod_id TEXT NOT NULL,record TEXT NOT NULL,PRIMARY KEY(target_id,mod_id))")?)
}

fn upsert(connection: &Connection, target: &str, id: &str, record: &Value) -> Result<()> {
    connection.execute("INSERT INTO launch_target_mod_sources VALUES (?,?,?) ON CONFLICT(target_id,mod_id) DO UPDATE SET record=excluded.record",params![target,id,record.to_string()])?;
    Ok(())
}

fn rows(connection: &Connection, target: &str, profile: &str) -> Result<Vec<Value>> {
    let variants = sources(connection, target)?;
    Ok(crate::library::raw_mod_rows(connection, profile)?
        .iter()
        .map(|row| effective(row, &variants[text(row, "id")]))
        .collect())
}

/// The target's own on/off choices for the profile's mods, by mod id.
pub fn switches(connection: &Connection, target: &str, profile: &str) -> Result<Value> {
    let current = sources(connection, target)?;
    let mut result = json!({});
    for row in crate::organization::entries(connection, profile)? {
        let enabled = &current[text(&row, "mod_id")]["enabled"];
        if !enabled.is_null() {
            result[text(&row, "mod_id")] = enabled.clone();
        }
    }
    Ok(result)
}

/// Sets those choices to `switches`: a mod it leaves out follows the profile again. The target's own
/// folder, version and Nexus file of a mod stay. Plugin files are the caller's to update.
pub fn replace_switches(connection: &Connection, target: &str, profile: &str, switches: &Value) -> Result<()> {
    let current = sources(connection, target)?;
    tables(connection)?;
    for row in crate::organization::entries(connection, profile)? {
        let id = text(&row, "mod_id");
        if current[id]["enabled"] == switches[id] {
            continue;
        }
        let mut record = current.get(id).cloned().unwrap_or_else(|| json!({"source":"","version":""}));
        record["enabled"] = switches[id].clone();
        if record == json!({"source":"","version":"","enabled":null}) {
            connection.execute(
                "DELETE FROM launch_target_mod_sources WHERE target_id=? AND mod_id=?",
                params![target, id],
            )?;
        } else {
            upsert(connection, target, id, &record)?;
        }
    }
    Ok(())
}

/// Brings the target's own plugin files in line with the mods switched since `before`, as
/// `organization::sync_plugins` does for the profile.
fn sync_plugins(connection: &Connection, target: &str, profile: &str, before: &[Value]) -> Result<()> {
    let toggled: Vec<(String, bool)> = rows(connection, target, profile)?
        .iter()
        .zip(before)
        .filter(|(now, was)| now["enabled"] != was["enabled"])
        .map(|(now, _)| (text(now, "source").to_owned(), now["enabled"] == true))
        .collect();
    toggle(connection, target, profile, &toggled)
}

/// Carries mods switched in the profile (id and new state) into the targets that keep their own
/// plugin files, except where a target has its own on/off choice for the mod.
pub fn follow_profile(connection: &Connection, profile: &str, switched: &[(String, bool)]) -> Result<()> {
    for target in targets(connection)? {
        let own: bool = connection.query_row(
            r#"SELECT EXISTS(SELECT 1 FROM launch_target_profiles WHERE target_id=? AND profile_id=? AND json_extract(files,'$."plugins.txt"') IS NOT NULL)"#,
            [&target.id, profile],
            |r| r.get(0),
        )?;
        if !own {
            continue;
        }
        let choices = sources(connection, &target.id)?;
        let toggled: Vec<(String, bool)> = rows(connection, &target.id, profile)?
            .iter()
            .filter(|row| choices[text(row, "id")]["enabled"].is_null())
            .filter_map(|row| {
                let (_, now) = switched.iter().find(|(id, _)| id == text(row, "id"))?;
                Some((text(row, "source").to_owned(), *now))
            })
            .collect();
        toggle(connection, &target.id, profile, &toggled)?;
    }
    Ok(())
}

fn toggle(connection: &Connection, target: &str, profile: &str, toggled: &[(String, bool)]) -> Result<()> {
    if toggled.is_empty() {
        return Ok(());
    }
    let stored: String =
        connection.query_row("SELECT files FROM profiles WHERE id=?", [profile], |r| r.get(0))?;
    let mut files =
        target_profiles::files(connection, target, profile, &encoding::parse_json(&stored)?)?;
    crate::organization::toggle_plugins(&mut files, toggled)?;
    target_profiles::write_files(connection, target, profile, &files)
}

fn inputs_unchanged(
    connection: &Connection,
    base: &dyn LibraryBase,
    plan: &SourceReview,
    op: &Op,
) -> Result<()> {
    if !text(&plan.record, "source").is_empty() {
        let (root, identity) = source(connection, base, text(&plan.record, "source"))?;
        if vec![identity.0, identity.1] != plan.identity
            || inventory(&root, op, true)?.2 != plan.inventory
        {
            return Err(Error::invalid("Target variant files changed after review."));
        }
    }
    Ok(())
}

pub fn apply(
    connection: &Connection,
    base: &dyn LibraryBase,
    plan: &SourceReview,
    accept: bool,
    op: &Op,
) -> Result<String> {
    if plan.library_id != base.id() || (!text(&plan.record, "source").is_empty() && !accept) {
        return Err(Error::invalid(
            "Confirm that the selected folder is the intended version of this same mod for this target.",
        ));
    }
    base.runtime_write_guard()?;
    inputs_unchanged(connection, base, plan, op)?;
    connection.execute_batch("BEGIN IMMEDIATE")?;
    let (target, id) = (&plan.target_id, &plan.mod_id);
    if encoding::digest(
        &state(connection, target, &plan.profile_id, id)?,
        false,
        false,
    ) != plan.expected
    {
        return Err(Error::invalid(
            "Target/shared mod context changed after source review.",
        ));
    }
    op.check()?;
    let before = rows(connection, target, &plan.profile_id)?;
    tables(connection)?;
    if plan.record.as_object().is_some_and(|v| !v.is_empty()) {
        upsert(connection, target, id, &plan.record)?;
    } else {
        connection.execute(
            "DELETE FROM launch_target_mod_sources WHERE target_id=? AND mod_id=?",
            params![target, id],
        )?;
    }
    sync_plugins(connection, target, &plan.profile_id, &before)?;
    op.hit("target_sources.apply")?;
    op.check()?;
    inputs_unchanged(connection, base, plan, op)?;
    base.runtime_write_guard()?;
    Ok(id.clone())
}

pub fn set_enabled(
    connection: &Connection,
    base: &dyn LibraryBase,
    target: &str,
    profile: &str,
    selected: &[String],
    enabled: bool,
    op: &Op,
) -> Result<()> {
    let selected: BTreeSet<&str> = selected.iter().map(String::as_str).collect();
    if selected.is_empty() || selected.len() > 50000 {
        return Err(Error::invalid("Select a bounded mod block."));
    }
    base.runtime_write_guard()?;
    connection.execute_batch("BEGIN IMMEDIATE")?;
    if !targets(connection)?.iter().any(|v| v.id == target) {
        return Err(Error::invalid("Select an active target."));
    }
    let allowed = records(
        connection,
        "SELECT m.id FROM mods m JOIN entries e ON e.mod_id=m.id WHERE e.profile_id=? AND m.kind NOT IN ('separator','foreign')",
        [profile],
    )?;
    let allowed: BTreeSet<_> = allowed.iter().map(|v| text(v, "id")).collect();
    if !selected.is_subset(&allowed) {
        return Err(Error::invalid("Selected target/profile mods changed."));
    }
    let current = sources(connection, target)?;
    let before = rows(connection, target, profile)?;
    tables(connection)?;
    for id in selected {
        op.check()?;
        let mut record = current
            .get(id)
            .cloned()
            .unwrap_or_else(|| json!({"source":"","version":""}));
        record["enabled"] = enabled.into();
        upsert(connection, target, id, &record)?;
    }
    sync_plugins(connection, target, profile, &before)?;
    op.hit("target_sources.set_enabled")?;
    op.check()?;
    base.runtime_write_guard()
}
