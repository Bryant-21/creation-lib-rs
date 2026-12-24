//! Copies an owned save (and its script-extender companion) between local profiles, retained
//! backups and reviewed external folders, journaled so an interrupted placement finishes on reopen.

use crate::error::{Error, Result};
use crate::fs::{fingerprint, reject_links, relative_path};
use crate::history_prune::{rename_exclusive, valid_digest};
use crate::keys::transaction_key;
use crate::library_runtime::{Library, RecoveryEntry};
use crate::nexus::nexus_game_domain;
use crate::op::{CancelToken, Op};
use crate::saves::{Identity, Index, identity};
use crate::text::{field as text, fold};
use crate::{encoding, executables, save_backups};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const SAVE_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
const EXTENSIONS: [&str; 5] = ["fos", "f4se", "ess", "skse", "sfs"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    pub name: String,
    pub source: String,
    pub size: u64,
    pub modified: i64,
    pub checksum: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub source_profile: String,
    pub target_profile: String,
    pub game: String,
    pub files: Vec<File>,
    #[serde(default)]
    pub source_backup: String,
    #[serde(default)]
    pub backup_token: String,
    #[serde(default)]
    pub source_folder: String,
    #[serde(default)]
    pub folder_identity: Option<Identity>,
}

pub fn root(library: &Library, profile: &str) -> Result<PathBuf> {
    Ok(library
        .root()
        .join("runtime")
        .join("profiles")
        .join(transaction_key(profile)?)
        .join("saves"))
}

fn extension(name: &str) -> String {
    fold(
        &Path::new(name)
            .extension()
            .unwrap_or_default()
            .to_string_lossy(),
    )
}

/// Component-wise, case-insensitive path equality.
fn same_path(a: &Path, b: &Path) -> bool {
    let normal = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| fold(&c.as_os_str().to_string_lossy()))
            .collect()
    };
    normal(a) == normal(b)
}

pub fn checksum(path: &Path, cancel: &CancelToken) -> Result<File> {
    reject_links(path)?;
    let too_big = || Error::invalid("Save must be an ordinary file no larger than 2 GiB.");
    if !path.is_file() {
        return Err(too_big());
    }
    let before = fingerprint(path)?;
    if before.size > SAVE_LIMIT {
        return Err(too_big());
    }
    let mut stream = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut bytes = 0u64;
    let mut block = vec![0u8; 1024 * 1024];
    loop {
        let count = stream.read(&mut block)?;
        if count == 0 {
            break;
        }
        cancel.check()?;
        bytes += count as u64;
        if bytes > before.size {
            return Err(Error::invalid(
                "Save grew beyond its reviewed size while reading.",
            ));
        }
        digest.update(&block[..count]);
    }
    cancel.check()?;
    let after = fingerprint(path)?;
    if (before.size, before.mtime_ns) != (after.size, after.mtime_ns) {
        return Err(Error::invalid("Save changed while reviewing its copy."));
    }
    Ok(File {
        name: relative_path(
            &path.file_name().unwrap_or_default().to_string_lossy(),
            false,
        )?,
        source: path.to_string_lossy().into_owned(),
        size: before.size,
        modified: before.mtime_ns as i64,
        checksum: format!("{:x}", digest.finalize()),
    })
}

fn profile_game(library: &Library, id: &str) -> Result<String> {
    Ok(nexus_game_domain(text(
        &library.profile_snapshot(id, false)?.profile.files,
        "_modbox_game",
    )))
}

fn profiles(library: &Library, plan: &Plan) -> Result<()> {
    if plan.source_backup.is_empty() && profile_game(library, &plan.source_profile)? != plan.game {
        return Err(Error::invalid(
            "Source profile game changed after save review.",
        ));
    }
    if !plan.target_profile.is_empty() {
        if profile_game(library, &plan.target_profile)? != plan.game {
            return Err(Error::invalid(
                "Save copies require profiles for the same game. Compatibility remains unverified.",
            ));
        }
        if plan.target_profile == plan.source_profile
            && plan.source_backup.is_empty()
            && plan.source_folder.is_empty()
        {
            return Err(Error::invalid(
                "Choose another local profile for a save copy.",
            ));
        }
    }
    Ok(())
}

