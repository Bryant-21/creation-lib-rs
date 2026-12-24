use crate::error::{Error, Result};
use crate::fs::{fingerprint, reject_links, relative_path};
use crate::history_prune::valid_digest;
use crate::keys::transaction_key;
use crate::library_runtime::Library;
use crate::nexus::nexus_game_domain;
use crate::op::{CancelToken, Op};
use crate::save_transfer::{self, Plan};
use crate::text::{field as text, fold};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backup {
    pub id: String,
    pub profile: String,
    pub game: String,
    pub names: Vec<String>,
    pub sizes: Vec<u64>,
    pub checksums: Vec<String>,
    pub modified: i64,
    pub token: String,
}

pub fn root(library: &Library, profile: &str, id: &str) -> Result<PathBuf> {
    let path = library
        .root()
        .join(".save-history")
        .join(transaction_key(profile)?)
        .join(transaction_key(id)?);
    reject_links(&path)?;
    Ok(path)
}

/// Reads and validates one retained bundle's receipt.
pub fn read(library: &Library, profile: &str, id: &str) -> Result<Backup> {
    let directory = root(library, profile, id)?;
    let receipt = directory.join("receipt.json");
    reject_links(&receipt)?;
    if !receipt.is_file() {
        return Err(Error::invalid("Save backup has no ordinary owned receipt."));
    }
    let before = fingerprint(&receipt)?;
    let mut data = Vec::new();
    std::fs::File::open(&receipt)?
        .take(65537)
        .read_to_end(&mut data)?;
    let after = fingerprint(&receipt)?;
    reject_links(&receipt)?;
    if data.len() > 65536
        || (before.size, before.mtime_ns, before.index) != (after.size, after.mtime_ns, after.index)
    {
        return Err(Error::invalid(
            "Save backup receipt is oversized or changed while reading.",
        ));
    }
    let inspected = (|| -> Result<Backup> {
        let record: Value =
            serde_json::from_slice(&data).map_err(|e| Error::invalid(e.to_string()))?;
        if record["version"] != 1 || record["profile"] != profile || text(&record, "game").is_empty()
        {
            return Err(Error::invalid("ownership or game"));
        }
        let files = record["files"]
            .as_array()
            .filter(|v| (1..=2).contains(&v.len()))
            .ok_or_else(|| Error::invalid("file count"))?;
        let (mut names, mut sizes, mut checksums) = (Vec::new(), Vec::new(), Vec::new());
        for item in files {
            let name = relative_path(text(item, "name"), false)?;
            let size = item["size"]
                .as_u64()
                .filter(|v| *v <= 2 * 1024 * 1024 * 1024)
                .ok_or_else(|| Error::invalid("fingerprint"))?;
            let hash = text(item, "checksum");
            if name.contains('/') || !valid_digest(hash) {
                return Err(Error::invalid("fingerprint"));
            }
            names.push(name);
            sizes.push(size);
            checksums.push(hash.to_string());
        }
        let save = PathBuf::from(&names[0]);
        let extension = fold(save.extension().and_then(|v| v.to_str()).unwrap_or(""));
        if !["fos", "ess", "sfs"].contains(&extension.as_str()) {
            return Err(Error::invalid("save extension"));
        }
        if names.len() == 2
            && (extension == "sfs"
                || fold(&names[1])
                    != fold(
                        &save
                            .with_extension(if extension == "fos" { "f4se" } else { "skse" })
                            .to_string_lossy(),
                    ))
        {
            return Err(Error::invalid("companion identity"));
        }
        let mut allowed = names.iter().map(|v| fold(v)).collect::<BTreeSet<_>>();
        allowed.insert("receipt.json".into());
        let mut seen = BTreeSet::new();
        for (count, entry) in std::fs::read_dir(&directory)?.enumerate() {
            let entry = entry?;
            let name = fold(&entry.file_name().to_string_lossy());
            if count >= 4 || !allowed.contains(&name) || !seen.insert(name) {
                return Err(Error::invalid("unexpected or ambiguous bundle member"));
            }
            reject_links(&entry.path())?;
            if !entry.file_type()?.is_file() {
                return Err(Error::invalid("non-file bundle member"));
            }
        }
        if seen != allowed {
            return Err(Error::invalid("missing bundle member"));
        }
        Ok(Backup {
            id: id.into(),
            profile: profile.into(),
            game: text(&record, "game").into(),
            names,
            sizes,
            checksums,
            modified: before.mtime_ns as i64,
            token: format!("{:x}", Sha256::digest(&data)),
        })
    })();
    inspected
        .map_err(|error| Error::invalid(format!("Save backup receipt is invalid: {error}.")))
}

