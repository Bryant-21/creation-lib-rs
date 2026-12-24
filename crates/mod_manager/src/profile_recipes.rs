//! Profile recipes: a portable record of a profile's mod order, activation, groups and
//! configuration text (never payloads), exported to and imported from `modbox21-profile-recipe`
//! JSON files.

use crate::db::records;
use crate::error::{Error, Result};
use crate::fs::{fingerprint, reject_links, relative_path};
use crate::history_prune::rename_exclusive;
use crate::keys::transaction_key;
use crate::library_runtime::Library;
use crate::nexus::nexus_game_domain;
use crate::op::{CancelToken, Op};
use crate::text::{field as text, fold};
use crate::{encoding, executables, instances, profile_backup, profile_state};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const PUBLIC: [&str; 4] = [
    "plugins.txt",
    "loadorder.txt",
    "lockedorder.txt",
    "archives.txt",
];

pub struct Limits {
    pub max_bytes: usize,
    pub max_entries: usize,
}

pub const LIMITS: Limits = Limits {
    max_bytes: 64 * 1024 * 1024,
    max_entries: 100_000,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub group: String,
    #[serde(default)]
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipe {
    pub path: String,
    pub checksum: String,
    pub library: String,
    pub profile: String,
    pub name: String,
    pub game: String,
    pub entries: Vec<Entry>,
    pub files: Vec<(String, String)>,
    pub minimal_inis: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPlan {
    pub recipe: Recipe,
    pub template: String,
    pub name: String,
    pub mapping: Vec<(String, String)>,
    pub expected: String,
    pub target: String,
    pub existing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub name: String,
    pub source: String,
    pub kind: String,
}

fn names(game: &str) -> Result<BTreeMap<String, String>> {
    let game = instances::games()
        .into_iter()
        .find(|g| nexus_game_domain(&g.name) == game)
        .ok_or_else(|| Error::invalid("Recipe game is unsupported or unknown."))?;
    Ok(game.ini_names.iter().map(|s| (fold(s), s.clone())).collect())
}

fn identifier(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|v| {
            !v.is_empty()
                && v.len() <= 128
                && v.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        })
        .ok_or_else(|| Error::invalid("Invalid recipe metadata identity."))
}

fn label<'a>(value: &'a Value, what: &str) -> Result<&'a str> {
    value
        .as_str()
        .filter(|v| {
            !v.trim().is_empty() && v.chars().count() <= 200 && !v.chars().any(|c| c < ' ')
        })
        .ok_or_else(|| Error::invalid(format!("Invalid recipe {what}.")))
}

fn has_fields(value: &Value, keys: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|v| v.len() == keys.len() && keys.iter().all(|k| v.contains_key(*k)))
}

