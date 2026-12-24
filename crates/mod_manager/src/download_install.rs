//! Frozen archive/destination review; importing downloads never copies their payloads.

use crate::downloads::{download_hash, hex};
use crate::error::{Error, Result};
use crate::fs::reject_links;
use crate::keys::transaction_key;
use crate::library::{self, ModRow};
use crate::library_view::LibraryView;
use crate::nexus::nexus_game_domain;
use crate::nexus_state::State;
use crate::op::Op;
use crate::package::Signature;
use crate::{encoding, text::fold};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub name: String,
    pub source: String,
    pub version: String,
    pub file_id: u64,
    pub eligible: bool,
    pub published: bool,
    pub reason: String,
    pub overlay_eligible: bool,
}

/// The Nexus identity the archive claims; zeros when it has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadMetadata {
    pub game: String,
    pub mod_id: u64,
    pub file_id: u64,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadReview {
    pub library_id: String,
    pub profile_id: String,
    pub target_id: String,
    pub path: String,
    pub signature: Signature,
    pub imported: bool,
    pub record_token: String,
    pub context_token: String,
    pub nexus: DownloadMetadata,
    pub candidates: Vec<Candidate>,
}

impl DownloadReview {
    pub fn metadata(&self) -> &DownloadMetadata {
        &self.nexus
    }

    pub fn by_id(&self) -> HashMap<&str, &Candidate> {
        self.candidates.iter().map(|c| (c.id.as_str(), c)).collect()
    }
}

struct Context {
    rows: Vec<ModRow>,
    logical: Vec<ModRow>,
    config: Value,
    token: String,
}

fn context(view: &LibraryView<'_>, connection: &Connection, profile: &str) -> Result<Context> {
    let (files, rows, config) = if view.target_id().is_some() {
        let mut parts = view
            .profile_snapshot(connection, profile, false)?
            .into_iter();
        let mut next = || {
            parts
                .next()
                .ok_or_else(|| Error::invalid("Invalid profile snapshot."))
        };
        let files = next()?["files"].take();
        let rows = serde_json::from_value(next()?)
            .map_err(|e| Error::invalid(format!("Invalid profile rows: {e}")))?;
        (files, rows, next()?)
    } else {
        let snapshot = library::profile_snapshot(connection, profile, false)?;
        (
            snapshot.profile.files,
            snapshot.rows,
            snapshot.configuration,
        )
    };
    let logical = library::rows(connection, profile)?;
    let mut settings = config.clone();
    settings
        .as_object_mut()
        .ok_or_else(|| Error::invalid("Invalid profile configuration."))?
        .remove("download_inventory");
    let token = encoding::digest(&json!([files, rows, logical, settings]), true, false);
    Ok(Context {
        rows,
        logical,
        config,
        token,
    })
}

fn absolute(path: &str) -> Result<PathBuf> {
    Ok(std::path::absolute(path)?)
}

fn text(value: &Value, field: &str) -> String {
    crate::text::field(value, field).into()
}

/// The single inventory record naming `path`, after the location checks for its kind.
fn record(
    view: &LibraryView<'_>,
    connection: &Connection,
    config: &Value,
    path: &Path,
    imported: bool,
) -> Result<Value> {
    let records = if imported {
        config
            .get("download_inventory")
            .cloned()
            .unwrap_or(json!([]))
    } else {
        serde_json::to_value(library::downloads(connection)?).expect("plain data serializes")
    };
    let key = if imported { "source" } else { "path" };
    let mut matching = Vec::new();
    for record in records
        .as_array()
        .ok_or_else(|| Error::invalid("Invalid download inventory."))?
    {
        if absolute(&text(record, key))? == *path {
            matching.push(record);
        }
    }
    if matching.len() != 1 {
        return Err(Error::invalid(
            "Download reference changed or is ambiguous. Refresh and review it again.",
        ));
    }
    let record = matching[0];
    reject_links(path)?;
    if !path.is_file()
        || !matches!(
            path.extension()
                .and_then(|s| s.to_str())
                .map(fold)
                .as_deref(),
            Some("zip" | "7z" | "rar" | "fomod")
        )
    {
        return Err(Error::invalid(
            "Download is missing or is not a supported mod archive.",
        ));
    }
    if imported {
        let root = PathBuf::from(text(&config["paths"], "download_directory"));
        if !root.is_absolute()
            || path.parent() != Some(absolute(&root.to_string_lossy())?.as_path())
        {
            return Err(Error::invalid(
                "Imported archive is outside its original MO2 download directory.",
            ));
        }
        if Some(std::fs::metadata(path)?.len()) != record["bytes"].as_u64() {
            return Err(Error::invalid(
                "Imported archive size changed. Repeat the metadata import before installing it.",
            ));
        }
    } else {
        let outside = || Error::invalid("Completed archive is outside an owned download folder.");
        let parent = path.parent().ok_or_else(outside)?;
        if parent.parent() != Some(view.base.root().join("downloads").as_path()) {
            return Err(outside());
        }
        transaction_key(parent.file_name().and_then(|v| v.to_str()).unwrap_or(""))?;
    }
    Ok(record.clone())
}

