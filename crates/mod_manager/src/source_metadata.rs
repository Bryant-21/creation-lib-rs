use crate::db::records;
use crate::error::{Error, Result};
use crate::fs::{fingerprint, reject_links};
use crate::ini::{Ini, IniOptions};
use crate::library_runtime::Library;
use crate::op::Op;
use crate::text::{field as text, fold};
use crate::{categories, encoding, executables, metadata, mo2_inspection};
use rusqlite::{Connection, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

pub const LIMIT: usize = 1024 * 1024;
pub const LABELS: [(&str, &str); 5] = [
    ("version", "Version"),
    ("notes", "Notes"),
    ("tags", "Tags"),
    ("categories", "Categories"),
    ("nexus", "Nexus association"),
];
const FIELDS: [&str; 5] = ["version", "notes", "tags", "categories", "nexus"];
const COLUMNS: [&str; 8] = [
    "version",
    "notes",
    "tags",
    "category",
    "categories_json",
    "nexus_game",
    "nexus_mod_id",
    "nexus_file_id",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    pub current: Value,
    pub value: Value,
    pub issue: String,
    pub warning: String,
}

/// `(path, (device, file index, size, mtime_ns), sha256)` of a file the review read.
pub type Input = (String, (u64, u64, u64, i128), String);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Review {
    pub library_id: String,
    pub profile_id: String,
    pub mod_id: String,
    pub name: String,
    pub profiles: usize,
    pub source: String,
    pub expected: String,
    pub inputs: Vec<Input>,
    pub fields: Vec<Field>,
}

/// The referenced mod, its memberships and the category taxonomy: what a review is based on.
fn snapshot(conn: &Connection, profile: &str, id: &str) -> Result<Value> {
    let row = records(
        conn,
        "SELECT m.* FROM mods m JOIN entries e ON e.mod_id=m.id WHERE e.profile_id=? AND m.id=?",
        params![profile, id],
    )?
    .into_iter()
    .next()
    .filter(|v| v["kind"] == "external")
    .ok_or_else(|| Error::invalid("Choose a referenced mod in this local profile."))?;
    let memberships: Vec<_> = records(conn,"SELECT profile_id,priority,enabled,group_name FROM entries WHERE mod_id=? ORDER BY profile_id",[id])?
        .iter()
        .map(|v| json!([v["profile_id"], v["priority"], v["enabled"], v["group_name"]]))
        .collect();
    let taxonomy: Vec<_> = records(
        conn,
        "SELECT name,nexus_id FROM categories ORDER BY name COLLATE NOCASE",
        [],
    )?
    .iter()
    .map(|v| json!([v["name"], v["nexus_id"]]))
    .collect();
    Ok(json!({"mod":row,"memberships":memberships,"taxonomy":taxonomy}))
}

/// Text of an ordinary local file of at most 1 MiB that must not change while it is read.
fn file(path: &Path, op: &Op) -> Result<(String, Input)> {
    let path = std::path::absolute(path)?;
    if !executables::local_mod_target(&path)? {
        return Err(Error::invalid("Metadata must be an ordinary local file."));
    }
    reject_links(&path)?;
    let initial = fingerprint(&path)?;
    if !std::fs::metadata(&path)?.is_file() || initial.size > LIMIT as u64 {
        return Err(Error::invalid(
            "Metadata requires an ordinary file of at most 1 MiB.",
        ));
    }
    op.check()?;
    let mut bytes = Vec::new();
    std::fs::File::open(&path)?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    reject_links(&path)?;
    let current = fingerprint(&path)?;
    if bytes.len() > LIMIT || initial != current {
        return Err(Error::invalid(
            "Metadata changed during reading or exceeds 1 MiB. Review again.",
        ));
    }
    op.check()?;
    let decoded = crate::profile_state::decode(&bytes)?;
    Ok((
        decoded,
        (
            path.to_string_lossy().into_owned(),
            (current.device, current.index, current.size, current.mtime_ns),
            format!("{:x}", Sha256::digest(&bytes)),
        ),
    ))
}

/// A QSettings string value: `@ByteArray(...)`, quoting and C-style escapes.
fn scalar(raw: &str) -> Result<String> {
    let mut raw = raw.trim();
    if raw.starts_with("@ByteArray(") && raw.ends_with(')') {
        return Ok(mo2_inspection::qt_string(raw));
    }
    if raw.starts_with("@@") {
        raw = &raw[1..];
    } else if raw.starts_with('@') {
        return Err(Error::invalid(
            "This encoded QSettings value needs an unsupported Qt type decoder.",
        ));
    }
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        raw = &raw[1..raw.len() - 1];
    }
    let chars: Vec<_> = raw.chars().collect();
    let mut result = String::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        index += 1;
        if c != '\\' || index == chars.len() || chars[index] == '\n' {
            result.push(c);
            continue;
        }
        let token = chars[index];
        index += 1;
        if token == 'x' && chars.get(index).is_some_and(|c| c.is_ascii_hexdigit()) {
            let mut value = 0;
            let mut count = 0;
            while count < 4 && chars.get(index).is_some_and(|c| c.is_ascii_hexdigit()) {
                value = value * 16 + chars[index].to_digit(16).expect("hex digit");
                index += 1;
                count += 1;
            }
            result.push(
                char::from_u32(value)
                    .ok_or_else(|| Error::invalid("Metadata contains invalid Unicode."))?,
            );
        } else {
            result.push(match token {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                '"' => '"',
                '\\' => '\\',
                _ => {
                    return Err(Error::invalid(
                        "Metadata contains an unsupported QSettings escape.",
                    ));
                }
            });
        }
    }
    Ok(result)
}

