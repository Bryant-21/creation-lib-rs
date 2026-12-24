//! A profile's runtime overwrite folder: reviewed clear into a retained backup, restore from one,
//! and copying it into a new owned mod. Journaled in `.overwrite-transactions`.

use crate::error::{Error, Result};
use crate::fs::reject_links;
use crate::history_prune::{self, valid_digest};
use crate::keys::transaction_key;
use crate::library::ModRow;
use crate::library_runtime::{Library, RecoveryEntry};
use crate::op::Op;
use crate::package;
use crate::profile_state::read_text;
use crate::text::fold;
use crate::transactions::OwnedInstall;
use crate::encoding;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub profile_id: String,
    pub token: String,
    pub files: u64,
    pub bytes: u64,
    pub directories: Vec<String>,
    #[serde(default)]
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub modified: std::time::SystemTime,
    /// The enabled mod whose copy this file replaces, or empty.
    pub hides: String,
}

impl Entry {
    /// A plugin or archive that loads instead of a mod's own: never settings, so safe to offer for removal.
    pub fn replaces_content(&self) -> bool {
        !self.hides.is_empty() && is_content(&self.path)
    }
}

fn is_content(path: &str) -> bool {
    let name = fold(path);
    !name.contains('/') && [".esp", ".esm", ".esl", ".ba2", ".bsa"].iter().any(|v| name.ends_with(v))
}

fn hidden_mod<'a>(rows: &'a [ModRow], path: &str) -> Option<&'a str> {
    rows.iter()
        .rev()
        .find(|row| row.enabled && row.kind != "separator" && !row.source.is_empty() && Path::new(&row.source).join(path).is_file())
        .map(|row| row.name.as_str())
}

/// Names the mod each reviewed file hides; `rows` in priority order.
pub fn mark_hidden(plan: &mut Review, rows: &[ModRow]) {
    for entry in &mut plan.entries {
        entry.hides = hidden_mod(rows, &entry.path).unwrap_or_default().into();
    }
    plan.entries.sort_by_key(|e| (!e.replaces_content(), e.hides.is_empty(), fold(&e.path)));
}

/// `(file, mod)` for every plugin and archive in `overwrite` that loads instead of a mod's own.
pub fn replaced(overwrite: &Path, rows: &[ModRow]) -> Result<Vec<(String, String)>> {
    let mut result = Vec::new();
    if overwrite.is_dir() {
        for item in std::fs::read_dir(overwrite)? {
            let name = item?.file_name().to_string_lossy().into_owned();
            if is_content(&name) && let Some(hidden) = hidden_mod(rows, &name) {
                result.push((name, hidden.to_owned()));
            }
        }
    }
    result.sort();
    Ok(result)
}

/// The receipt of a clear or restore, also the journal while it is pending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Receipt {
    #[serde(default)]
    pub version: i64,
    #[serde(default)]
    pub library: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub created: String,
    #[serde(default)]
    pub state: String,
    /// Holds only the files the user picked; the rest of the overwrite stayed in place.
    #[serde(default)]
    pub partial: bool,
}

pub fn root(library: &Library, profile: &str) -> Result<PathBuf> {
    library.profile_snapshot(profile, false)?;
    let path = library
        .root()
        .join("runtime")
        .join("profiles")
        .join(transaction_key(profile)?)
        .join("overwrite");
    reject_links(&path)?;
    Ok(path)
}

fn snapshot(path: &Path, op: &Op) -> Result<(Value, Vec<String>)> {
    reject_links(path)?;
    if !path.is_dir() {
        return Ok((json!({}), Vec::new()));
    }
    history_prune::snapshot(path, op)
}

fn digest(files: &Value, directories: &[String]) -> String {
    encoding::digest(&json!([files, directories]), true, false)
}

/// The manifest and directories of `path`, which must still match the reviewed `token`.
pub(crate) fn verify(path: &Path, token: &str, op: &Op) -> Result<(Value, Vec<String>)> {
    let (files, directories) = snapshot(path, op)?;
    if digest(&files, &directories) != token {
        return Err(Error::invalid(
            "Owned overwrite or backup changed after review. Review it again; no content was replaced.",
        ));
    }
    Ok((files, directories))
}

