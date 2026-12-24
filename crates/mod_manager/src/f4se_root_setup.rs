//! Optional placement of a target's private F4SE bootstrap files into the game root, with
//! per-file backups, a recoverable receipt and a game-folder ownership lock.

use crate::encoding::{self, digest};
use crate::error::{Error, Result};
use crate::executables::file_signature;
use crate::f4se_setup::{self, release, runtime_name};
use crate::fs::reject_links;
use crate::keys::transaction_key;
use crate::library_runtime::Library;
use crate::library_view::TargetState;
use crate::op::Op;
use crate::target_review::same_path;
use crate::target_settings::{Signature, Target, targets};
use crate::text::fold;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const LOCK: &str = ".modbox21-f4se-root.lock";
pub const MAX_FILE: u64 = 16 * 1024 * 1024;

/// Names of the running processes (case-folded); injectable so tests do not depend on the machine.
pub type Processes<'a> = &'a dyn Fn() -> Result<BTreeSet<String>>;

pub fn system_processes() -> Result<BTreeSet<String>> {
    crate::runtime_windows::runtime_process_names()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub sha256: String,
    pub size: u64,
    pub stamp: Signature,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub old: Option<FileInfo>,
    pub new: Option<FileInfo>,
}

/// `receipt.json` of one root setup; also its journal while it is pending.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub format: i64,
    pub library: String,
    pub target: String,
    pub id: String,
    pub game: String,
    pub before: Target,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Target>,
    pub state: String,
    pub files: BTreeMap<String, Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub library_id: String,
    pub target_id: String,
    pub target_signature: String,
    pub game_signature: Signature,
    /// `(name, current game-root file, replacement)`; for a restore the replacement is the original.
    pub files: Vec<(String, Option<FileInfo>, Option<FileInfo>)>,
    pub receipt_id: String,
    pub receipt_signature: String,
    pub restore: bool,
    pub temporaries: Vec<(String, FileInfo)>,
}

fn target_signature(target: &Target) -> String {
    digest(&json!(target), false, false)
}

fn stopped(processes: Processes<'_>) -> Result<()> {
    let names = processes()?;
    if ["fallout4.exe", "fallout4launcher.exe", "f4se_loader.exe"]
        .iter()
        .any(|name| names.contains(*name))
    {
        return Err(Error::invalid(
            "Close all Fallout 4 launchers, games and F4SE processes before root setup/restore.",
        ));
    }
    Ok(())
}

fn snapshot(path: &Path) -> Result<Option<FileInfo>> {
    reject_links(path)?;
    if !path.exists() {
        return Ok(None);
    }
    if !path.is_file() || std::fs::metadata(path)?.len() > MAX_FILE {
        return Err(Error::invalid(
            "F4SE root components must be regular files no larger than 16 MiB.",
        ));
    }
    let before = file_signature(path)?;
    let bytes = std::fs::read(path)?;
    if bytes.len() as u64 > MAX_FILE || file_signature(path)? != before {
        return Err(Error::invalid("F4SE root file changed while reading it."));
    }
    Ok(Some(FileInfo {
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        size: bytes.len() as u64,
        stamp: before,
    }))
}

fn matches(info: &Option<FileInfo>, expected: &Option<FileInfo>) -> bool {
    match (info, expected) {
        (None, None) => true,
        (Some(info), Some(expected)) => {
            info.sha256 == expected.sha256 && info.size == expected.size
        }
        _ => false,
    }
}

fn target_by_id(library: &Library, id: &str) -> Result<Target> {
    library
        .db(|db| targets(db.conn()))?
        .into_iter()
        .find(|v| v.id == id)
        .ok_or_else(|| Error::invalid("Select a configured FO4 target first."))
}

fn target_root(library: &Library, id: &str) -> Result<PathBuf> {
    Ok(library
        .db(|db| TargetState::open(db.conn(), library, id))?
        .root)
}

fn base_in(target_root: &Path) -> Result<PathBuf> {
    let path = target_root.join("f4se-root-history");
    reject_links(&path)?;
    Ok(path)
}

/// `<target state>/f4se-root-history`.
pub fn base(library: &Library, id: &str) -> Result<PathBuf> {
    base_in(&target_root(library, id)?)
}

