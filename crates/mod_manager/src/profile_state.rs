use crate::db::records;
use crate::encoding;
use crate::error::{Error, Result};
use crate::fs::{fingerprint, reject_links, relative_path};
use crate::ini::{Ini, IniOptions};
use crate::keys::transaction_key;
use crate::op::Op;
use crate::profile_backup::ProfileHooks;
use crate::text::{field as text, fold};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::Path;

fn parse_ini(name: &str, text: &str, strict: bool) -> Result<Ini> {
    Ini::parse(text, IniOptions::read_string(strict, !strict)).map_err(|e| {
        Error::invalid(if strict {
            format!("Invalid profile INI: {e}")
        } else {
            format!("Cannot prepare profile INI {name}: {e}")
        })
    })
}

fn check_test_files(ini: &Ini, message: &str) -> Result<()> {
    for section in ini.sections() {
        for (key, value) in ini.items(section).unwrap_or_default() {
            if fold(&key).starts_with("stestfile") && !value.trim().is_empty() {
                return Err(Error::invalid(message));
            }
        }
    }
    Ok(())
}

/// Bounded metadata read: UTF-16 with BOM, UTF-8 (with or without BOM), else Windows-1252.
pub fn read_text(path: &Path, limit: u64) -> Result<String> {
    use std::io::Read;
    reject_links(path)?;
    let exceeded = || {
        Error::invalid(format!(
            "Metadata file exceeds {limit} bytes: {}",
            path.display()
        ))
    };
    let initial = fingerprint(path)?;
    if std::fs::metadata(path)?.len() > limit {
        return Err(exceeded());
    }
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut data)?;
    reject_links(path)?;
    if data.len() as u64 > limit {
        return Err(exceeded());
    }
    if fingerprint(path)? != initial {
        return Err(Error::invalid(format!(
            "Metadata file changed while reading: {}",
            path.display()
        )));
    }
    decode(&data)
}

pub(crate) fn decode(data: &[u8]) -> Result<String> {
    let invalid = || Error::invalid("Metadata file is not valid text.");
    if data.starts_with(&[0xff, 0xfe]) || data.starts_with(&[0xfe, 0xff]) {
        let little = data[0] == 0xff;
        if !data.len().is_multiple_of(2) {
            return Err(invalid());
        }
        let units: Vec<u16> = data[2..]
            .chunks(2)
            .map(|b| {
                if little {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            })
            .collect();
        return String::from_utf16(&units).map_err(|_| invalid());
    }
    let body = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data);
    if let Ok(text) = std::str::from_utf8(body) {
        return Ok(text.into());
    }
    const CP1252: [char; 32] = [
        '\u{20ac}', '\0', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
        '\u{2c6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\0', '\u{17d}', '\0', '\0',
        '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
        '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}', '\u{153}', '\0', '\u{17e}', '\u{178}',
    ];
    data.iter()
        .map(|&b| match b {
            0x80..=0x9f => Some(CP1252[(b - 0x80) as usize]).filter(|c| *c != '\0'),
            b => Some(b as char),
        })
        .collect::<Option<String>>()
        .ok_or_else(invalid)
}

pub fn validate_ini(name: &str, text: &str) -> Result<String> {
    let name = relative_path(name, false)?;
    if name.contains('/')
        || !fold(&name).ends_with(".ini")
        || text.len() > 2 * 1024 * 1024
        || text.contains('\0')
    {
        return Err(Error::invalid(
            "Choose a root-level profile INI within the 2 MiB text limit.",
        ));
    }
    let ini = parse_ini(&name, text, true)?;
    let sections: Vec<&str> = ini.sections().collect();
    if sections
        .iter()
        .map(|s| fold(s))
        .collect::<BTreeSet<_>>()
        .len()
        != sections.len()
    {
        return Err(Error::invalid(
            "INI section names must be unique ignoring case.",
        ));
    }
    check_test_files(
        &ini,
        "sTestFile overrides bypass reviewed plugin activation and cannot be saved.",
    )?;
    Ok(name)
}