fn identifier(raw: &str) -> Result<u64> {
    let value = scalar(raw)?;
    if value == "-1" {
        return Ok(0);
    }
    let range = || Error::invalid("Nexus IDs must be within the supported nonnegative integer range.");
    if value.is_empty() || value.len() > 10 || !value.bytes().all(|v| v.is_ascii_digit()) {
        return Err(range());
    }
    value.parse::<u64>().ok().filter(|v| *v <= 2_147_483_647).ok_or_else(range)
}

fn association(
    ini: &Ini,
    general: &BTreeMap<String, String>,
    old: &Value,
) -> Result<(Value, String)> {
    let id = identifier(
        general
            .get("modid")
            .ok_or_else(|| Error::invalid("Field is absent from source metadata; its local value is preserved."))?,
    )?;
    let domain = if let Some(raw) = general.get("gamename") {
        crate::nexus::game_domain(&scalar(raw)?)
    } else {
        text(old, "nexus_game").into()
    };
    if id != 0 && domain.is_empty() {
        return Err(Error::invalid(
            "A nonzero Nexus mod ID needs an explicit supported game context.",
        ));
    }
    if id != 0
        && fold(&scalar(general.get("repository").map_or("Nexus", String::as_str))?) != "nexus"
    {
        return Err(Error::invalid("This repository is not a Nexus association."));
    }
    let mut warning = String::new();
    let mut file_id = 0;
    if ini.has_section("installedFiles") {
        let installed = mo2_inspection::section(ini, "installedFiles");
        let count = identifier(installed.get("size").map_or("0", String::as_str))?;
        if count > 128 {
            return Err(Error::invalid(
                "Installed-file metadata exceeds its 128-association limit.",
            ));
        }
        for key in installed.keys() {
            if let Some((index, key)) = key.split_once('\\')
                && matches!(key, "modid" | "fileid")
                && !index.is_empty()
                && !index.starts_with('0')
                && index.bytes().all(|v| v.is_ascii_digit())
                && index.parse::<u64>().is_ok_and(|v| v > count)
            {
                return Err(Error::invalid(
                    "The installedFiles array differs from its declared size.",
                ));
            }
        }
        let mut pairs = BTreeSet::new();
        for index in 1..=count {
            let (Some(mod_id), Some(file)) = (
                installed.get(&format!("{index}\\modid")),
                installed.get(&format!("{index}\\fileid")),
            ) else {
                return Err(Error::invalid(
                    "The installedFiles array has an incomplete association.",
                ));
            };
            let pair = (identifier(mod_id)?, identifier(file)?);
            if pair.0 != 0 && pair.1 != 0 {
                pairs.insert(pair);
            }
        }
        if pairs.len() == 1 && pairs.first().is_some_and(|p| p.0 == id) {
            file_id = pairs.first().expect("one pair").1;
        } else if !pairs.is_empty() {
            warning = "Multiple or foreign installed-file identities cannot be represented by one file ID; it will be cleared.".into();
        }
    } else if let Some(raw) = general.get("fileid") {
        file_id = identifier(raw)?;
    }
    Ok((
        json!([domain, id, if id != 0 { file_id } else { 0 }]),
        warning,
    ))
}