/// JSON that refuses duplicate object keys, which `Value` would silently merge.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        use serde::de::{MapAccess, SeqAccess, Visitor};
        struct Walk;
        impl<'de> Visitor<'de> for Walk {
            type Value = Strict;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_unit<E>(self) -> std::result::Result<Strict, E> {
                Ok(Strict(Value::Null))
            }
            fn visit_bool<E>(self, v: bool) -> std::result::Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_i64<E>(self, v: i64) -> std::result::Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> std::result::Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_f64<E>(self, v: f64) -> std::result::Result<Strict, E> {
                Ok(Strict(json!(v)))
            }
            fn visit_str<E>(self, v: &str) -> std::result::Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Strict, A::Error> {
                let mut items = Vec::new();
                while let Some(Strict(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Strict(Value::Array(items)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Strict, A::Error> {
                let mut object = Map::new();
                while let Some((key, Strict(value))) = map.next_entry::<String, Strict>()? {
                    if object.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate keys"));
                    }
                }
                Ok(Strict(Value::Object(object)))
            }
        }
        deserializer.deserialize_any(Walk)
    }
}

fn parse_strict(raw: &str) -> Result<Value> {
    serde_json::from_str::<Strict>(raw)
        .map(|v| v.0)
        .map_err(|e| {
            let reason = if e.to_string().contains("duplicate keys") {
                "Recipe JSON contains duplicate keys.".to_string()
            } else {
                e.to_string()
            };
            Error::invalid(format!("Invalid UTF-8 profile recipe: {reason}"))
        })
}

/// Validates the recipe document and returns it with the file's checksum and path.
pub fn decode(data: &[u8], path: &str, max_entries: usize) -> Result<Recipe> {
    let body = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data);
    let raw = std::str::from_utf8(body)
        .map_err(|e| Error::invalid(format!("Invalid UTF-8 profile recipe: {e}")))?;
    let document = parse_strict(raw)?;
    if !has_fields(
        &document,
        &[
            "format",
            "version",
            "library",
            "profile",
            "name",
            "game",
            "entries",
            "files",
            "minimal_inis",
        ],
    ) || document["format"] != "modbox21-profile-recipe"
        || document["version"].as_i64() != Some(1)
    {
        return Err(Error::invalid("Unsupported profile recipe format or fields."));
    }
    let game = text(&document, "game");
    let ini_names = names(game)?;
    let entries = document["entries"]
        .as_array()
        .filter(|v| v.len() <= max_entries)
        .ok_or_else(|| Error::invalid("Recipe needs at most 100,000 ordered entries."))?;
    let mut seen = BTreeSet::new();
    for entry in entries {
        if !has_fields(entry, &["id", "name", "kind", "enabled", "group", "version"]) {
            return Err(Error::invalid("Invalid recipe mod entry fields."));
        }
        let id = identifier(&entry["id"])?;
        if !seen.insert(id)
            || !matches!(text(entry, "kind"), "external" | "owned" | "separator")
            || !entry["enabled"].is_boolean()
        {
            return Err(Error::invalid(
                "Duplicate identity or invalid recipe mod kind/activation.",
            ));
        }
        if entry["kind"] == "separator" && entry["enabled"] == true {
            return Err(Error::invalid("Recipe separators cannot be enabled payloads."));
        }
        label(&entry["name"], "mod name")?;
        let group = entry["group"]
            .as_str()
            .filter(|v| v.chars().count() <= 500)
            .ok_or_else(|| Error::invalid("Invalid recipe organization group."))?;
        relative_path(group, true)?;
        if !entry["version"]
            .as_str()
            .is_some_and(|v| v.chars().count() <= 500 && !v.contains('\0'))
        {
            return Err(Error::invalid("Invalid recipe version metadata."));
        }
    }
    let files = document["files"]
        .as_object()
        .filter(|v| v.len() <= PUBLIC.len() + ini_names.len())
        .ok_or_else(|| Error::invalid("Invalid recipe configuration inventory."))?;
    let mut normalized: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (name, value) in files {
        let key = fold(name);
        let body = value
            .as_str()
            .filter(|v| !v.contains('\0') && v.len() <= 2 * 1024 * 1024);
        let Some(body) = body.filter(|_| {
            (PUBLIC.contains(&key.as_str()) || ini_names.contains_key(&key))
                && !normalized.contains_key(&key)
        }) else {
            return Err(Error::invalid(
                "Recipe configuration needs allowlisted root-level names and bounded text.",
            ));
        };
        if ini_names.contains_key(&key) {
            profile_state::validate_ini(name, body)?;
        }
        normalized.insert(
            key.clone(),
            (ini_names.get(&key).unwrap_or(&key).clone(), body.into()),
        );
    }
    let minimal = document["minimal_inis"]
        .as_array()
        .filter(|v| {
            v.len() <= ini_names.len()
                && v.iter()
                    .all(|v| v.as_str().is_some_and(|s| ini_names.contains_key(&fold(s))))
        })
        .ok_or_else(|| Error::invalid("Invalid recipe minimal-INI declarations."))?;
    let minimal: BTreeSet<String> = minimal
        .iter()
        .map(|v| ini_names[&fold(v.as_str().unwrap())].clone())
        .collect();
    Ok(Recipe {
        path: path.into(),
        checksum: format!("{:x}", Sha256::digest(data)),
        library: identifier(&document["library"])?.into(),
        profile: identifier(&document["profile"])?.into(),
        name: label(&document["name"], "profile name")?.into(),
        game: game.into(),
        entries: serde_json::from_value(Value::Array(entries.clone()))
            .map_err(|_| Error::invalid("Invalid recipe mod entry fields."))?,
        files: normalized.into_values().collect(),
        minimal_inis: minimal.into_iter().collect(),
    })
}

pub fn read(path: &Path, cancel: &CancelToken) -> Result<Recipe> {
    read_with(path, &LIMITS, cancel)
}