/// MO2's profile `LocalSettings`: true when the imported profile keeps its own game INIs.
pub fn local_settings(profile_files: &Value) -> Result<bool> {
    let text = profile_files
        .as_object()
        .into_iter()
        .flatten()
        .find(|(name, _)| fold(name) == "settings.ini")
        .and_then(|(_, text)| text.as_str())
        .unwrap_or("");
    let ini = Ini::parse(text, IniOptions::read_string(false, false))
        .map_err(|e| Error::invalid(format!("Cannot read the MO2 profile settings.ini: {e}")))?;
    let setting = ini.get("General", "LocalSettings").unwrap_or_else(|| "false".into());
    Ok(fold(setting.trim()) == "true")
}

pub fn runtime_ini(name: &str, text: &str, profile: &str) -> Result<String> {
    let mut ini = parse_ini(name, text, false)?;
    let general: Vec<String> = ini
        .sections()
        .filter(|s| fold(s) == "general")
        .map(String::from)
        .collect();
    if general.len() > 1 {
        return Err(Error::invalid(format!(
            "Ambiguous General sections in {name}; correct the profile INI before launching."
        )));
    }
    check_test_files(
        &ini,
        &format!(
            "{name} contains sTestFile overrides that bypass normal plugin activation. Correct the profile INI before launching."
        ),
    )?;
    if let Some(section) = general.first()
        && section != "General"
    {
        let values = ini.items(section).unwrap_or_default();
        ini.remove_section(section);
        ini.add_section("General");
        for (key, value) in values {
            ini.set("General", &key, &value);
        }
    }
    ini.add_section("General");
    let mut save_path = "Saves\\".to_owned();
    for (key, existing) in ini.items("General").unwrap_or_default() {
        if fold(&key) == "slocalsavepath" {
            if !existing.trim().is_empty() && !fold(&existing).starts_with("__modbox21saves_") {
                save_path = existing;
            }
            ini.remove_option("General", &key);
        }
    }
    ini.set(
        "General",
        "SLocalSavePath",
        &if profile.is_empty() {
            save_path
        } else {
            format!("__ModBox21Saves_{}\\", relative_path(profile, false)?)
        },
    );
    Ok(ini.write())
}

/// The INI the runtime actually sees: the runtime copy when its baseline digest still matches.
pub fn effective_ini(
    root: &Path,
    profile: &str,
    target: &str,
    name: &str,
    files: &Value,
) -> Result<String> {
    let name = relative_path(name, false)?;
    if name.contains('/') {
        return Err(Error::invalid("Profile INIs must be root-level files."));
    }
    let original = files
        .get(&name)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::invalid(format!("Profile INI is missing: {name}")))?
        .to_owned();
    if !["fallout4.ini", "fallout4prefs.ini", "fallout4custom.ini"].contains(&fold(&name).as_str())
    {
        return Ok(original);
    }
    let root = root
        .join("runtime/profiles")
        .join(transaction_key(profile)?);
    let baseline = root.join("ini_baseline.json");
    let path = root.join("ini").join(&name);
    reject_links(&baseline)?;
    reject_links(&path)?;
    if !baseline.is_file() || !path.is_file() {
        return Ok(original);
    }
    if std::fs::metadata(&baseline)?.len() > 65536 {
        return Err(Error::invalid(
            "Runtime INI baseline exceeds its safety limit.",
        ));
    }
    let recorded: Value = serde_json::from_slice(&std::fs::read(baseline)?).map_err(|_| {
        Error::invalid("Runtime INI baseline is invalid; review local runtime files.")
    })?;
    if !recorded.is_object() {
        return Err(Error::invalid(
            "Runtime INI baseline must be a name-to-digest record.",
        ));
    }
    let namespace = if target.is_empty() {
        profile.into()
    } else {
        format!("{profile}_{target}")
    };
    let digest = format!(
        "{:x}",
        Sha256::digest(runtime_ini(&name, &original, &namespace)?.as_bytes())
    );
    if recorded[fold(&name)] == digest {
        read_text(&path, 2 * 1024 * 1024)
    } else {
        Ok(original)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IniAction {
    Save,
    Restore,
}

pub fn rename(connection: &Connection, profile: &str, name: &str, op: &Op) -> Result<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 200 || name.chars().any(|c| c < ' ') {
        return Err(Error::invalid(
            "Give the profile a short name without control characters.",
        ));
    }
    op.check()?;
    connection.execute_batch("BEGIN IMMEDIATE")?;
    if connection.execute(
        "UPDATE profiles SET name=? WHERE id=?",
        params![name, profile],
    )? == 0
    {
        return Err(Error::invalid("The local profile no longer exists."));
    }
    op.check()
}