fn metadata(record: &Value, config: &Value, imported: bool) -> DownloadMetadata {
    let number = |value: &Value| value.as_u64().unwrap_or(0);
    if !imported {
        return DownloadMetadata {
            game: text(record, "game"),
            mod_id: number(&record["mod_id"]),
            file_id: number(&record["file_id"]),
            version: text(record, "version"),
        };
    }
    let fields = &record["metadata"];
    let mut game = nexus_game_domain(&text(fields, "gamename"));
    if game.is_empty() {
        game = nexus_game_domain(&text(&config["game"], "id"));
    }
    let identifier = |name| {
        let v = &fields[name];
        let raw = v
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| v.to_string());
        if raw.bytes().all(|c| c.is_ascii_digit()) {
            raw.parse::<u64>()
                .ok()
                .filter(|n| *n > 0 && *n < 1_000_000_000_000)
                .unwrap_or(0)
        } else {
            0
        }
    };
    let (mod_id, file_id) = (identifier("modid"), identifier("fileid"));
    let version = fields
        .get("version")
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string())
        })
        .unwrap_or_default();
    DownloadMetadata {
        game: if mod_id != 0 {
            game.clone()
        } else {
            String::new()
        },
        mod_id: if game.is_empty() { 0 } else { mod_id },
        file_id: if !game.is_empty() && mod_id != 0 {
            file_id
        } else {
            0
        },
        version,
    }
}

/// Freezes the archive, its Nexus identity and the profile it may update.
pub fn capture(
    view: &LibraryView<'_>,
    connection: &Connection,
    profile: &str,
    path: &Path,
    imported: bool,
    states: &BTreeMap<(String, u64), State>,
    op: &Op,
) -> Result<DownloadReview> {
    let path = absolute(&path.to_string_lossy())?;
    let Context {
        rows,
        logical,
        config,
        token,
    } = context(view, connection, profile)?;
    let record = record(view, connection, &config, &path, imported)?;
    let nexus = metadata(&record, &config, imported);
    if !imported {
        let (digest, _) = download_hash(&path, None, op)?;
        let checksum = text(&record, "checksum");
        if checksum.is_empty() || hex(&digest) != checksum {
            return Err(Error::invalid(
                "Completed archive checksum changed. Download or recover it again before installing.",
            ));
        }
    }
    let root = view.base.root();
    let originals: HashMap<&str, &ModRow> = logical.iter().map(|r| (r.id.as_str(), r)).collect();
    let state = states.get(&(nexus.game.clone(), nexus.mod_id));
    let mut candidates = Vec::new();
    for row in &rows {
        op.check()?;
        let Some(original) = originals.get(row.id.as_str()) else {
            continue;
        };
        if matches!(row.kind.as_str(), "separator" | "foreign") {
            continue;
        }
        if nexus.mod_id != 0
            && (row.nexus_game != nexus.game || row.nexus_mod_id as u64 != nexus.mod_id)
        {
            continue;
        }
        let eligible = row.kind == "owned"
            && original.kind == "owned"
            && Path::new(&row.source) == root.join("mods").join(&row.id)
            && row.source == original.source;
        let installed = u64::try_from(row.nexus_file_id).unwrap_or(0);
        let published = state.is_some_and(|state| {
            state
                .replacements(installed)
                .iter()
                .any(|file| file.id == nexus.file_id)
        });
        let mut reason = if published {
            "Published replacement"
        } else if installed != 0 && installed == nexus.file_id {
            "Same installed file"
        } else if nexus.mod_id != 0 {
            "Matching mod identity; file replacement unverified"
        } else {
            "Explicit manual destination; no Nexus identity"
        };
        let overlay = !eligible
            && matches!(row.kind.as_str(), "external" | "reference")
            && PathBuf::from(&row.source).is_dir();
        if !eligible {
            reason = if overlay {
                "Referenced source: additive owned update available; source remains read only"
            } else {
                "Source cannot be replaced; choose a new owned mod"
            };
        }
        candidates.push(Candidate {
            id: row.id.clone(),
            name: row.name.clone(),
            source: row.source.clone(),
            version: row.version.clone(),
            file_id: installed,
            eligible,
            published,
            reason: reason.into(),
            overlay_eligible: overlay,
        });
    }
    op.check()?;
    Ok(DownloadReview {
        library_id: view.library_id().into(),
        profile_id: profile.into(),
        target_id: view.target_id().unwrap_or("").into(),
        signature: crate::package::signature(&path)?,
        path: path.to_string_lossy().into_owned(),
        imported,
        record_token: encoding::digest(&record, true, false),
        context_token: token,
        nexus,
        candidates,
    })
}

/// Fails when the profile, destination metadata or archive changed since `capture`.
pub fn validate(
    view: &LibraryView<'_>,
    connection: &Connection,
    profile: &str,
    review: &DownloadReview,
    op: &Op,
) -> Result<()> {
    op.check()?;
    if view.library_id() != review.library_id
        || profile != review.profile_id
        || view.target_id().unwrap_or("") != review.target_id
    {
        return Err(Error::invalid(
            "Download target profile/folder changed. Review the destination again.",
        ));
    }
    let Context { config, token, .. } = context(view, connection, profile)?;
    let path = PathBuf::from(&review.path);
    let record = record(view, connection, &config, &path, review.imported)?;
    if token != review.context_token
        || encoding::digest(&record, true, false) != review.record_token
    {
        return Err(Error::invalid(
            "Download or destination metadata changed. Review the destination again.",
        ));
    }
    if crate::package::signature(&path)? != review.signature {
        return Err(Error::invalid(
            "Archive changed after download review. Reopen its destination review.",
        ));
    }
    Ok(())
}

/// The reviewed mod id to install over, or `""` for a new owned mod.
pub fn destination(review: &DownloadReview, mod_id: &str, overlay: bool) -> Result<String> {
    if mod_id.is_empty() {
        return Ok(String::new());
    }
    review
        .by_id()
        .get(mod_id)
        .filter(|c| if overlay { c.overlay_eligible } else { c.eligible })
        .map(|c| c.id.clone())
        .ok_or_else(|| {
            Error::invalid(
                "Select a reviewed manager-owned destination; original references cannot be replaced.",
            )
        })
}
