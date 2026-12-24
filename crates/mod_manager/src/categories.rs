use crate::error::{Error, Result};
use crate::fs::relative_path;
use crate::op::Op;
use crate::encoding;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub use crate::text::fold;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    pub name: String,
    pub nexus_id: i64,
    pub usage: usize,
}

pub fn name(value: &Value) -> Result<String> {
    let value = value
        .as_str()
        .filter(|s| s.chars().count() <= 200)
        .ok_or_else(|| Error::invalid("Category names must be at most 200 characters."))?;
    relative_path(value.trim(), false)
}

pub fn memberships(primary: &str, encoded: &str) -> Result<Vec<String>> {
    if encoded.is_empty() {
        return Ok(if primary.is_empty() {
            vec![]
        } else {
            vec![primary.into()]
        });
    }
    let value: Value = serde_json::from_str(encoded).map_err(|e| {
        Error::invalid(format!("Local category memberships are invalid: {e}"))
    })?;
    let values=value.as_array().filter(|a|a.len()<=32 && a.iter().all(|v|v.as_str().is_some_and(|s|!s.is_empty() && s.chars().count()<=200)))
        .ok_or_else(||Error::invalid("Local category memberships are invalid: Expected at most 32 nonempty category names of 200 characters."))?;
    let mut seen = BTreeSet::new();
    let result: Vec<String> = values
        .iter()
        .map(|v| v.as_str().unwrap())
        .filter(|v| seen.insert(fold(v)))
        .map(str::to_owned)
        .collect();
    if result.first().map(String::as_str).unwrap_or("") != primary {
        return Err(Error::invalid(
            "Local category memberships are invalid: Primary category differs from the stored first membership.",
        ));
    }
    Ok(result)
}

pub fn normalized(value: Value) -> Result<Vec<String>> {
    let values = match value {
        Value::String(value) => {
            if value.is_empty() {
                vec![]
            } else {
                vec![Value::String(value)]
            }
        }
        Value::Array(values) if values.len() <= 32 => values,
        _ => {
            return Err(Error::invalid(
                "Choose at most 32 category paths; the first is primary.",
            ));
        }
    };
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    for value in values {
        let value = name(&value)?;
        if seen.insert(fold(&value)) {
            result.push(value);
        }
    }
    Ok(result)
}

pub fn matches(values: &[String], category: Option<&str>) -> bool {
    match category {
        None => true,
        Some("") => values.is_empty(),
        Some(category) => values.iter().any(|v| {
            let v = fold(v);
            v == category || v.starts_with(&format!("{category}/"))
        }),
    }
}

pub type Snapshot = (Vec<(String, i64)>, Vec<(String, Vec<String>)>);

pub fn snapshot(connection: &Connection) -> Result<Snapshot> {
    let configured = connection
        .prepare("SELECT name,nexus_id FROM categories ORDER BY name COLLATE NOCASE")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let raw=connection.prepare("SELECT id,category,categories_json FROM mods WHERE category!='' OR categories_json NOT IN ('','[]') ORDER BY id")?
        .query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let assigned = raw
        .into_iter()
        .map(|(id, primary, encoded)| Ok((id, memberships(&primary, &encoded)?)))
        .collect::<Result<Vec<_>>>()?;
    Ok((configured, assigned))
}

pub fn token(connection: &Connection) -> Result<String> {
    Ok(encoding::digest(&json!(snapshot(connection)?), true, true))
}

pub fn inventory(connection: &Connection) -> Result<(Vec<Category>, String)> {
    let (configured, assigned) = snapshot(connection)?;
    let mut rows: BTreeMap<String, (String, i64, usize)> = configured
        .into_iter()
        .map(|(name, id)| (fold(&name), (name, id, 0)))
        .collect();
    for (_, values) in assigned {
        for value in values {
            rows.entry(fold(&value)).or_insert((value, 0, 0)).2 += 1;
        }
    }
    let categories = rows
        .into_values()
        .map(|(name, nexus_id, usage)| Category {
            name,
            nexus_id,
            usage,
        })
        .collect();
    Ok((categories, token(connection)?))
}

pub fn save(connection: &Connection, value: &str, nexus_id: &Value, op: &Op) -> Result<()> {
    let mut value = name(&Value::String(value.to_owned()))?;
    let id = nexus_id
        .as_i64()
        .filter(|v| (0..=1_000_000).contains(v))
        .ok_or_else(|| {
            Error::invalid(
                "Nexus category ID must be between zero and 1,000,000; zero leaves it unmapped.",
            )
        })?;
    crate::db::begin_immediate(connection)?;
    op.check()?;
    let (configured, _) = snapshot(connection)?;
    if let Some((existing, _)) = configured
        .iter()
        .find(|(original, _)| fold(original) == fold(&value))
    {
        value = existing.clone();
    } else if configured.len() >= 5000 {
        return Err(Error::invalid("Category taxonomy exceeds its 5,000-name limit."));
    }
    connection.execute("INSERT INTO categories(name,nexus_id) VALUES (?,?) ON CONFLICT(name) DO UPDATE SET nexus_id=excluded.nexus_id",params![value,id])?;
    op.check()
}