fn write_record(path: &Path, record: &Receipt) -> Result<()> {
    reject_links(path)?;
    let temporary = path.with_extension("new");
    reject_links(&temporary)?;
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(serde_json::to_string(record).unwrap_or_default().as_bytes())?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn valid_info(info: &Option<FileInfo>) -> bool {
    info.as_ref().is_none_or(|info| {
        info.sha256.len() == 64
            && info
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && info.size <= MAX_FILE
    })
}

fn verify(
    value: &Receipt,
    library_id: &str,
    target_root: &Path,
    target_id: &str,
    receipt_id: &str,
) -> Result<()> {
    let before = &value.before;
    let build = before.f4se["build"]
        .as_array()
        .ok_or_else(|| Error::invalid("build"))?
        .iter()
        .map(|v| v.as_u64().and_then(|v| u32::try_from(v).ok()))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| Error::invalid("build"))?;
    let release = release(&build).ok_or_else(|| Error::invalid("release"))?;
    let mut names = BTreeSet::from(["f4se_loader.exe".to_owned(), runtime_name(&build)]);
    if release.steam_loader {
        names.insert("f4se_steam_loader.dll".into());
    }
    let actual: BTreeSet<_> = value.files.keys().cloned().collect();
    if value.format != 1
        || value.library != library_id
        || value.target != transaction_key(target_id)?
        || value.id != transaction_key(receipt_id)?
        || value.game != before.game_root
        || before.id != target_id
        || !matches!(
            value.state.as_str(),
            "pending" | "complete" | "restoring" | "restored" | "rolled-back"
        )
        || !before.managed()
        || before.f4se["root_setup"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
        || actual != names
    {
        return Err(Error::invalid("identity"));
    }
    for (name, item) in &value.files {
        let expected = before.f4se["manifest"]
            .as_object()
            .and_then(|v| v.iter().find(|(path, _)| fold(path) == fold(name)))
            .map(|(_, v)| v);
        let new_hash = item.new.as_ref().map(|v| Value::from(v.sha256.as_str()));
        if new_hash.is_none() || expected != new_hash.as_ref() {
            return Err(Error::invalid("package identity"));
        }
        if !valid_info(&item.old) || !valid_info(&item.new) {
            return Err(Error::invalid("file"));
        }
    }
    let stage = PathBuf::from(f4se_text(&before.f4se, "stage"));
    transaction_key(stage.file_name().and_then(|v| v.to_str()).unwrap_or(""))?;
    if !stage
        .parent()
        .is_some_and(|parent| same_path(parent, &target_root.join("f4se")))
    {
        return Err(Error::invalid("stage"));
    }
    if before.binary != stage.join("f4se_loader.exe").to_string_lossy()
        || f4se_text(&before.f4se, "data") != stage.join("Data").to_string_lossy()
    {
        return Err(Error::invalid("private runtime"));
    }
    if let Some(after) = &value.after {
        let mut changed = after.clone();
        changed.binary = before.binary.clone();
        changed.f4se = before.f4se.clone();
        let mut normalized = after.f4se.clone();
        let mut expected = before.f4se.clone();
        for field in ["route", "root_setup", "root_files", "reason"] {
            normalized
                .as_object_mut()
                .ok_or_else(|| Error::invalid("published target"))?
                .remove(field);
            expected
                .as_object_mut()
                .ok_or_else(|| Error::invalid("published target"))?
                .remove(field);
        }
        let root_files = after.f4se["root_files"]
            .as_array()
            .ok_or_else(|| Error::invalid("published target"))?;
        let game = PathBuf::from(&value.game);
        let listed: BTreeSet<_> = root_files
            .iter()
            .map(|v| v[0].as_str().unwrap_or("").to_owned())
            .collect();
        if changed != *before
            || normalized != expected
            || after.game_root != value.game
            || after.f4se["route"] != "game-root"
            || after.f4se["root_setup"] != value.id
            || after.binary != game.join("f4se_loader.exe").to_string_lossy()
            || listed != names
            || root_files.len() != names.len()
            || root_files.iter().any(|v| {
                !same_path(
                    Path::new(v[1].as_str().unwrap_or("")),
                    &game.join(v[0].as_str().unwrap_or("")),
                )
            })
        {
            return Err(Error::invalid("published target"));
        }
    }
    reject_links(Path::new(&value.game))?;
    Ok(())
}

fn f4se_text<'a>(f4se: &'a Value, key: &str) -> &'a str {
    f4se[key].as_str().unwrap_or("")
}