pub fn read_with(path: &Path, limits: &Limits, cancel: &CancelToken) -> Result<Recipe> {
    let path = executables::launch_local_path(&path.to_string_lossy(), "Profile recipe", false)?;
    let before = fingerprint(&path)?;
    if before.size > limits.max_bytes as u64 {
        return Err(Error::invalid(
            "Profile recipe exceeds the 64 MiB metadata limit.",
        ));
    }
    cancel.check()?;
    let mut data = Vec::new();
    std::fs::File::open(&path)?
        .take(limits.max_bytes as u64 + 1)
        .read_to_end(&mut data)?;
    reject_links(&path)?;
    if data.len() > limits.max_bytes || fingerprint(&path)? != before {
        return Err(Error::invalid(
            "Profile recipe changed while reading or exceeds its limit.",
        ));
    }
    cancel.check()?;
    decode(&data, &path.to_string_lossy(), limits.max_entries)
}

pub fn export(library: &Library, profile: &str, op: &Op) -> Result<PathBuf> {
    export_with_token(library, profile, &uuid::Uuid::new_v4().simple().to_string(), op)
}

/// `token` names the export file; an existing export is never replaced.
pub fn export_with_token(library: &Library, profile: &str, token: &str, op: &Op) -> Result<PathBuf> {
    let snapshot = library.profile_snapshot(profile, false)?;
    let profile = snapshot.profile;
    let game = nexus_game_domain(text(&profile.files, "_modbox_game"));
    let ini_names = names(&game)?;
    if snapshot.rows.len() > LIMITS.max_entries {
        return Err(Error::invalid(
            "Profile recipe exceeds the 100,000-entry limit.",
        ));
    }
    let mut files = BTreeMap::new();
    for (name, value) in profile.files.as_object().into_iter().flatten() {
        op.check()?;
        let key = fold(name);
        if !PUBLIC.contains(&key.as_str()) && !ini_names.contains_key(&key) {
            continue;
        }
        let value = if ini_names.contains_key(&key) {
            json!(profile_state::effective_ini(
                library.root(),
                &profile.id,
                "",
                name,
                &profile.files
            )?)
        } else {
            value.clone()
        };
        let canonical = ini_names.get(&key).unwrap_or(&key).clone();
        if files.insert(canonical, value).is_some() {
            return Err(Error::invalid(
                "Profile configuration names are ambiguous by case.",
            ));
        }
    }
    let entries: Vec<Value> = snapshot
        .rows
        .iter()
        .map(|row| {
            json!({"id":row.id,"name":row.name,"kind":row.kind,"enabled":row.kind!="separator" && row.enabled,"group":row.group,"version":row.version})
        })
        .collect();
    let document = json!({
        "format": "modbox21-profile-recipe",
        "version": 1,
        "library": library.id(),
        "profile": profile.id,
        "name": profile.name,
        "game": game,
        "entries": entries,
        "files": files,
        "minimal_inis": encoding::parse_json(
            profile.files["_modbox_minimal_inis"].as_str().unwrap_or("[]"))?,
    });
    let data = encoding::encode(&document, false, false);
    if data.len() > LIMITS.max_bytes {
        return Err(Error::invalid(
            "Profile recipe exceeds the 64 MiB metadata limit.",
        ));
    }
    decode(data.as_bytes(), "", LIMITS.max_entries)?;
    transaction_key(token)?;
    let stage = library.root().join(".staging").join(format!("recipe-{token}"));
    let destination = library
        .root()
        .join("exports")
        .join(format!("{token}.modbox-profile.json"));
    reject_links(&stage)?;
    reject_links(&destination)?;
    let result = (|| -> Result<PathBuf> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&stage)?
            .write_all(data.as_bytes())?;
        op.hit("profile_recipes.export-staged")?;
        op.report(Some(1.0), "Profile recipe ready; no mod payloads copied");
        op.check()?;
        rename_exclusive(&stage, &destination)?;
        Ok(destination)
    })();
    reject_links(&stage)?;
    if stage.exists() {
        std::fs::remove_file(stage)?;
    }
    result
}

type Context = (Value, String, String, bool);