/// MO2 `categories.dat` as `{id: name}`.
fn taxonomy(raw: &str) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for line in raw.lines().filter(|v| !v.trim().is_empty()) {
        let parts: Vec<_> = line.split('|').collect();
        let id = parts[0].trim();
        if parts.len() < 2
            || id.is_empty()
            || id.len() > 10
            || id.starts_with('0')
            || !id.bytes().all(|v| v.is_ascii_digit())
        {
            return Err(Error::invalid(
                "Category mapping needs MO2 categories.dat ID|name records.",
            ));
        }
        let name = categories::name(&json!(parts[1]))?;
        if values.get(id).is_some_and(|v| v != &name) {
            return Err(Error::invalid(
                "Category mapping contains conflicting duplicate IDs.",
            ));
        }
        values.insert(id.into(), name);
        if values.len() > 5000 {
            return Err(Error::invalid("Category mapping exceeds its 5,000-record limit."));
        }
    }
    Ok(values)
}

/// What a field reads besides its own entry.
struct Source<'a> {
    ini: &'a Ini,
    general: &'a BTreeMap<String, String>,
    old: &'a Value,
    mapping: &'a BTreeMap<String, String>,
    mapping_error: &'a str,
    /// Folded configured category name -> configured spelling.
    configured: &'a BTreeMap<String, String>,
}

fn field_value(name: &str, raw: &str, source: &Source<'_>) -> Result<(Value, String)> {
    let Source {
        ini,
        general,
        old,
        mapping,
        mapping_error,
        configured,
    } = source;
    let mut warning = String::new();
    let value = match name {
        "version" | "notes" => metadata::field_value(name, json!(scalar(raw)?))?,
        "tags" => {
            let content = scalar(raw)?;
            if content.chars().count() > 4096 || content.chars().any(|c| c < ' ') {
                return Err(Error::invalid(
                    "Tags allow 4,096 characters without control characters.",
                ));
            }
            json!(content)
        }
        "nexus" => {
            let (value, note) = association(ini, general, old)?;
            warning = note;
            value
        }
        _ => {
            let decoded = scalar(raw)?;
            let ids: Vec<_> = decoded
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty() && *v != "0")
                .collect();
            if !mapping_error.is_empty() {
                return Err(Error::invalid(*mapping_error));
            }
            let unknown: Vec<_> = ids
                .iter()
                .filter(|v| !mapping.contains_key(**v))
                .copied()
                .take(32)
                .collect();
            if !unknown.is_empty() {
                return Err(Error::invalid(format!(
                    "Choose categories.dat containing source category IDs: {}",
                    unknown.join(", ")
                )));
            }
            let names = categories::normalized(json!(
                ids.iter().map(|v| &mapping[*v]).collect::<Vec<_>>()
            ))?;
            json!(
                names
                    .iter()
                    .map(|v| configured.get(&fold(v)).unwrap_or(v))
                    .collect::<Vec<_>>()
            )
        }
    };
    Ok((value, warning))
}