fn folder_identity(path: &Path, expected: Option<Identity>) -> Result<()> {
    reject_links(path)?;
    let unavailable = || Error::invalid("Source save folder became unavailable. Refresh it.");
    let info = std::fs::symlink_metadata(path).map_err(|_| unavailable())?;
    let current = identity(path).map_err(|_| unavailable())?;
    if !info.is_dir() || Some(current) != expected {
        return Err(Error::invalid(
            "Source save folder changed identity after inventory. Refresh it.",
        ));
    }
    Ok(())
}

fn source_root(library: &Library, plan: &Plan) -> Result<PathBuf> {
    if !plan.source_backup.is_empty() {
        if !plan.source_folder.is_empty() {
            return Err(Error::invalid(
                "Save copy cannot combine backup and external source identities.",
            ));
        }
        return Ok(library
            .root()
            .join(".save-history")
            .join(transaction_key(&plan.source_profile)?)
            .join(transaction_key(&plan.source_backup)?));
    }
    if !plan.source_folder.is_empty() {
        let path = PathBuf::from(&plan.source_folder);
        if !path.is_absolute() || !executables::local_mod_target(&path)? {
            return Err(Error::invalid(
                "Source save folder must be the reviewed absolute path.",
            ));
        }
        folder_identity(&path, plan.folder_identity)?;
        return Ok(path);
    }
    root(library, &plan.source_profile)
}

fn companion_set(directory: &Path, files: &[File]) -> Result<()> {
    let save = &files[0].name;
    let kind = extension(save);
    if kind == "sfs" {
        return Ok(());
    }
    let expected_name = fold(
        &Path::new(save)
            .with_extension(if kind == "fos" { "f4se" } else { "skse" })
            .to_string_lossy(),
    );
    let expected = files
        .iter()
        .skip(1)
        .map(|v| fold(&v.name))
        .collect::<BTreeSet<_>>();
    let mut found = Vec::new();
    if directory.is_dir() {
        for (count, entry) in std::fs::read_dir(directory)?.enumerate() {
            if count >= 100_000 {
                return Err(Error::invalid("Save source exceeds its directory limit."));
            }
            let name = fold(&entry?.file_name().to_string_lossy());
            if name == expected_name {
                found.push(name);
            }
        }
    }
    if found.len() != expected.len() || found.into_iter().collect::<BTreeSet<_>>() != expected {
        return Err(Error::invalid(
            "Save companion appeared, disappeared or became ambiguous after review. Refresh it.",
        ));
    }
    Ok(())
}

fn names_available<'a>(destination: &Path, names: impl Iterator<Item = &'a str>) -> Result<()> {
    reject_links(destination)?;
    let names = names.map(fold).collect::<BTreeSet<_>>();
    if destination.exists() {
        for (count, entry) in std::fs::read_dir(destination)?.enumerate() {
            if count >= 100_000 {
                return Err(Error::invalid(
                    "Save destination exceeds its directory limit.",
                ));
            }
            if names.contains(&fold(&entry?.file_name().to_string_lossy())) {
                return Err(Error::invalid(
                    "A destination save or companion already exists. No file was replaced.",
                ));
            }
        }
    }
    Ok(())
}

/// Fails if any of `files` already exists in `destination`.
pub fn available(destination: &Path, files: &[File]) -> Result<()> {
    names_available(destination, files.iter().map(|v| v.name.as_str()))
}

