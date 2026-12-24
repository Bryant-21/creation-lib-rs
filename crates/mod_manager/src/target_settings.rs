use crate::db::records;
use crate::encoding;
use crate::error::{Error, Result};
use crate::executables::{Executable, definition, file_signature, identity, text};
use crate::fs::{reject_links, windows_arguments};
use crate::keys::transaction_key;
use crate::library_view::LibraryBase;
use crate::op::Op;
use crate::text::fold;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub type Signature = (u64, u64, u64, i64);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreferencesReview {
    pub library_id: String,
    pub target_id: String,
    pub profile_id: String,
    pub record: Value,
    pub expected: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionsReview {
    pub library_id: String,
    pub target_id: String,
    pub arguments: String,
    pub expected: String,
    pub inputs: Vec<(String, Signature)>,
}

fn table_exists(connection: &Connection, name: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name=? AND type='table')",
        [name],
        |r| r.get(0),
    )?)
}

/// A launch target record. `defaults` and `f4se` stay open data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub id: String,
    pub name: String,
    pub game_root: String,
    pub binary: String,
    pub working_directory: String,
    pub arguments: String,
    pub defaults: Value,
    #[serde(default = "empty_object")]
    pub f4se: Value,
}

fn empty_object() -> Value {
    json!({})
}

impl Target {
    /// The bootstrap executable definition derived from the target.
    pub fn executable(&self) -> Executable {
        Executable {
            id: identity(&format!("{}/executable", self.id)),
            title: self.name.clone(),
            binary: self.binary.clone(),
            arguments: self.arguments.clone(),
            working_directory: self.working_directory.clone(),
            steam_app_id: "377160".into(),
            ..Default::default()
        }
    }

    pub fn managed(&self) -> bool {
        self.f4se["managed"].as_bool().unwrap_or(false)
    }

    /// Python truthiness of `f4se["root_setup"]`: a game-root setup is recorded for this target.
    pub fn root_setup(&self) -> bool {
        match &self.f4se["root_setup"] {
            Value::Null => false,
            Value::Bool(v) => *v,
            Value::String(v) => !v.is_empty(),
            Value::Object(v) => !v.is_empty(),
            Value::Array(v) => !v.is_empty(),
            Value::Number(v) => v.as_f64() != Some(0.0),
        }
    }
}

pub fn targets(connection: &Connection) -> Result<Vec<Target>> {
    if !table_exists(connection, "launch_targets")? {
        return Ok(vec![]);
    }
    let mut result = vec![];
    for row in records(
        connection,
        "SELECT id,record FROM launch_targets ORDER BY name COLLATE NOCASE,id LIMIT 33",
        [],
    )? {
        let mut value = encoding::parse_json(text(&row, "record"))?;
        if transaction_key(text(&value, "id"))? != text(&row, "id")
            || text(&value, "name").chars().count() > 200
            || !value["defaults"].is_object()
        {
            return Err(Error::invalid("Launch target metadata is invalid."));
        }
        if value.get("f4se").is_none() {
            value["f4se"] = json!({});
        }
        result.push(
            serde_json::from_value(value)
                .map_err(|_| Error::invalid("Launch target metadata is invalid."))?,
        );
    }
    if result.len() > 32 {
        return Err(Error::invalid(
            "Launch target metadata exceeds its 32-target limit.",
        ));
    }
    Ok(result)
}

fn target(connection: &Connection, id: &str, message: &str) -> Result<Target> {
    targets(connection)?
        .into_iter()
        .find(|v| v.id == id)
        .ok_or_else(|| Error::invalid(message))
}

pub fn valid_scopes(value: &Value) -> bool {
    value.as_object().is_some_and(|v| {
        v.len() == 2
            && ["ini", "saves"].iter().all(|key| {
                matches!(
                    v.get(*key).and_then(Value::as_str),
                    Some("target" | "shared")
                )
            })
    })
}

pub fn preferences(connection: &Connection, id: &str) -> Result<Value> {
    let mut value = json!({"ini":"target","saves":"target"});
    if table_exists(connection, "launch_target_preferences")?
        && let Some(row) = records(
            connection,
            "SELECT record FROM launch_target_preferences WHERE target_id=?",
            [id],
        )?
        .first()
    {
        value = encoding::parse_json(text(row, "record"))?;
    }
    if !valid_scopes(&value) {
        return Err(Error::invalid(
            "Target INI/save preferences contain unsupported scopes.",
        ));
    }
    Ok(value)
}