/// `[overwrite folder, backup payload, receipt, journal]` of a receipt.
pub(crate) fn paths(library: &Library, record: &Receipt) -> Result<[PathBuf; 4]> {
    if record.version != 1
        || record.library != library.id()
        || !["clear", "restore"].contains(&record.kind.as_str())
        || !valid_digest(&record.token)
    {
        return Err(Error::invalid(
            "Invalid or foreign overwrite journal; preserve it for manual review.",
        ));
    }
    let profile = transaction_key(&record.profile)?;
    let id = transaction_key(&record.id)?;
    let base = library
        .root()
        .join(".overwrite-history")
        .join(&profile)
        .join(&id);
    let result = [
        root(library, &profile)?,
        base.join("payload"),
        base.join("receipt.json"),
        library
            .root()
            .join(".overwrite-transactions")
            .join(format!("{id}.json")),
    ];
    for path in &result {
        reject_links(path)?;
    }
    Ok(result)
}

fn write(path: &Path, record: &Receipt) -> Result<()> {
    std::fs::create_dir_all(path.parent().unwrap())?;
    reject_links(path)?;
    let temporary = path.with_file_name(format!(
        "{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(encoding::encode(&json!(record), true, true).as_bytes())?;
        file.sync_all()?;
        drop(file);
        Ok(std::fs::rename(&temporary, path)?)
    })();
    let _ = std::fs::remove_file(&temporary);
    result
}

fn record(path: &Path) -> Result<Receipt> {
    let value = read_text(path, 8192)
        .and_then(|text| encoding::parse_json(&text))
        .map_err(|_| {
            Error::invalid("Unreadable owned overwrite receipt; no content was replaced.")
        })?;
    if !value.is_object() {
        return Err(Error::invalid("Invalid owned overwrite receipt."));
    }
    serde_json::from_value(value).map_err(|_| Error::invalid("Invalid owned overwrite receipt."))
}

/// Completed and restored backups of a profile, newest first.
pub fn history(library: &Library, profile: &str) -> Result<Vec<Receipt>> {
    root(library, profile)?;
    let base = library
        .root()
        .join(".overwrite-history")
        .join(transaction_key(profile)?);
    reject_links(&base)?;
    if !base.is_dir() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for (count, folder) in std::fs::read_dir(base)?.enumerate() {
        let folder = folder?.path();
        reject_links(&folder)?;
        if count >= 2000 {
            return Err(Error::invalid(
                "Overwrite history exceeds its 2,000-record inspection limit.",
            ));
        }
        let receipt = record(&folder.join("receipt.json"))?;
        if paths(library, &receipt)?[2].parent() != Some(folder.as_path())
            || receipt.profile != profile
        {
            return Err(Error::invalid(
                "Overwrite backup identity differs from its owned folder.",
            ));
        }
        if ["complete", "restored"].contains(&receipt.state.as_str()) {
            result.push(receipt);
        }
    }
    result.sort_by(|a, b| b.created.cmp(&a.created));
    Ok(result)
}

fn finish(library: &Library, record: &Receipt) -> Result<()> {
    let [overwrite, payload, receipt, journal] = paths(library, record)?;
    let clear = record.kind == "clear";
    let (placed, source) = if clear {
        (&payload, &overwrite)
    } else {
        (&overwrite, &payload)
    };
    if placed.is_dir() && (clear || !source.exists()) {
        let (files, directories) = snapshot(placed, &Op::none())?;
        if digest(&files, &directories) != record.token {
            return Err(Error::invalid(
                "Interrupted overwrite operation has changed placed content. Both locations were preserved for manual review.",
            ));
        }
        std::fs::create_dir_all(&overwrite)?;
        let mut saved = record.clone();
        saved.state = (if clear { "complete" } else { "restored" }).into();
        write(&receipt, &saved)?;
    } else if source.is_dir() {
        std::fs::create_dir_all(&overwrite)?;
        if clear {
            let mut saved = record.clone();
            saved.state = "aborted".into();
            write(&receipt, &saved)?;
        }
    } else {
        return Err(Error::invalid(
            "Interrupted overwrite operation has no intact source or destination. Manual review is required.",
        ));
    }
    std::fs::remove_file(journal)?;
    Ok(())
}

pub fn recover(library: &Library) -> Result<Vec<RecoveryEntry>> {
    library.runtime_write_guard()?;
    let base = library.root().join(".overwrite-transactions");
    reject_links(&base)?;
    if !base.is_dir() {
        return Ok(Vec::new());
    }
    let _lease = library.lock(false)?;
    let mut count = 0;
    for path in std::fs::read_dir(base)? {
        let path = path?.path();
        reject_links(&path)?;
        if path.extension().is_none_or(|v| v != "json") {
            continue;
        }
        count += 1;
        if count > 100 {
            return Err(Error::invalid(
                "Overwrite recovery exceeds its 100-operation limit.",
            ));
        }
        let receipt = record(&path)?;
        if paths(library, &receipt)?[3] != path {
            return Err(Error::invalid(
                "Overwrite journal filename does not match its identity.",
            ));
        }
        finish(library, &receipt)?;
    }
    Ok(if count > 0 {
        vec![RecoveryEntry::Message(
            "Recovered reviewed owned overwrite changes.".into(),
        )]
    } else {
        Vec::new()
    })
}