fn write_replacing(path: &Path, record: &Value) -> Result<()> {
    reject_links(path)?;
    let temporary = path.with_extension("tmp");
    reject_links(&temporary)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    file.write_all(encoding::encode(record, true, true).as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn paths(library: &Library, record: &Value) -> Result<[PathBuf; 3]> {
    if record["version"] != 1 || text(record, "library") != library.id() {
        return Err(Error::invalid(
            "Foreign save copy journal; manual review is required.",
        ));
    }
    let id = transaction_key(text(record, "id"))?;
    let target = transaction_key(text(record, "target"))?;
    let files = record["files"]
        .as_array()
        .filter(|v| (1..=2).contains(&v.len()))
        .ok_or_else(|| Error::invalid("Invalid save copy journal file count."))?;
    let mut names = BTreeSet::new();
    for item in files {
        let name = relative_path(text(item, "name"), false)?;
        if name.contains('/')
            || !EXTENSIONS.contains(&extension(&name).as_str())
            || !names.insert(fold(&name))
        {
            return Err(Error::invalid("Invalid save copy journal filename."));
        }
        if item["size"].as_u64().is_none_or(|v| v > SAVE_LIMIT)
            || !valid_digest(text(item, "checksum"))
        {
            return Err(Error::invalid("Invalid save copy journal fingerprint."));
        }
    }
    let base = library.root();
    let result = [
        base.join(".save-transfers").join(format!("{id}.json")),
        base.join(".staging").join(format!("save-{id}")),
        root(library, &target)?,
    ];
    for path in &result {
        reject_links(path)?;
    }
    Ok(result)
}

fn matches(path: &Path, item: &Value) -> Result<bool> {
    Ok(path.is_file()
        && std::fs::metadata(path)?.len() == item["size"].as_u64().unwrap_or(u64::MAX)
        && checksum(path, &CancelToken::new())?.checksum == text(item, "checksum"))
}

fn place(library: &Library, record: &Value, op: &Op) -> Result<()> {
    let [journal, stage, destination] = paths(library, record)?;
    std::fs::create_dir_all(&destination)?;
    for item in record["files"].as_array().unwrap() {
        let source = stage.join(text(item, "name"));
        let target = destination.join(text(item, "name"));
        reject_links(&target)?;
        if target.exists() {
            if source.exists() || !matches(&target, item)? {
                return Err(Error::invalid(
                    "Save recovery destination is occupied or changed; files and journal were retained for review.",
                ));
            }
        } else {
            names_available(&destination, std::iter::once(text(item, "name")))?;
            if !matches(&source, item)? {
                return Err(Error::invalid(
                    "Staged save is missing or changed; recovery requires manual review.",
                ));
            }
            rename_exclusive(&source, &target)?;
        }
        op.hit("save_transfer.placed")?;
    }
    if stage.exists() {
        std::fs::remove_dir(stage)?;
    }
    std::fs::remove_file(journal)?;
    Ok(())
}

/// Finishes interrupted copies; does nothing while a native runtime is active.
pub fn recover(library: &Library, op: &Op) -> Result<Vec<RecoveryEntry>> {
    if library.runtime_active()? {
        return Ok(Vec::new());
    }
    let directory = library.root().join(".save-transfers");
    reject_links(&directory)?;
    if !directory.exists() {
        return Ok(Vec::new());
    }
    let _lease = library.lock(false)?;
    let mut messages = Vec::new();
    for (count, path) in std::fs::read_dir(&directory)?.enumerate() {
        if count >= 1000 {
            return Err(Error::invalid(
                "Save recovery exceeds its 1,000-journal limit.",
            ));
        }
        let path = path?.path();
        reject_links(&path)?;
        if path.extension().is_none_or(|v| v != "json") {
            continue;
        }
        if std::fs::metadata(&path)?.len() > 4096 {
            return Err(Error::invalid(
                "Oversized save copy journal; manual review is required.",
            ));
        }
        let result = (|| -> Result<()> {
            let record = encoding::parse_json(&std::fs::read_to_string(&path)?)?;
            if paths(library, &record)?[0] != path {
                return Err(Error::invalid(
                    "Save recovery journal identity differs from its filename.",
                ));
            }
            library.profile_snapshot(text(&record, "target"), false)?;
            place(library, &record, op)
        })();
        if let Err(error) = result {
            return Err(Error::invalid(format!(
                "Save copy recovery stopped without replacing files: {error}"
            )));
        }
        messages.push(RecoveryEntry::Message(
            "Completed interrupted copy of an owned save and its companion.".into(),
        ));
    }
    Ok(messages)
}

/// Reviews copying `path` from an inventory into `target` (empty: a retained backup).
pub fn review(
    library: &Library,
    index: &Index,
    path: &str,
    target: &str,
    cancel: &CancelToken,
) -> Result<Plan> {
    let selected = index.files.iter().find(|file| file.path == path);
    let expected_root = if index.external {
        PathBuf::from(&index.root)
    } else {
        root(library, &index.profile_id)?
    };
    let source = PathBuf::from(path);
    let Some(save) = selected.filter(|_| {
        same_path(source.parent().unwrap_or(Path::new("")), &expected_root)
    }) else {
        return Err(Error::invalid(
            "Refresh and select a save in this profile's displayed inventory.",
        ));
    };
    if index.external {
        folder_identity(&expected_root, index.identity)?;
    }
    let item = checksum(&source, cancel)?;
    if item.size != save.size || item.modified != save.modified {
        return Err(Error::invalid(
            "Save changed after inventory; refresh it before copying.",
        ));
    }
    let mut files = vec![item];
    if !save.companion.is_empty() {
        let companion = PathBuf::from(&save.companion);
        let suffix = if extension(path) == "fos" { "f4se" } else { "skse" };
        let expected = source.with_extension(suffix);
        if !same_path(
            companion.parent().unwrap_or(Path::new("")),
            source.parent().unwrap_or(Path::new("")),
        ) || fold(&companion.file_name().unwrap_or_default().to_string_lossy())
            != fold(&expected.file_name().unwrap_or_default().to_string_lossy())
        {
            return Err(Error::invalid(
                "Save companion identity does not match its owned save.",
            ));
        }
        files.push(checksum(&companion, cancel)?);
    }
    let plan = Plan {
        source_profile: index.profile_id.clone(),
        target_profile: target.into(),
        game: index.game.clone(),
        files,
        source_backup: String::new(),
        backup_token: String::new(),
        source_folder: if index.external {
            expected_root.to_string_lossy().into_owned()
        } else {
            String::new()
        },
        folder_identity: if index.external { index.identity } else { None },
    };
    profiles(library, &plan)?;
    if !target.is_empty() {
        available(&root(library, target)?, &plan.files)?;
    }
    cancel.check()?;
    Ok(plan)
}

fn stage_copy(item: &File, source: &Path, stage: &Path, op: &Op) -> Result<()> {
    let mut incoming = std::fs::File::open(source)?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(stage.join(&item.name))?;
    let mut digest = Sha256::new();
    let mut copied = 0u64;
    let mut chunk = vec![0u8; 1024 * 1024];
    loop {
        let count = incoming.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        op.check()?;
        copied += count as u64;
        if copied > item.size {
            return Err(Error::invalid(
                "Save grew beyond its reviewed size while staging.",
            ));
        }
        digest.update(&chunk[..count]);
        output.write_all(&chunk[..count])?;
    }
    output.sync_all()?;
    if format!("{:x}", digest.finalize()) != item.checksum
        || checksum(source, op.cancel)? != *item
    {
        return Err(Error::invalid("Save changed while staging its copy."));
    }
    Ok(())
}

/// Copies the reviewed pair. Returns the destination folder (the retained-backup bundle when
/// the plan has no target profile).
pub fn apply(library: &Library, plan: &Plan, op: &Op) -> Result<PathBuf> {
    if library.runtime_active()? {
        return Err(Error::invalid(
            "Close the native runtime before copying owned saves.",
        ));
    }
    recover(library, op)?;
    let _lease = library.lock(false)?;
    profiles(library, plan)?;
    if !plan.source_backup.is_empty() {
        save_backups::validate(library, plan, op.cancel)?;
    }
    let expected_root = source_root(library, plan)?;
    let files = &plan.files;
    if !(1..=2).contains(&files.len()) {
        return Err(Error::invalid(
            "Choose one save and its optional extender companion.",
        ));
    }
    let mut names = BTreeSet::new();
    for item in files {
        let name = relative_path(&item.name, false)?;
        if name.contains('/')
            || !names.insert(fold(&name))
            || !EXTENSIONS.contains(&extension(&name).as_str())
        {
            return Err(Error::invalid(
                "Choose ordinary owned save and companion filenames.",
            ));
        }
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let stage = library.root().join(".staging").join(format!("save-{id}"));
    reject_links(&stage)?;
    let target = plan.target_profile.as_str();
    if !target.is_empty() {
        available(&root(library, target)?, files)?;
    }
    std::fs::create_dir(&stage)?;
    let mut committed = false;
    let mut journal: Option<PathBuf> = None;
    let result = (|| -> Result<PathBuf> {
        companion_set(&expected_root, files)?;
        for item in files {
            let source = PathBuf::from(&item.source);
            if !same_path(source.parent().unwrap_or(Path::new("")), &expected_root)
                || item.name
                    != relative_path(
                        &source.file_name().unwrap_or_default().to_string_lossy(),
                        false,
                    )?
            {
                return Err(Error::invalid("Only canonical owned saves can be copied."));
            }
            if checksum(&source, op.cancel)? != *item {
                return Err(Error::invalid("Save or companion changed after copy review."));
            }
            stage_copy(item, &source, &stage, op)?;
            op.hit("save_transfer.staged")?;
            op.report(None, &format!("Copied {}", item.name));
        }
        op.check()?;
        source_root(library, plan)?;
        companion_set(&expected_root, files)?;
        if library.runtime_active()? {
            return Err(Error::invalid(
                "A native runtime started during save copy review.",
            ));
        }
        if target.is_empty() {
            let destination = library
                .root()
                .join(".save-history")
                .join(transaction_key(&plan.source_profile)?)
                .join(&id);
            reject_links(&destination)?;
            std::fs::create_dir_all(destination.parent().unwrap())?;
            write_replacing(
                &stage.join("receipt.json"),
                &json!({"version":1,"game":plan.game,"profile":plan.source_profile,"files":files}),
            )?;
            op.check()?;
            rename_exclusive(&stage, &destination)?;
            committed = true;
            return Ok(destination);
        }
        let record = json!({
            "version": 1,
            "library": library.id(),
            "id": id,
            "target": target,
            "files": files.iter().map(|v| json!({"name":v.name,"size":v.size,"checksum":v.checksum})).collect::<Vec<_>>(),
        });
        let path = paths(library, &record)?[0].clone();
        journal = Some(path.clone());
        std::fs::create_dir_all(path.parent().unwrap())?;
        write_replacing(&path, &record)?;
        place(library, &record, op)?;
        committed = true;
        root(library, target)
    })();
    let pending = journal.as_ref().is_some_and(|v| v.exists());
    let result = match result {
        Err(_) if pending => Err(Error::invalid(
            "Save copy placement was interrupted. Reopen the library to finish the owned pair; source saves and existing destination files were preserved.",
        )),
        other => other,
    };
    if !committed && !pending && stage.exists() {
        for path in std::fs::read_dir(&stage)? {
            let path = path?.path();
            reject_links(&path)?;
            std::fs::remove_file(path)?;
        }
        std::fs::remove_dir(stage)?;
    }
    result
}