/// The template profile, its review digest, the target profile id and whether that exists.
fn context(
    conn: &Connection,
    template: &str,
    recipe: &Recipe,
    mapping: &BTreeMap<String, String>,
) -> Result<Context> {
    let current = profile_backup::snapshot(conn, template)?;
    if nexus_game_domain(text(&current["files"], "_modbox_game")) != recipe.game
        || text(&current["files"], "_modbox_instance_id").is_empty()
    {
        return Err(Error::invalid(
            "Choose a configured local template profile for the same game.",
        ));
    }
    let instance = records(
        conn,
        "SELECT configuration FROM instances WHERE id=?",
        [text(&current["files"], "_modbox_instance_id")],
    )?;
    let instance = instance
        .first()
        .ok_or_else(|| Error::invalid("Template game instance metadata is unavailable."))?;
    let payloads: BTreeSet<&str> = recipe
        .entries
        .iter()
        .filter(|e| e.kind != "separator")
        .map(|e| e.id.as_str())
        .collect();
    if mapping.keys().map(String::as_str).collect::<BTreeSet<_>>() != payloads
        || mapping.values().collect::<BTreeSet<_>>().len() != mapping.len()
    {
        return Err(Error::invalid(
            "Map every payload entry to one distinct existing local mod. Names are never guessed.",
        ));
    }
    let available = records(
        conn,
        "SELECT id,name,source,kind,version,nexus_game FROM mods LIMIT ?",
        [(LIMITS.max_entries + 1) as i64],
    )?;
    if available.len() > LIMITS.max_entries {
        return Err(Error::invalid(
            "Local recipe mapping inventory exceeds the 100,000-mod limit.",
        ));
    }
    let mut mapped = Vec::new();
    for (source, target) in mapping {
        let row = available
            .iter()
            .find(|v| v["id"] == target.as_str())
            .filter(|v| {
                matches!(text(v, "kind"), "external" | "owned")
                    && (text(v, "nexus_game").is_empty()
                        || nexus_game_domain(text(v, "nexus_game")) == recipe.game)
            })
            .ok_or_else(|| {
                Error::invalid(
                    "A mapped local mod is missing, unsupported or belongs to another game.",
                )
            })?;
        mapped.push(json!([source, row]));
    }
    let expected = encoding::digest(
        &json!({"template":current,"instance":instance["configuration"],"mapped":mapped}),
        false,
        false,
    );
    let origin = format!("{}:{}", recipe.library, recipe.profile);
    let target = format!(
        "{:x}",
        Sha256::digest(
            format!("{origin}:{}", text(&current["files"], "_modbox_instance_id")).as_bytes()
        )
    )[..32]
        .to_string();
    if !records(conn, "SELECT 1 FROM deleted_profiles WHERE id=?", [&target])?.is_empty() {
        return Err(Error::invalid(
            "This transferred profile was removed. Restore it from Removed profiles; import will not resurrect it.",
        ));
    }
    let existing = records(conn, "SELECT files FROM profiles WHERE id=?", [&target])?;
    if let Some(row) = existing.first()
        && encoding::parse_json(text(row, "files"))?["_modbox_recipe_origin"] != origin
    {
        return Err(Error::invalid(
            "Recipe destination identity is occupied by another local profile.",
        ));
    }
    Ok((current, expected, target, !existing.is_empty()))
}

/// Local mods a recipe entry could be mapped to; `game` filters out other games' mods.
pub fn candidates(library: &Library, game: &str) -> Result<Vec<Candidate>> {
    library.db(|db| {
        let rows = records(
            db.conn(),
            "SELECT id,name,source,kind,nexus_game FROM mods WHERE kind IN ('owned','external') ORDER BY name,id LIMIT ?",
            [(LIMITS.max_entries + 1) as i64],
        )?;
        if rows.len() > LIMITS.max_entries {
            return Err(Error::invalid(
                "Local recipe mapping inventory exceeds the 100,000-mod limit.",
            ));
        }
        rows.into_iter()
            .filter(|v| {
                text(v, "nexus_game").is_empty() || nexus_game_domain(text(v, "nexus_game")) == game
            })
            .map(|v| {
                Ok(Candidate {
                    id: text(&v, "id").into(),
                    name: text(&v, "name").into(),
                    source: text(&v, "source").into(),
                    kind: text(&v, "kind").into(),
                })
            })
            .collect()
    })
}

/// Entry-to-local-mod pairs that are proven by identity: same library, or a prior import.
pub fn suggestions(
    library: &Library,
    template: &str,
    recipe: &Recipe,
) -> Result<BTreeMap<String, String>> {
    let snapshot = library.profile_snapshot(template, false)?;
    let available: BTreeSet<&str> = snapshot.rows.iter().map(|r| r.id.as_str()).collect();
    let mut known = BTreeMap::new();
    for entry in &recipe.entries {
        if recipe.library == library.id() && available.contains(entry.id.as_str()) {
            known.insert(entry.id.clone(), entry.id.clone());
        }
    }
    let files = &snapshot.profile.files;
    if files["_modbox_recipe_origin"] == format!("{}:{}", recipe.library, recipe.profile) {
        let saved = encoding::parse_json(files["_modbox_recipe_mapping"].as_str().unwrap_or("{}"))?;
        for (source, target) in saved.as_object().into_iter().flatten() {
            if target.as_str().is_some_and(|v| available.contains(v)) {
                known.insert(source.clone(), target.as_str().unwrap().into());
            }
        }
    }
    Ok(recipe
        .entries
        .iter()
        .filter(|e| e.kind != "separator")
        .filter_map(|e| known.get(&e.id).map(|v| (e.id.clone(), v.clone())))
        .collect())
}