fn read_record(
    library_id: &str,
    target_root: &Path,
    target_id: &str,
    receipt_id: &str,
) -> Result<(PathBuf, Receipt)> {
    let path = base_in(target_root)?
        .join(transaction_key(receipt_id)?)
        .join("receipt.json");
    reject_links(&path)?;
    if !path.is_file() || std::fs::metadata(&path)?.len() > 128 * 1024 {
        return Err(Error::invalid(
            "Root setup receipt is missing or exceeds its size limit; preserve it for review.",
        ));
    }
    let read = (|| -> Result<Receipt> {
        let value: Receipt = serde_json::from_str(&std::fs::read_to_string(&path)?)
            .map_err(|_| Error::invalid("receipt"))?;
        verify(&value, library_id, target_root, target_id, receipt_id)?;
        Ok(value)
    })();
    match read {
        Ok(value) => Ok((path, value)),
        Err(error) if !error.is_cancelled() => Err(Error::invalid(
            "Invalid/foreign F4SE root receipt; no game files were changed.",
        )),
        Err(error) => Err(error),
    }
}

/// Reads a receipt given only the target's state folder (`<library>/.launch-targets/<id>`).
pub(crate) fn read_owned(
    owner_root: &Path,
    target_id: &str,
    receipt_id: &str,
) -> Result<Receipt> {
    let root = owner_root
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| Error::invalid("Invalid F4SE owned target context."))?;
    let marker = root.join(Library::MARKER);
    reject_links(&marker)?;
    let record = encoding::parse_json(&std::fs::read_to_string(marker)?)?;
    let library_id = record["id"].as_str().unwrap_or("");
    Ok(read_record(library_id, owner_root, target_id, receipt_id)?.1)
}