pub fn review(
    library: &Library,
    profile: &str,
    id: &str,
    category_file: &str,
    op: &Op,
) -> Result<Review> {
    let state = library.db(|db| db.transaction(|tx| snapshot(tx, profile, id)))?;
    let old = &state["mod"];
    if text(old, "source").is_empty() {
        return Err(Error::invalid(
            "This reference has no available source folder. Relink it first.",
        ));
    }
    let (raw, stamp) = file(&PathBuf::from(text(old, "source")).join("meta.ini"), op)?;
    let mut inputs = vec![stamp];
    let ini = Ini::parse(&raw, IniOptions::read_string(true, false))
        .map_err(|e| Error::invalid(format!("Cannot parse source meta.ini: {e}")))?;
    if !ini.has_section("General") {
        return Err(Error::invalid("Source metadata needs a [General] section."));
    }
    let general = mo2_inspection::section(&ini, "General");
    let mut mapping = BTreeMap::new();
    let mut mapping_error = String::new();
    if !category_file.is_empty() {
        let (raw, stamp) = file(Path::new(category_file), op)?;
        inputs.push(stamp);
        match taxonomy(&raw) {
            Ok(value) => mapping = value,
            Err(Error::Invalid(message)) => mapping_error = message,
            Err(error) => return Err(error),
        }
    }
    let configured: BTreeMap<String, String> = state["taxonomy"]
        .as_array()
        .expect("taxonomy is an array")
        .iter()
        .filter_map(|v| v[0].as_str())
        .map(|name| (fold(name), name.to_string()))
        .collect();
    let current = json!({
        "version": old["version"],
        "notes": old["notes"],
        "tags": old["tags"],
        "categories": categories::memberships(text(old, "category"), text(old, "categories_json"))?,
        "nexus": [old["nexus_game"], old["nexus_mod_id"], old["nexus_file_id"]],
    });
    let source = Source {
        ini: &ini,
        general: &general,
        old,
        mapping: &mapping,
        mapping_error: &mapping_error,
        configured: &configured,
    };
    let mut fields = Vec::new();
    for name in FIELDS {
        op.check()?;
        let key = match name {
            "categories" => "category",
            "nexus" => "modid",
            name => name,
        };
        let result = general
            .get(key)
            .ok_or_else(|| {
                Error::invalid("Field is absent from source metadata; its local value is preserved.")
            })
            .and_then(|raw| field_value(name, raw, &source));
        let (value, issue, warning) = match result {
            Ok((value, warning)) => (value, String::new(), warning),
            Err(Error::Invalid(message)) => (current[name].clone(), message, String::new()),
            Err(error) => return Err(error),
        };
        fields.push(Field {
            name: name.into(),
            current: current[name].clone(),
            value,
            issue,
            warning,
        });
    }
    op.check()?;
    Ok(Review {
        library_id: library.id().into(),
        profile_id: profile.into(),
        mod_id: id.into(),
        name: text(old, "name").into(),
        profiles: state["memberships"].as_array().map_or(0, Vec::len),
        source: text(old, "source").into(),
        expected: encoding::digest(&state, false, false),
        inputs,
        fields,
    })
}

fn inputs_unchanged(plan: &Review, op: &Op, message: &str) -> Result<()> {
    for input in &plan.inputs {
        if file(Path::new(&input.0), op)?.1 != *input {
            return Err(Error::invalid(message));
        }
    }
    Ok(())
}

fn update(conn: &Connection, id: &str, changes: &Value) -> Result<()> {
    let changes = changes
        .as_object()
        .filter(|v| !v.is_empty() && v.keys().all(|k| COLUMNS.contains(&k.as_str())))
        .ok_or_else(|| Error::invalid("The metadata Undo record is invalid."))?;
    let assignments = changes
        .keys()
        .map(|v| format!("{v}=?"))
        .collect::<Vec<_>>()
        .join(",");
    let mut values = changes
        .values()
        .map(|v| match v {
            Value::String(v) => Ok(rusqlite::types::Value::Text(v.clone())),
            Value::Number(v) => v
                .as_i64()
                .map(rusqlite::types::Value::Integer)
                .ok_or_else(|| Error::invalid("Invalid metadata integer.")),
            _ => Err(Error::invalid("Invalid metadata value.")),
        })
        .collect::<Result<Vec<_>>>()?;
    values.push(rusqlite::types::Value::Text(id.into()));
    conn.execute(
        &format!("UPDATE mods SET {assignments} WHERE id=?"),
        params_from_iter(values),
    )?;
    Ok(())
}