pub fn review(
    library: &Library,
    template: &str,
    recipe: &Recipe,
    mapping: &BTreeMap<String, String>,
    name: &str,
    cancel: &CancelToken,
) -> Result<ImportPlan> {
    if read(Path::new(&recipe.path), cancel)? != *recipe {
        return Err(Error::invalid("Recipe changed after preview. Read it again."));
    }
    let name = label(&json!(name), "new profile name")?.trim().to_string();
    let (_, expected, target, existing) =
        library.db(|db| db.transaction(|tx| context(tx, template, recipe, mapping)))?;
    cancel.check()?;
    Ok(ImportPlan {
        recipe: recipe.clone(),
        template: template.into(),
        name,
        mapping: mapping.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        expected,
        target,
        existing,
    })
}

/// Creates the transferred profile; returns its id and whether it was created (an existing
/// transfer is left exactly as the user edited it).
pub fn apply(library: &Library, plan: &ImportPlan, op: &Op) -> Result<(String, bool)> {
    let guard = || -> Result<()> {
        if library.runtime_active()? {
            return Err(Error::invalid(
                "Close the recorded runtime before importing a profile recipe.",
            ));
        }
        Ok(())
    };
    guard()?;
    let recipe = &plan.recipe;
    let unchanged = |message: &str| -> Result<()> {
        if read(Path::new(&recipe.path), op.cancel)? != *recipe {
            return Err(Error::invalid(message));
        }
        Ok(())
    };
    unchanged("Recipe changed after import review. Review it again.")?;
    let _lease = library.lock(false)?;
    library.db(|db| {
        guard()?;
        db.immediate(|tx| {
            let mapping: BTreeMap<String, String> = plan.mapping.iter().cloned().collect();
            let (current, expected, target, existing) = context(tx, &plan.template, recipe, &mapping)?;
            if expected != plan.expected || target != plan.target || existing != plan.existing {
                return Err(Error::invalid(
                    "Template, mod mapping or destination changed after review. Review the transfer again.",
                ));
            }
            unchanged("Recipe changed during import. Review it again.")?;
            op.check()?;
            if existing {
                return Ok((target, false));
            }
            let mut files = json!({
                "_modbox_instance_id": current["files"]["_modbox_instance_id"],
                "_modbox_game": current["files"]["_modbox_game"],
            });
            let mut present = BTreeSet::new();
            for (name, body) in &recipe.files {
                files[name] = json!(body);
                present.insert(fold(name));
            }
            let mut minimal: BTreeSet<String> = recipe.minimal_inis.iter().cloned().collect();
            for (key, name) in names(&recipe.game)? {
                if !present.contains(&key) {
                    minimal.insert(name);
                }
            }
            files["_modbox_minimal_inis"] = json!(encoding::encode(&json!(minimal), true, true));
            files["_modbox_recipe_origin"] =
                json!(format!("{}:{}", recipe.library, recipe.profile));
            files["_modbox_recipe_mapping"] = json!(encoding::encode(&json!(mapping), true, true));
            tx.execute(
                "INSERT INTO profiles VALUES (?,?,'',?)",
                params![target, plan.name, encoding::encode(&files, true, true)],
            )?;
            for (index, entry) in recipe.entries.iter().enumerate() {
                op.check()?;
                let mut id = mapping.get(&entry.id).cloned().unwrap_or_default();
                if entry.kind == "separator" {
                    id = format!(
                        "{:x}",
                        Sha256::digest(format!("{target}:separator:{}", entry.id).as_bytes())
                    )[..32]
                        .into();
                    tx.execute(
                        "INSERT INTO mods(id,name,source,kind) VALUES (?,?,'','separator')",
                        params![id, entry.name],
                    )?;
                }
                tx.execute(
                    "INSERT INTO entries VALUES (?,?,?,?,?)",
                    params![target, id, index as i64, entry.enabled, entry.group],
                )?;
            }
            op.hit("profile_recipes.import-inserted")?;
            op.check()?;
            Ok((target, true))
        })
    })
}