/// Python `int(text, 0)`: sign, `0x`/`0o`/`0b` prefixes, single underscores between digits.
fn python_int(raw: &str) -> Option<i128> {
    let raw = raw.trim();
    let (negative, body) = match raw.as_bytes().first()? {
        b'-' => (true, &raw[1..]),
        b'+' => (false, &raw[1..]),
        _ => (false, raw),
    };
    let lower = body.to_ascii_lowercase();
    let (radix, digits) = match lower.get(..2) {
        Some("0x") => (16, &lower[2..]),
        Some("0o") => (8, &lower[2..]),
        Some("0b") => (2, &lower[2..]),
        _ => (10, lower.as_str()),
    };
    let digits = if radix == 10 {
        digits
    } else {
        digits.strip_prefix('_').unwrap_or(digits)
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || (radix == 10
            && digits.len() > 1
            && digits.starts_with('0')
            && !digits.trim_matches(['0', '_']).is_empty())
    {
        return None;
    }
    let value = i128::from_str_radix(&digits.replace('_', ""), radix).ok()?;
    Some(if negative { -value } else { value })
}

pub fn validate_arguments(arguments: &str) -> Result<String> {
    if arguments.chars().count() > 32700 {
        return Err(Error::invalid(
            "Target arguments exceed the bounded command-line limit.",
        ));
    }
    let tokens = windows_arguments(arguments)?;
    let mut seen = BTreeSet::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = fold(&tokens[index]);
        if !seen.insert(token.clone()) {
            return Err(Error::invalid(
                "Use each target launch option at most once.",
            ));
        }
        let next = tokens.get(index + 1);
        if matches!(token.as_str(), "-v" | "-waitforclose") {
            index += 1;
        } else if token == "-priority"
            && next.is_some_and(|v| {
                ["above_normal", "below_normal", "normal", "idle", "high"]
                    .contains(&v.to_lowercase().as_str())
            })
        {
            index += 2;
        } else if token == "-affinity"
            && let Some(mask) = next
        {
            let value = python_int(mask).ok_or_else(|| {
                Error::invalid("Affinity must be a positive decimal or 0x-prefixed mask.")
            })?;
            if !(1..=i64::MAX as i128).contains(&value) {
                return Err(Error::invalid(
                    "Affinity mask must fit a positive signed 64-bit value.",
                ));
            }
            index += 2;
        } else {
            return Err(Error::invalid(
                "Supported target options: -v, -waitforclose, -priority above_normal/below_normal/normal/idle/high, -affinity <positive mask>. Other bootstrap/Steam/editor/debugger overrides are blocked.",
            ));
        }
    }
    Ok(arguments.into())
}

pub fn options(connection: &Connection, id: &str) -> Result<Value> {
    let target = target(connection, id, "Select an active FO4 target first.")?;
    let mut arguments = target.arguments.clone();
    if table_exists(connection, "launch_target_options")?
        && let Some(row) = records(
            connection,
            "SELECT arguments FROM launch_target_options WHERE target_id=?",
            [id],
        )?
        .first()
    {
        arguments = validate_arguments(text(row, "arguments"))?;
    }
    Ok(json!({"arguments":arguments}))
}

fn options_state(connection: &Connection, id: &str) -> Result<Value> {
    Ok(json!([
        target(connection, id, "This target no longer exists.")?,
        options(connection, id)?
    ]))
}

fn preferences_state(connection: &Connection, id: &str, profile: &str) -> Result<Value> {
    let target = target(
        connection,
        id,
        "Choose an active target and logical profile.",
    )?;
    let profile_rows = records(
        connection,
        "SELECT files FROM profiles WHERE id=?",
        [profile],
    )?;
    let profile_row = profile_rows
        .first()
        .ok_or_else(|| Error::invalid("Choose an active target and logical profile."))?;
    let overlay = records(
        connection,
        "SELECT files FROM launch_target_profiles WHERE target_id=? AND profile_id=?",
        params![id, profile],
    )?;
    Ok(json!([
        target,
        preferences(connection, id)?,
        profile_row["files"],
        overlay.first().map(|r| r["files"].clone())
    ]))
}

pub fn review_preferences(
    connection: &Connection,
    base: &dyn LibraryBase,
    id: &str,
    profile: &str,
    record: &Value,
    op: &Op,
) -> Result<PreferencesReview> {
    if !valid_scopes(record) {
        return Err(Error::invalid(
            "Choose target-local or manager-shared state.",
        ));
    }
    let state = preferences_state(connection, id, profile)?;
    let expected = encoding::digest(&state, false, false);
    op.check()?;
    Ok(PreferencesReview {
        library_id: base.id().into(),
        target_id: id.into(),
        profile_id: profile.into(),
        record: record.clone(),
        expected,
    })
}