/// Writes the selected reviewed fields, recording the previous values for `undo`.
pub fn apply(library: &Library, plan: &Review, selected: &[String], op: &Op) -> Result<()> {
    let selected: BTreeSet<&str> = selected.iter().map(String::as_str).collect();
    let fields: BTreeMap<&str, &Field> = plan.fields.iter().map(|f| (f.name.as_str(), f)).collect();
    if plan.library_id != library.id()
        || selected.is_empty()
        || !selected
            .iter()
            .all(|v| fields.contains_key(v) && FIELDS.contains(v))
    {
        return Err(Error::invalid("Choose reviewed metadata fields for this library."));
    }
    if selected.iter().any(|v| !fields[v].issue.is_empty()) {
        return Err(Error::invalid(
            "A selected source field is unavailable or invalid. Review its explanation.",
        ));
    }
    library.runtime_write_guard()?;
    inputs_unchanged(plan, op, "Source metadata changed after review. Review it again.")?;
    let mut changes = json!({});
    for name in selected {
        let value = &fields[name].value;
        match name {
            "categories" => {
                changes["category"] = value
                    .as_array()
                    .and_then(|v| v.first())
                    .cloned()
                    .unwrap_or(json!(""));
                changes["categories_json"] = encoding::encode(value, true, true).into();
            }
            "nexus" => {
                for (index, key) in ["nexus_game", "nexus_mod_id", "nexus_file_id"]
                    .iter()
                    .enumerate()
                {
                    changes[*key] = value[index].clone();
                }
            }
            _ => changes[name] = value.clone(),
        }
    }
    library.db(|db| {
        db.immediate(|tx| {
            let state = snapshot(tx, &plan.profile_id, &plan.mod_id)?;
            if encoding::digest(&state, false, false) != plan.expected {
                return Err(Error::invalid(
                    "Local metadata, memberships or category taxonomy changed. Review again.",
                ));
            }
            op.check()?;
            let mut before = json!({});
            for key in changes.as_object().expect("changes is an object").keys() {
                before[key] = state["mod"][key].clone();
            }
            tx.execute_batch("CREATE TABLE IF NOT EXISTS metadata_refreshes(sequence INTEGER PRIMARY KEY AUTOINCREMENT,profile_id TEXT NOT NULL,mod_id TEXT NOT NULL,before_state TEXT NOT NULL,expected TEXT NOT NULL)")?;
            update(tx, &plan.mod_id, &changes)?;
            let expected = encoding::digest(
                &snapshot(tx, &plan.profile_id, &plan.mod_id)?,
                false,
                false,
            );
            tx.execute("INSERT INTO metadata_refreshes(profile_id,mod_id,before_state,expected) VALUES (?,?,?,?)",params![plan.profile_id,plan.mod_id,before.to_string(),expected])?;
            op.hit("source_metadata")?;
            op.check()?;
            inputs_unchanged(plan, op, "Source metadata changed before commit. Review again.")?;
            library.runtime_write_guard()
        })
    })
}

fn has_history(conn: &Connection) -> Result<bool> {
    Ok(!records(
        conn,
        "SELECT 1 FROM sqlite_master WHERE name='metadata_refreshes' AND type='table'",
        [],
    )?
    .is_empty())
}

/// Ids of the profile's referenced mods that have a refresh to undo.
pub fn undoable(library: &Library, profile: &str) -> Result<BTreeSet<String>> {
    library.db(|db| {
        if !has_history(db.conn())? {
            return Ok(BTreeSet::new());
        }
        Ok(records(db.conn(),"SELECT DISTINCT r.mod_id FROM metadata_refreshes r JOIN entries e ON r.mod_id=e.mod_id WHERE r.profile_id=? AND e.profile_id=?",params![profile,profile])?
            .iter()
            .map(|v| text(v, "mod_id").into())
            .collect())
    })
}

pub fn undo(library: &Library, profile: &str, id: &str, op: &Op) -> Result<()> {
    library.runtime_write_guard()?;
    library.db(|db| {
        db.immediate(|tx| {
            if !has_history(tx)? {
                return Err(Error::invalid("This reference has no metadata refresh to undo."));
            }
            let blocked = || Error::invalid("The reference changed after refresh. Undo is blocked.");
            let saved = records(tx,"SELECT * FROM metadata_refreshes WHERE profile_id=? AND mod_id=? ORDER BY sequence DESC LIMIT 1",params![profile,id])?
                .into_iter()
                .next()
                .ok_or_else(blocked)?;
            if encoding::digest(&snapshot(tx, profile, id)?, false, false) != text(&saved, "expected") {
                return Err(blocked());
            }
            let before = encoding::parse_json(text(&saved, "before_state"))?;
            op.check()?;
            update(tx, id, &before)?;
            tx.execute(
                "DELETE FROM metadata_refreshes WHERE sequence=?",
                [saved["sequence"].as_i64().unwrap_or_default()],
            )?;
            op.hit("source_metadata")?;
            op.check()?;
            library.runtime_write_guard()
        })
    })
}