pub fn review(library: &Library, profile: &str, op: &Op) -> Result<Review> {
    library.runtime_write_guard()?;
    let _lease = library.lock(false)?;
    let folder = root(library, profile)?;
    let (files, directories) = snapshot(&folder, op)?;
    let (count, bytes) = history_prune::totals(&files);
    let mut entries = Vec::new();
    for (path, info) in files.as_object().into_iter().flatten() {
        entries.push(Entry {
            path: path.clone(),
            size: info["size"].as_u64().unwrap_or(0),
            modified: folder.join(path).metadata()?.modified()?,
            hides: String::new(),
        });
    }
    Ok(Review {
        profile_id: profile.into(),
        token: digest(&files, &directories),
        files: count,
        bytes,
        directories,
        entries,
    })
}

pub fn review_restore(library: &Library, profile: &str, id: &str, op: &Op) -> Result<Review> {
    let receipt = history(library, profile)?
        .into_iter()
        .find(|v| v.id == id && v.state == "complete")
        .ok_or_else(|| Error::invalid("Select an intact owned overwrite backup."))?;
    let plan = Review {
        profile_id: profile.into(),
        token: receipt.token.clone(),
        files: receipt.files,
        bytes: receipt.bytes,
        directories: Vec::new(),
        entries: Vec::new(),
    };
    verify(&paths(library, &receipt)?[1], &plan.token, op)?;
    Ok(plan)
}

/// Copies the reviewed overwrite into a new owned mod named `name`; returns the mod id.
pub fn copy_mod(library: &Library, plan: &Review, name: &str, op: &Op) -> Result<String> {
    library.runtime_write_guard()?;
    let path = root(library, &plan.profile_id)?;
    let (files, directories) = verify(&path, &plan.token, op)?;
    let package = package::directory(&path, op.cancel)?;
    let mapping = package
        .files()
        .into_values()
        .map(|v| (v.clone(), v))
        .collect();
    let mut options = OwnedInstall::new(name, &plan.profile_id);
    options.expected_manifest_token = Some(encoding::digest(&files, true, false));
    options.restore_directories = directories;
    library
        .owned()
        .install(Some(&package), &mapping, &options, op)
}

fn utc_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let (days, seconds) = ((now.as_secs() / 86400) as i64, now.as_secs() % 86400);
    // Civil date from the day count (proleptic Gregorian, Howard Hinnant's algorithm).
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:06}+00:00",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        now.subsec_micros()
    )
}

fn new_backup(library: &Library, plan: &Review) -> Result<Receipt> {
    if history(library, &plan.profile_id)?.len() >= 1000 {
        return Err(Error::invalid(
            "Retained overwrite history has reached its 1,000-backup limit.",
        ));
    }
    Ok(Receipt {
        version: 1,
        library: library.id().into(),
        profile: plan.profile_id.clone(),
        id: uuid::Uuid::new_v4().simple().to_string(),
        kind: "clear".into(),
        token: plan.token.clone(),
        files: plan.files,
        bytes: plan.bytes,
        created: utc_now(),
        state: "pending".into(),
        partial: false,
    })
}

/// Places every file of `files` (a manifest) from `from` under `to`, which must not have it yet.
fn place(from: &Path, to: &Path, files: &Value, op: &Op) -> Result<()> {
    for name in files.as_object().into_iter().flatten().map(|v| v.0) {
        op.check()?;
        let target = to.join(name);
        reject_links(&target)?;
        if target.exists() {
            return Err(Error::invalid(format!("{name} is in the overwrite again. Remove it first; the backup was kept.")));
        }
        std::fs::create_dir_all(target.parent().unwrap())?;
        std::fs::hard_link(from.join(name), &target).or_else(|_| std::fs::copy(from.join(name), &target).map(|_| ()))?;
    }
    Ok(())
}

fn remove(folder: &Path, files: &Value) -> Result<()> {
    for name in files.as_object().into_iter().flatten().map(|v| v.0) {
        std::fs::remove_file(folder.join(name))?;
    }
    Ok(())
}