/// Every retained bundle of a profile, newest first.
pub fn inventory(library: &Library, profile: &str, op: &Op) -> Result<Vec<Backup>> {
    let directory = library
        .root()
        .join(".save-history")
        .join(transaction_key(profile)?);
    reject_links(&directory)?;
    let mut result = Vec::new();
    if directory.exists() {
        for (count, entry) in std::fs::read_dir(directory)?.enumerate() {
            op.check()?;
            if count >= 1000 {
                return Err(Error::invalid(
                    "Save backup inventory exceeds its 1,000-bundle limit.",
                ));
            }
            let entry = entry?;
            reject_links(&entry.path())?;
            if !entry.file_type()?.is_dir() {
                return Err(Error::invalid(
                    "Unexpected member in owned save backup history.",
                ));
            }
            result.push(read(
                library,
                profile,
                &transaction_key(&entry.file_name().to_string_lossy())?,
            )?);
        }
    }
    op.check()?;
    op.report(
        Some(1.0),
        &format!("Read {} owned save backup receipts", result.len()),
    );
    result.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.id.cmp(&b.id)));
    Ok(result)
}

/// Reviews restoring a retained bundle into the local `target_profile`.
pub fn review(
    library: &Library,
    profile: &str,
    id: &str,
    target: &str,
    cancel: &CancelToken,
) -> Result<Plan> {
    let backup = read(library, profile, id)?;
    let game = nexus_game_domain(text(
        &library.profile_snapshot(target, false)?.profile.files,
        "_modbox_game",
    ));
    if game != backup.game {
        return Err(Error::invalid(
            "Save backup restores require a local profile for the same game. Compatibility is unverified.",
        ));
    }
    let directory = root(library, profile, id)?;
    let mut files = Vec::new();
    for (index, name) in backup.names.iter().enumerate() {
        let file = save_transfer::checksum(&directory.join(name), cancel)?;
        if file.size != backup.sizes[index] || file.checksum != backup.checksums[index] {
            return Err(Error::invalid(
                "Retained save backup bytes no longer match its receipt.",
            ));
        }
        files.push(file);
    }
    if read(library, profile, id)? != backup {
        return Err(Error::invalid(
            "Save backup changed while reviewing its restore.",
        ));
    }
    save_transfer::available(&save_transfer::root(library, target)?, &files)?;
    cancel.check()?;
    Ok(Plan {
        source_profile: profile.into(),
        target_profile: target.into(),
        game: backup.game,
        files,
        source_backup: id.into(),
        backup_token: backup.token,
        source_folder: String::new(),
        folder_identity: None,
    })
}

/// Rejects a restore plan whose backup or target changed since `review`.
pub fn validate(library: &Library, plan: &Plan, cancel: &CancelToken) -> Result<()> {
    if plan.target_profile.is_empty() {
        return Err(Error::invalid(
            "Choose a local profile for backup restoration.",
        ));
    }
    let current = review(
        library,
        &plan.source_profile,
        &plan.source_backup,
        &plan.target_profile,
        cancel,
    )?;
    if current != *plan {
        return Err(Error::invalid(
            "Save backup changed after restore review. Review it again.",
        ));
    }
    Ok(())
}