pub fn rename(
    connection: &Connection,
    original: &str,
    replacement: &str,
    expected: &str,
    op: &Op,
) -> Result<()> {
    let replacement = name(&Value::String(replacement.to_owned()))?;
    crate::db::begin_immediate(connection)?;
    if token(connection)? != expected {
        return Err(Error::invalid(
            "Categories or shared mod assignments changed after review. Refresh before renaming.",
        ));
    }
    let (configured, assigned) = snapshot(connection)?;
    let mut names: BTreeMap<_, _> = configured
        .iter()
        .map(|(v, _)| (fold(v), v.clone()))
        .collect();
    for (_, values) in &assigned {
        for value in values {
            names.insert(fold(value), value.clone());
        }
    }
    let original_key = fold(original);
    if !names.contains_key(&original_key) {
        return Err(Error::invalid("Select an existing category first."));
    }
    let included = |value: &str| {
        let value = fold(value);
        value == original_key || value.starts_with(&format!("{original_key}/"))
    };
    let mapping: BTreeMap<_, _> = names
        .iter()
        .filter(|(_, v)| included(v))
        .map(|(k, v)| {
            (
                k.clone(),
                format!(
                    "{replacement}{}",
                    v.chars().skip(original.chars().count()).collect::<String>()
                ),
            )
        })
        .collect();
    if mapping
        .values()
        .any(|v| names.contains_key(&fold(v)) && !mapping.contains_key(&fold(v)))
    {
        return Err(Error::invalid(
            "Renamed category would collide with another category. Assign or move those mods explicitly first.",
        ));
    }
    if mapping
        .values()
        .map(|v| fold(v))
        .collect::<BTreeSet<_>>()
        .len()
        != mapping.len()
    {
        return Err(Error::invalid("Renamed category would create ambiguous names."));
    }
    for value in mapping.values() {
        name(&json!(value))?;
    }
    op.check()?;
    for (value, _) in &configured {
        if included(value) {
            connection.execute("DELETE FROM categories WHERE name=?", [value])?;
        }
    }
    for (value, id) in &configured {
        if included(value) {
            connection.execute("UPDATE nexus_category_mapping SET local_name=? WHERE local_name=? COLLATE NOCASE",
                params![mapping[&fold(value)], value])?;
            connection.execute(
                "INSERT INTO categories(name,nexus_id) VALUES (?,?)",
                params![mapping[&fold(value)], id],
            )?;
        }
    }
    for (id, values) in assigned {
        op.check()?;
        if values.iter().any(|v| included(v)) {
            let values: Vec<_> = values
                .into_iter()
                .map(|v| mapping.get(&fold(&v)).cloned().unwrap_or(v))
                .collect();
            connection.execute(
                "UPDATE mods SET category=?,categories_json=? WHERE id=?",
                params![
                    values.first(),
                    encoding::encode(&json!(values), true, true),
                    id
                ],
            )?;
        }
    }
    op.check()
}

pub fn remove(connection: &Connection, value: &str, expected: &str, op: &Op) -> Result<()> {
    crate::db::begin_immediate(connection)?;
    if token(connection)? != expected {
        return Err(Error::invalid(
            "Category assignments changed. Refresh before removing an unused category.",
        ));
    }
    let (configured, assigned) = snapshot(connection)?;
    let key = fold(value);
    let prefix = format!("{key}/");
    if assigned.iter().flat_map(|(_, v)| v).any(|v| {
        let v = fold(v);
        v == key || v.starts_with(&prefix)
    }) {
        return Err(Error::invalid(
            "This category or its descendants have assigned mods. Assign those mods elsewhere before removing it.",
        ));
    }
    if configured.iter().any(|(v, _)| fold(v).starts_with(&prefix)) {
        return Err(Error::invalid("Remove or rename child categories first."));
    }
    op.check()?;
    if connection.execute("DELETE FROM categories WHERE name=?", [value])? == 0 {
        return Err(Error::invalid("Only a configured unused category can be removed."));
    }
    op.check()
}

pub fn assign(
    connection: &Connection,
    profile: &str,
    selected: Vec<String>,
    category: Value,
    op: &Op,
) -> Result<()> {
    let values = normalized(category)?;
    let selected: BTreeSet<_> = selected.into_iter().collect();
    if selected.is_empty() {
        return Err(Error::invalid(
            "Select one or more mods before assigning a category.",
        ));
    }
    crate::db::begin_immediate(connection)?;
    let known = connection
        .prepare("SELECT mod_id FROM entries WHERE profile_id=?")?
        .query_map([profile], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    if !selected.is_subset(&known) {
        return Err(Error::invalid(
            "Selected mods no longer belong to this local profile.",
        ));
    }
    op.check()?;
    let configured: BTreeMap<_, _> = snapshot(connection)?
        .0
        .into_iter()
        .map(|(v, _)| (fold(&v), v))
        .collect();
    let values: Vec<_> = values
        .into_iter()
        .map(|v| configured.get(&fold(&v)).cloned().unwrap_or(v))
        .collect();
    for id in selected {
        connection.execute(
            "UPDATE mods SET category=?,categories_json=? WHERE id=?",
            params![
                values.first().map(String::as_str).unwrap_or(""),
                encoding::encode(&json!(values), true, true),
                id
            ],
        )?;
    }
    op.check()
}