/// Moves only `paths` of the reviewed overwrite into a retained backup; returns the backup id.
/// Needs no journal: a file leaves the overwrite only once the backup holding it is complete.
pub fn clear_files(library: &Library, plan: &Review, paths: &BTreeSet<String>, op: &Op) -> Result<String> {
    library.runtime_write_guard()?;
    recover(library)?;
    let _lease = library.lock(false)?;
    let overwrite = root(library, &plan.profile_id)?;
    let (mut files, _) = verify(&overwrite, &plan.token, op)?;
    if let Some(files) = files.as_object_mut() {
        files.retain(|name, _| paths.contains(name));
    }
    let (count, bytes) = history_prune::totals(&files);
    if count == 0 || count != paths.len() as u64 {
        return Err(Error::invalid("Select files that are in the overwrite."));
    }
    let mut receipt = Receipt { files: count, bytes, partial: true, ..new_backup(library, plan)? };
    let [_, payload, receipt_path, _] = self::paths(library, &receipt)?;
    write(&receipt_path, &receipt)?;
    place(&overwrite, &payload, &files, op)?;
    let (stored, directories) = snapshot(&payload, op)?;
    if stored != files {
        return Err(Error::invalid("The overwrite changed while it was backed up; nothing was removed."));
    }
    receipt.token = digest(&stored, &directories);
    receipt.state = "complete".into();
    write(&receipt_path, &receipt)?;
    op.hit("overwrite.stored")?;
    remove(&overwrite, &files)?;
    Ok(receipt.id)
}

/// Moves the reviewed overwrite into a retained backup; returns the backup id.
pub fn clear(library: &Library, plan: &Review, op: &Op) -> Result<String> {
    library.runtime_write_guard()?;
    recover(library)?;
    let _lease = library.lock(false)?;
    let overwrite = root(library, &plan.profile_id)?;
    verify(&overwrite, &plan.token, op)?;
    if plan.files == 0 && plan.directories.is_empty() {
        return Err(Error::invalid("Owned runtime overwrite is empty."));
    }
    let receipt = new_backup(library, plan)?;
    let [_, payload, receipt_path, journal] = paths(library, &receipt)?;
    op.check()?;
    write(&receipt_path, &receipt)?;
    write(&journal, &receipt)?;
    op.hit("overwrite.journal")?;
    let result = (|| -> Result<()> {
        op.check()?;
        library.runtime_write_guard()?;
        history_prune::rename_exclusive(&overwrite, &payload)?;
        op.hit("overwrite.placed")?;
        finish(library, &receipt)
    })();
    if let Err(error) = result {
        if !payload.exists() {
            finish(library, &receipt)?;
            return Err(error);
        }
        return Err(Error::invalid(
            "Owned overwrite was retained in backup, but finalization was interrupted. Reopen this library to recover it.",
        ));
    }
    Ok(receipt.id)
}

/// Puts the retained backup `id` back: a full one as the (empty) overwrite folder, a partial one
/// beside the files that stayed.
pub fn restore(library: &Library, id: &str, plan: &Review, op: &Op) -> Result<()> {
    library.runtime_write_guard()?;
    recover(library)?;
    let _lease = library.lock(false)?;
    let mut receipt = history(library, &plan.profile_id)?
        .into_iter()
        .find(|v| v.id == id && v.state == "complete" && v.token == plan.token)
        .ok_or_else(|| {
            Error::invalid("Overwrite backup changed or was restored already. Review it again.")
        })?;
    let [overwrite, payload, receipt_path, journal] = paths(library, &receipt)?;
    let (files, _) = verify(&payload, &plan.token, op)?;
    if receipt.partial {
        if let Some(name) = files.as_object().into_iter().flatten().map(|v| v.0).find(|name| overwrite.join(name).exists()) {
            return Err(Error::invalid(format!("{name} is in the overwrite again. Remove it first; the backup was kept.")));
        }
        place(&payload, &overwrite, &files, op)?;
        receipt.state = "restored".into();
        std::fs::remove_dir_all(&payload)?;
        return write(&receipt_path, &receipt);
    }
    if overwrite.exists() && (!overwrite.is_dir() || std::fs::read_dir(&overwrite)?.next().is_some())
    {
        return Err(Error::invalid(
            "Owned overwrite must be empty before restoration. Back up current output first; no folders are merged.",
        ));
    }
    receipt.kind = "restore".into();
    receipt.state = "pending".into();
    write(&journal, &receipt)?;
    let result = (|| -> Result<()> {
        op.check()?;
        library.runtime_write_guard()?;
        if overwrite.exists() {
            std::fs::remove_dir(&overwrite)?;
        }
        history_prune::rename_exclusive(&payload, &overwrite)?;
        op.hit("overwrite.restored")?;
        finish(library, &receipt)
    })();
    if let Err(error) = result {
        if payload.exists() {
            finish(library, &receipt)?;
            return Err(error);
        }
        return Err(Error::invalid(
            "Owned overwrite was restored, but finalization was interrupted. Reopen this library to recover it.",
        ));
    }
    Ok(())
}