#[allow(clippy::too_many_arguments)]
/// Saves or restores one profile INI. `expected` is the content the editor started from
/// (`null` when the INI did not exist). A restore reads and writes through the library's
/// scoped hooks when it has them.
pub fn edit(
    connection: &Connection,
    hooks: &ProfileHooks,
    action: IniAction,
    profile: &str,
    name: &str,
    content: &str,
    expected: &Value,
    op: &Op,
) -> Result<()> {
    let restore = action == IniAction::Restore;
    let mut name = if restore {
        name.into()
    } else {
        validate_ini(name, content)?
    };
    connection.execute_batch("BEGIN IMMEDIATE")?;
    let rows = records(
        connection,
        "SELECT files FROM profiles WHERE id=?",
        [profile],
    )?;
    let row = rows
        .first()
        .ok_or_else(|| Error::invalid("The local profile no longer exists."))?;
    let mut files = encoding::parse_json(text(row, "files"))?;
    if restore && let Some(profile_files) = hooks.profile_files {
        files = profile_files(profile, &files)?;
    }
    name = files
        .as_object()
        .ok_or_else(|| Error::invalid("Invalid profile file metadata."))?
        .keys()
        .find(|key| fold(key) == fold(&name))
        .cloned()
        .unwrap_or(name);
    let mut backups = encoding::parse_json(files["_modbox_ini_backup"].as_str().unwrap_or("{}"))?;
    if restore && backups.get(&name).is_none() {
        return Err(Error::invalid("This INI has no previous local snapshot."));
    }
    if files.get(&name).unwrap_or(&Value::Null) != expected {
        return Err(Error::invalid(if restore {
            "Profile INI changed after restore was requested. Reload it first."
        } else {
            "Profile INI changed after editing began. Reload it before saving."
        }));
    }
    let minimal = encoding::parse_json(files["_modbox_minimal_inis"].as_str().unwrap_or("[]"))?;
    let mut backup_minimal =
        encoding::parse_json(files["_modbox_ini_backup_minimal"].as_str().unwrap_or("{}"))?;
    let previous_minimal = backup_minimal[&name].as_bool().unwrap_or(false);
    let minimal = minimal
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid minimal INI metadata."))?;
    backup_minimal[&name] = json!(
        minimal
            .iter()
            .any(|v| fold(v.as_str().unwrap_or("")) == fold(&name))
    );
    let mut minimal: Vec<_> = minimal
        .iter()
        .filter(|v| fold(v.as_str().unwrap_or("")) != fold(&name))
        .cloned()
        .collect();
    let next = if restore {
        let next = backups[&name].as_str().unwrap_or("").to_string();
        validate_ini(&name, &next)?;
        if previous_minimal {
            minimal.push(json!(name));
        }
        next
    } else {
        content.into()
    };
    backups[&name] = files.get(&name).cloned().unwrap_or(json!(""));
    files[&name] = json!(next);
    files["_modbox_ini_backup"] = json!(encoding::encode(&backups, true, true));
    files["_modbox_ini_backup_minimal"] = json!(encoding::encode(&backup_minimal, true, true));
    files["_modbox_minimal_inis"] = json!(encoding::encode(&json!(minimal), true, true));
    op.check()?;
    if restore && let Some(write_fields) = hooks.write_profile_fields {
        write_fields(profile, &files)?;
    } else {
        connection.execute(
            "UPDATE profiles SET files=? WHERE id=?",
            params![encoding::encode(&files, true, true), profile],
        )?;
    }
    op.check()
}

pub fn isolate_documents(
    connection: &Connection,
    profile: &str,
    enabled: Option<bool>,
) -> Result<bool> {
    if enabled.is_some() {
        connection.execute_batch("BEGIN IMMEDIATE")?;
    }
    let rows = records(
        connection,
        "SELECT files FROM profiles WHERE id=?",
        [profile],
    )?;
    let row = rows
        .first()
        .ok_or_else(|| Error::invalid("The local profile no longer exists."))?;
    let mut files = encoding::parse_json(text(row, "files"))?;
    if let Some(enabled) = enabled {
        files["_modbox_isolate_documents"] = json!(if enabled { "true" } else { "false" });
        connection.execute(
            "UPDATE profiles SET files=? WHERE id=?",
            params![encoding::encode(&files, true, true), profile],
        )?;
    }
    Ok(files["_modbox_isolate_documents"].as_str() == Some("true"))
}