pub fn review_options(
    connection: &Connection,
    base: &dyn LibraryBase,
    id: &str,
    arguments: &str,
    op: &Op,
) -> Result<OptionsReview> {
    validate_arguments(arguments)?;
    let state = options_state(connection, id)?;
    let expected = encoding::digest(&state, false, false);
    op.check()?;
    let target = &state[0];
    definition(Executable {
        id: identity(&format!("{id}/executable")),
        title: text(target, "name").into(),
        binary: text(target, "binary").into(),
        arguments: arguments.into(),
        working_directory: text(target, "working_directory").into(),
        steam_app_id: "377160".into(),
        ..Default::default()
    })?;
    let game = PathBuf::from(text(target, "game_root")).join("Fallout4.exe");
    let paths = BTreeSet::from([
        text(target, "binary").to_string(),
        game.to_string_lossy().into_owned(),
    ]);
    let mut inputs = vec![];
    for path in paths {
        reject_links(Path::new(&path))?;
        let stamp = file_signature(Path::new(&path))?;
        inputs.push((path, stamp));
    }
    op.check()?;
    Ok(OptionsReview {
        library_id: base.id().into(),
        target_id: id.into(),
        arguments: arguments.into(),
        expected,
        inputs,
    })
}

fn inputs_unchanged(inputs: &[(String, Signature)]) -> Result<()> {
    for (path, stamp) in inputs {
        let path = Path::new(path);
        reject_links(path)?;
        if file_signature(path)? != *stamp {
            return Err(Error::invalid(
                "Target executable changed after arguments review.",
            ));
        }
    }
    Ok(())
}

pub fn apply_preferences(
    connection: &Connection,
    base: &dyn LibraryBase,
    plan: &PreferencesReview,
    op: &Op,
) -> Result<String> {
    if plan.library_id != base.id() {
        return Err(Error::invalid("Library changed after preference review."));
    }
    base.runtime_write_guard()?;
    connection.execute_batch("BEGIN IMMEDIATE")?;
    let state = preferences_state(connection, &plan.target_id, &plan.profile_id)?;
    if encoding::digest(&state, false, false) != plan.expected {
        return Err(Error::invalid(
            "Target/profile preferences changed after review.",
        ));
    }
    if !valid_scopes(&plan.record) {
        return Err(Error::invalid("Unsupported preference scope."));
    }
    connection.execute_batch("CREATE TABLE IF NOT EXISTS launch_target_preferences(target_id TEXT PRIMARY KEY,record TEXT NOT NULL)")?;
    connection.execute("INSERT INTO launch_target_preferences VALUES (?,?) ON CONFLICT(target_id) DO UPDATE SET record=excluded.record",params![plan.target_id,encoding::encode(&plan.record,true,true)])?;
    op.hit("target_settings.apply")?;
    op.check()?;
    base.runtime_write_guard()?;
    Ok(plan.target_id.clone())
}

pub fn apply_options(
    connection: &Connection,
    base: &dyn LibraryBase,
    plan: &OptionsReview,
    op: &Op,
) -> Result<String> {
    if plan.library_id != base.id() {
        return Err(Error::invalid("Library changed after arguments review."));
    }
    base.runtime_write_guard()?;
    connection.execute_batch("BEGIN IMMEDIATE")?;
    if encoding::digest(&options_state(connection, &plan.target_id)?, false, false) != plan.expected
    {
        return Err(Error::invalid(
            "Target arguments/definition changed after review.",
        ));
    }
    let arguments = validate_arguments(&plan.arguments)?;
    inputs_unchanged(&plan.inputs)?;
    op.check()?;
    connection.execute_batch("CREATE TABLE IF NOT EXISTS launch_target_options(target_id TEXT PRIMARY KEY,arguments TEXT NOT NULL)")?;
    connection.execute("INSERT INTO launch_target_options VALUES (?,?) ON CONFLICT(target_id) DO UPDATE SET arguments=excluded.arguments",params![plan.target_id,arguments])?;
    op.hit("target_settings.apply")?;
    op.check()?;
    inputs_unchanged(&plan.inputs)?;
    base.runtime_write_guard()?;
    Ok(plan.target_id.clone())
}