/// Every receipt of the target, oldest first (folder name order).
pub fn history(library: &Library, id: &str) -> Result<Vec<Receipt>> {
    let root = target_root(library, id)?;
    let base = base_in(&root)?;
    if !base.is_dir() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for (index, folder) in std::fs::read_dir(base)?.enumerate() {
        if index >= 64 {
            return Err(Error::invalid(
                "Root setup history exceeds 64 records; preserve it for review.",
            ));
        }
        let folder = folder?;
        reject_links(&folder.path())?;
        result.push(
            read_record(
                library.id(),
                &root,
                id,
                &folder.file_name().to_string_lossy(),
            )?
            .1,
        );
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn review_object(
    library: &Library,
    id: &str,
    target: &Target,
    game: &Path,
    files: Vec<(String, Option<FileInfo>, Option<FileInfo>)>,
    receipt_id: &str,
    receipt: Option<&Receipt>,
    restore: bool,
    temporaries: Vec<(String, FileInfo)>,
) -> Result<Review> {
    Ok(Review {
        library_id: library.id().into(),
        target_id: id.into(),
        target_signature: target_signature(target),
        game_signature: file_signature(&game.join("Fallout4.exe"))?,
        files,
        receipt_id: receipt_id.into(),
        receipt_signature: receipt
            .map(|receipt| digest(&json!(receipt), false, false))
            .unwrap_or_default(),
        restore,
        temporaries,
    })
}

/// Reviews placing the target's staged F4SE bootstrap files into its game root.
pub fn review(
    library: &Library,
    id: &str,
    processes: Processes<'_>,
    op: &Op,
) -> Result<Review> {
    library.runtime_write_guard()?;
    stopped(processes)?;
    let target = target_by_id(library, id)?;
    let game = PathBuf::from(&target.game_root);
    for other in library.db(|db| targets(db.conn()))? {
        if other.id != id
            && fold(&other.game_root) == fold(&target.game_root)
            && other.f4se["root_setup"]
                .as_str()
                .is_some_and(|v| !v.is_empty())
        {
            return Err(Error::invalid(
                "Another target owns root setup for this same physical folder; restore that setup first.",
            ));
        }
    }
    let root = target_root(library, id)?;
    let receipt_id = f4se_text(&target.f4se, "root_setup");
    if !receipt_id.is_empty() {
        let (_, receipt) = read_record(library.id(), &root, id, receipt_id)?;
        if receipt.state != "complete" {
            return Err(Error::invalid(
                "Review recovery for this unfinished root setup first.",
            ));
        }
        f4se_setup::validate_ready(&target, op, Some(&root))?;
        return review_object(
            library,
            id,
            &target,
            &game,
            Vec::new(),
            &receipt.id,
            Some(&receipt),
            false,
            Vec::new(),
        );
    }
    if !target.managed() {
        return Err(Error::invalid(
            "Prepare an official matching private F4SE package before reviewing root setup.",
        ));
    }
    reject_links(&game.join(LOCK))?;
    if game.join(LOCK).exists()
        || history(library, id)?
            .iter()
            .any(|v| matches!(v.state.as_str(), "pending" | "complete" | "restoring"))
    {
        return Err(Error::invalid(
            "Root setup/recovery already owns this game folder; review its restore first.",
        ));
    }
    f4se_setup::validate_ready(&target, op, Some(&root))?;
    let mut files = Vec::new();
    for item in target.f4se["root_files"]
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid F4SE root files."))?
    {
        op.check()?;
        let name = item[0].as_str().unwrap_or("");
        files.push((
            name.to_owned(),
            snapshot(&game.join(name))?,
            snapshot(Path::new(item[1].as_str().unwrap_or("")))?,
        ));
    }
    review_object(library, id, &target, &game, files, "", None, false, Vec::new())
}

fn game_lock<T>(
    game: &Path,
    identity: &Value,
    recovery: bool,
    body: impl FnOnce(&mut bool) -> Result<T>,
) -> Result<T> {
    let path = game.join(LOCK);
    reject_links(&path)?;
    let mut file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            file.write_all(b"0")?;
            file.write_all(identity.to_string().as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            file
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if !recovery {
                return Err(Error::invalid(
                    "Another root operation/recovery owns this game folder.",
                ));
            }
            OpenOptions::new().read(true).write(true).open(&path)?
        }
        Err(error) => return Err(error.into()),
    };
    file.try_lock().map_err(|_| {
        Error::invalid(
            "The root setup lock is busy or unavailable; no competing operation was performed.",
        )
    })?;
    file.seek(SeekFrom::Start(1))?;
    let unreadable = || {
        Error::invalid("The retained root lock is unreadable; preserve it for manual review.")
    };
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(8193)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    let lock_identity: Value = serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
    if lock_identity != *identity {
        return Err(Error::invalid(
            "The root operation lock belongs to another receipt; preserve it for review.",
        ));
    }
    let mut release = false;
    let result = body(&mut release);
    drop(file);
    if release {
        reject_links(&path)?;
        let bytes = std::fs::read(&path)?;
        if bytes.len() > 8193
            || bytes.is_empty()
            || serde_json::from_slice::<Value>(&bytes[1..]).map_err(|e| Error::invalid(e.to_string()))?
                != *identity
        {
            return Err(Error::invalid(
                "Root lock identity changed; it was retained for manual review.",
            ));
        }
        std::fs::remove_file(path)?;
    }
    result
}

/// Copies through a temporary beside the destination, verifying the bytes before replacing it.
fn copy(
    source: &Path,
    destination: &Path,
    identifier: &str,
    expected: &Option<FileInfo>,
) -> Result<()> {
    let temporary = destination
        .parent()
        .ok_or_else(|| Error::invalid("Invalid root destination."))?
        .join(format!(
            ".modbox21-f4se-{}-{}.tmp",
            transaction_key(identifier)?,
            destination.file_name().unwrap_or_default().to_string_lossy()
        ));
    reject_links(&temporary)?;
    if temporary.exists() {
        return Err(Error::invalid(
            "A retained root temporary needs reviewed recovery before retrying.",
        ));
    }
    let mut reader = std::fs::File::open(source)?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    std::io::copy(&mut reader, &mut writer)?;
    writer.flush()?;
    writer.set_modified(reader.metadata()?.modified()?)?;
    writer.sync_all()?;
    drop(writer);
    if !matches(&snapshot(&temporary)?, expected) {
        return Err(Error::invalid(
            "Root copy changed during transfer; its temporary was retained for review.",
        ));
    }
    std::fs::rename(&temporary, destination)?;
    Ok(())
}

fn backup_copy(source: &Path, destination: &Path) -> Result<()> {
    let mut reader = std::fs::File::open(source)?;
    let mut writer = std::fs::File::create(destination)?;
    std::io::copy(&mut reader, &mut writer)?;
    writer.set_modified(reader.metadata()?.modified()?)?;
    Ok(())
}

fn temporary(game: &Path, record: &Receipt, name: &str) -> PathBuf {
    game.join(format!(".modbox21-f4se-{}-{name}.tmp", record.id))
}

fn rollback(
    library: &Library,
    path: &Path,
    record: &mut Receipt,
    completed: bool,
    approved: &BTreeMap<String, FileInfo>,
    op: &Op,
) -> Result<()> {
    let game = PathBuf::from(&record.game);
    let current = target_by_id(library, &record.target)?;
    let current_digest = target_signature(&current);
    if current_digest != target_signature(&record.before)
        && record
            .after
            .as_ref()
            .is_none_or(|after| current_digest != target_signature(after))
    {
        return Err(Error::invalid(
            "Target changed outside this root transaction; recovery needs manual review.",
        ));
    }
    for (name, item) in &record.files {
        let actual = snapshot(&game.join(name))?;
        if !matches(&actual, &item.old) && !matches(&actual, &item.new) {
            return Err(Error::invalid(format!(
                "{name} changed outside this setup. It and the backup were preserved; recovery needs manual review."
            )));
        }
        if item.old.is_some()
            && !matches(&actual, &item.old)
            && !matches(
                &snapshot(&path.parent().unwrap().join("backup").join(name))?,
                &item.old,
            )
        {
            return Err(Error::invalid(
                "Root backup changed/missing; no destination was restored.",
            ));
        }
        let temp = temporary(&game, record, name);
        let info = snapshot(&temp)?;
        let listed = approved.get(temp.file_name().unwrap_or_default().to_string_lossy().as_ref());
        if info.is_some()
            && !matches(&info, &item.old)
            && !matches(&info, &item.new)
            && info.as_ref() != listed
        {
            return Err(Error::invalid(
                "Root temporary changed/incomplete; preserve it for manual review.",
            ));
        }
    }
    library.db(|db| {
        db.immediate(|tx| {
            let now = targets(tx)?
                .into_iter()
                .find(|v| v.id == record.target)
                .ok_or_else(|| Error::invalid("Select a configured FO4 target first."))?;
            if target_signature(&now) != current_digest {
                return Err(Error::invalid(
                    "Target changed before restore; review recovery again.",
                ));
            }
            record.state = "restoring".into();
            write_record(path, record)?;
            for (name, item) in &record.files {
                let temp = temporary(&game, record, name);
                if temp.exists() {
                    std::fs::remove_file(&temp)?;
                }
                if !matches(&snapshot(&game.join(name))?, &item.old) {
                    if item.old.is_none() {
                        std::fs::remove_file(game.join(name))?;
                    } else {
                        copy(
                            &path.parent().unwrap().join("backup").join(name),
                            &game.join(name),
                            &record.id,
                            &item.old,
                        )?;
                    }
                }
                op.hit("f4se_root_setup.restore-file")?;
            }
            library.runtime_write_guard()?;
            tx.execute(
                "UPDATE launch_targets SET record=? WHERE id=?",
                rusqlite::params![json!(record.before).to_string(), record.target],
            )?;
            Ok(())
        })
    })?;
    record.state = if completed { "restored" } else { "rolled-back" }.into();
    write_record(path, record)
}

fn publish(
    library: &Library,
    plan: &Review,
    record: &mut Receipt,
    path: &Path,
    backup: &Path,
    op: &Op,
    published: &mut bool,
) -> Result<Target> {
    let id = plan.target_id.as_str();
    let before = record.before.clone();
    let game = PathBuf::from(&record.game);
    let identifier = record.id.clone();
    for (name, item) in &record.files {
        op.check()?;
        if item.old.is_some() {
            backup_copy(&game.join(name), &backup.join(name))?;
            if !matches(&snapshot(&backup.join(name))?, &item.old) {
                return Err(Error::invalid(
                    "Game-root original changed during backup; no root files were replaced.",
                ));
            }
        }
    }
    if target_signature(&target_by_id(library, id)?) != plan.target_signature
        || file_signature(&game.join("Fallout4.exe"))? != plan.game_signature
    {
        return Err(Error::invalid(
            "Target/game changed during backup; review recovery again.",
        ));
    }
    op.hit("f4se_root_setup.before-copy")?;
    op.check()?;
    let stage = PathBuf::from(f4se_text(&before.f4se, "stage"));
    for (name, item) in &record.files {
        op.check()?;
        if snapshot(&game.join(name))? != item.old {
            return Err(Error::invalid(
                "Root destination changed immediately before replacement.",
            ));
        }
        if !matches(&item.old, &item.new) {
            copy(&stage.join(name), &game.join(name), &identifier, &item.new)?;
        }
        op.hit("f4se_root_setup.installed-file")?;
    }
    let root = target_root(library, id)?;
    let updated = library.db(|db| {
        db.immediate(|tx| {
            let current = targets(tx)?.into_iter().find(|v| v.id == id);
            if current.map(|v| target_signature(&v)).as_deref() != Some(plan.target_signature.as_str())
                || file_signature(&game.join("Fallout4.exe"))? != plan.game_signature
            {
                return Err(Error::invalid(
                    "Game/target changed before root setup publication.",
                ));
            }
            f4se_setup::validate_ready(&before, op, Some(&root))?;
            let mut after = before.clone();
            after.binary = game.join("f4se_loader.exe").to_string_lossy().into_owned();
            after.f4se["route"] = json!("game-root");
            after.f4se["root_setup"] = json!(identifier);
            let mut files = Vec::new();
            for name in record.files.keys() {
                files.push(json!([
                    name,
                    game.join(name).to_string_lossy(),
                    f4se_setup::stamp(&game.join(name))?
                ]));
            }
            after.f4se["root_files"] = json!(files);
            after.f4se["reason"] = json!(
                "F4SE bootstrap files use documented game-root placement with recoverable backups. Scripts stay target-owned/virtual; real game boot remains unverified."
            );
            record.after = Some(after.clone());
            write_record(path, record)?;
            op.hit("f4se_root_setup.before-publish")?;
            op.check()?;
            library.runtime_write_guard()?;
            tx.execute(
                "UPDATE launch_targets SET record=? WHERE id=?",
                rusqlite::params![json!(after).to_string(), id],
            )?;
            Ok(after)
        })
    })?;
    *published = true;
    record.state = "complete".into();
    write_record(path, record)?;
    Ok(updated)
}

/// Places the reviewed files into the game root; any failure rolls every file back.
pub fn apply(
    library: &Library,
    plan: &Review,
    accept_root_writes: bool,
    processes: Processes<'_>,
    op: &Op,
) -> Result<Target> {
    if !accept_root_writes || plan.restore {
        return Err(Error::invalid(
            "Acknowledge the reviewed game-root replacements/backups before applying setup.",
        ));
    }
    library.runtime_write_guard()?;
    stopped(processes)?;
    let _lease = library.lock(false)?;
    let id = plan.target_id.clone();
    if review(library, &id, processes, op)? != *plan || plan.library_id != library.id() {
        return Err(Error::invalid(
            "Game/target/root files changed after review; no root files were replaced.",
        ));
    }
    let target = target_by_id(library, &id)?;
    if !plan.receipt_id.is_empty() {
        return Ok(target);
    }
    let base = base(library, &id)?;
    if !base.exists() {
        std::fs::create_dir(&base)?;
    }
    if history(library, &id)?.len() >= 64 {
        return Err(Error::invalid(
            "Root setup history is full; no game files were changed.",
        ));
    }
    let identifier = uuid::Uuid::new_v4().simple().to_string();
    let folder = base.join(&identifier);
    std::fs::create_dir(&folder)?;
    let backup = folder.join("backup");
    std::fs::create_dir(&backup)?;
    let path = folder.join("receipt.json");
    let game = PathBuf::from(&target.game_root);
    let mut record = Receipt {
        format: 1,
        library: library.id().into(),
        target: id.clone(),
        id: identifier,
        game: target.game_root.clone(),
        before: target,
        after: None,
        state: "pending".into(),
        files: plan
            .files
            .iter()
            .map(|(name, old, new)| {
                (
                    name.clone(),
                    Entry {
                        old: old.clone(),
                        new: new.clone(),
                    },
                )
            })
            .collect(),
    };
    write_record(&path, &record)?;
    let identity = json!({"library":record.library,"target":record.target,"id":record.id});
    game_lock(&game, &identity, false, |release| {
        let mut published = false;
        match publish(library, plan, &mut record, &path, &backup, op, &mut published) {
            Ok(updated) => {
                *release = true;
                Ok(updated)
            }
            Err(error) if published => {
                let _ = error;
                Err(Error::invalid(
                    "Root setup committed but finalization failed. Review recovery; originals and transaction ownership were retained.",
                ))
            }
            Err(error) => {
                if let Err(failure) =
                    rollback(library, &path, &mut record, false, &BTreeMap::new(), op)
                {
                    return Err(Error::invalid(format!(
                        "Setup failed and guarded rollback needs review: {failure}. Retained receipt: {}",
                        path.display()
                    )));
                }
                *release = true;
                Err(error)
            }
        }
    })
}

/// Reviews undoing (or recovering) the target's root setup.
pub fn review_restore(
    library: &Library,
    id: &str,
    receipt_id: &str,
    processes: Processes<'_>,
    op: &Op,
) -> Result<Review> {
    library.runtime_write_guard()?;
    stopped(processes)?;
    let current = target_by_id(library, id)?;
    let eligible: Vec<_> = history(library, id)?
        .into_iter()
        .filter(|v| matches!(v.state.as_str(), "pending" | "complete" | "restoring"))
        .collect();
    let receipt_id = if receipt_id.is_empty() {
        if eligible.len() != 1 {
            return Err(Error::invalid(
                "Select the single active root setup receipt for restore/recovery.",
            ));
        }
        eligible[0].id.clone()
    } else {
        receipt_id.to_owned()
    };
    let root = target_root(library, id)?;
    let (_, record) = read_record(library.id(), &root, id, &receipt_id)?;
    if !matches!(record.state.as_str(), "pending" | "complete" | "restoring") {
        return Err(Error::invalid("This root setup was already restored/rolled back."));
    }
    let game = PathBuf::from(&record.game);
    let mut files = Vec::new();
    let mut temporaries = Vec::new();
    for (name, item) in &record.files {
        op.check()?;
        let actual = snapshot(&game.join(name))?;
        if !matches(&actual, &item.old) && !matches(&actual, &item.new) {
            return Err(Error::invalid(format!(
                "{name} was changed outside this setup. Restore will not overwrite it."
            )));
        }
        files.push((name.to_owned(), actual, item.old.clone()));
        let temp = temporary(&game, &record, name);
        if let Some(info) = snapshot(&temp)? {
            temporaries.push((
                temp.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                info,
            ));
        }
    }
    review_object(
        library,
        id,
        &current,
        &game,
        files,
        &receipt_id,
        Some(&record),
        true,
        temporaries,
    )
}

/// Restores the originals recorded by the receipt; returns the target as it was before setup.
pub fn restore(
    library: &Library,
    plan: &Review,
    accept_root_writes: bool,
    processes: Processes<'_>,
    op: &Op,
) -> Result<Target> {
    if !accept_root_writes || !plan.restore || plan.library_id != library.id() {
        return Err(Error::invalid(
            "Acknowledge the reviewed game-root restore before applying it.",
        ));
    }
    library.runtime_write_guard()?;
    stopped(processes)?;
    let id = plan.target_id.clone();
    let _lease = library.lock(false)?;
    if review_restore(library, &id, &plan.receipt_id, processes, op)? != *plan {
        return Err(Error::invalid(
            "Root restore inputs changed after review; no files were restored.",
        ));
    }
    let root = target_root(library, &id)?;
    let (path, mut record) = read_record(library.id(), &root, &id, &plan.receipt_id)?;
    let identity = json!({"library":record.library,"target":record.target,"id":record.id});
    let game = PathBuf::from(&record.game);
    game_lock(&game, &identity, true, |release| {
        if let Err(error) = op.hit("f4se_root_setup.before-restore").and_then(|_| op.check()) {
            *release = record.state == "complete";
            return Err(error);
        }
        let approved: BTreeMap<_, _> = plan.temporaries.iter().cloned().collect();
        let completed = record.state == "complete";
        rollback(library, &path, &mut record, completed, &approved, op)?;
        *release = true;
        Ok(())
    })?;
    target_by_id(library, &id)
}
