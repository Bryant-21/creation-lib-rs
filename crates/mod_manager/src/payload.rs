use crate::error::{Error, Result};
use crate::fs::{reject_links, relative_path};
use crate::library::mod_rows;
use crate::nexus::NxmLink;
use crate::op::Op;
use crate::package::{self, Package, Signature};
use crate::text::{field, fold};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const EXPORT_FILE_LIMIT: usize = 100_000;
const EXPORT_BYTE_LIMIT: u64 = 8 * 1024 * 1024 * 1024;

/// What the Nexus API says about a file link.
#[derive(Debug, Clone, Default)]
pub struct DownloadFile {
    pub file_name: String,
    pub md5: String,
    pub version: String,
}

/// The part of the Nexus client that downloads read.
pub trait NexusSource {
    fn resolve(&self, link: &NxmLink) -> Result<(DownloadFile, String)>;
    /// Returns the downloaded file's checksum.
    fn download(&self, url: &str, destination: &Path, md5: &str, op: &Op) -> Result<String>;
}

pub fn download_nexus(
    root: &Path,
    connection: &Connection,
    client: &dyn NexusSource,
    link: &NxmLink,
    op: &Op,
) -> Result<PathBuf> {
    let (game, mod_id, file_id) = link.identity();
    let existing: Vec<String> = connection
        .prepare("SELECT path FROM downloads WHERE game=? AND mod_id=? AND file_id=?")?
        .query_map(params![game, mod_id, file_id], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    for path in existing {
        let path = PathBuf::from(path);
        if path.is_file() {
            reject_links(&path)?;
            return Ok(path);
        }
    }
    op.check()?;
    let (metadata, url) = client.resolve(link)?;
    let filename = relative_path(&metadata.file_name, false)?;
    let stage = stage(root)?;
    let destination = root
        .join("downloads")
        .join(uuid::Uuid::new_v4().simple().to_string());
    reject_links(&destination)?;
    let mut moved = false;
    let result = (|| {
        let checksum = client.download(&url, &stage.join(&filename), &metadata.md5, op)?;
        op.check()?;
        connection.execute_batch("BEGIN IMMEDIATE")?;
        let committed = (|| {
            std::fs::create_dir_all(destination.parent().expect("destination has a parent"))?;
            std::fs::rename(&stage, &destination)?;
            moved = true;
            connection.execute(
                "INSERT OR REPLACE INTO downloads VALUES (?,?,?,?,?,?)",
                params![
                    game,
                    mod_id,
                    file_id,
                    destination.join(&filename).to_string_lossy(),
                    metadata.version,
                    checksum
                ],
            )?;
            op.check()
        })();
        match committed {
            Ok(()) => connection.execute_batch("COMMIT")?,
            Err(error) => {
                let _ = connection.execute_batch("ROLLBACK");
                return Err(error);
            }
        }
        Ok(destination.join(&filename))
    })();
    if result.is_err() {
        discard(root, if moved { &destination } else { &stage })?;
    }
    result
}

/// `[target, source path, size, mtime_ns]` in JSON, as a tuple.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "(String, String, u64, i128)", into = "(String, String, u64, i128)")]
pub struct ExportFile {
    pub target: String,
    pub path: String,
    pub size: u64,
    pub modified: i128,
}

impl From<(String, String, u64, i128)> for ExportFile {
    fn from((target, path, size, modified): (String, String, u64, i128)) -> Self {
        Self {
            target,
            path,
            size,
            modified,
        }
    }
}

impl From<ExportFile> for (String, String, u64, i128) {
    fn from(file: ExportFile) -> Self {
        (file.target, file.path, file.size, file.modified)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportPlan {
    pub profile_id: String,
    pub profile_name: String,
    pub files: BTreeMap<String, ExportFile>,
    pub conflicts: BTreeMap<String, Vec<String>>,
}

pub fn export_plan(connection: &Connection, profile_id: &str, op: &Op) -> Result<ExportPlan> {
    let name: Option<String> = connection
        .query_row("SELECT name FROM profiles WHERE id=?", [profile_id], |row| {
            row.get(0)
        })
        .optional()?;
    let Some(profile_name) = name else {
        return Err(Error::invalid("Select a profile first."));
    };
    let rows = mod_rows(connection, profile_id)?;
    let mut files: BTreeMap<String, ExportFile> = BTreeMap::new();
    let mut providers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        op.check()?;
        if row["enabled"].as_bool() != Some(true) || row["kind"] == "separator" {
            continue;
        }
        let source = field(&row, "source");
        let name = field(&row, "name");
        if row["kind"] == "foreign" || source.is_empty() {
            return Err(Error::invalid(format!(
                "Enabled mod {name:?} has no importable files. Disable metadata-only entries before staging."
            )));
        }
        let source = std::path::absolute(source)?;
        let package = package::directory(&source, op.cancel)?;
        for (target, relative) in package.plain_plan("", op.cancel, true)? {
            op.check()?;
            let key = fold(&target);
            if matches!(
                key.as_str(),
                "plugins.txt" | "loadorder.txt" | "archives.txt"
            ) {
                continue;
            }
            providers.entry(key.clone()).or_default().push(name.into());
            let path: PathBuf = source.join(relative).components().collect();
            let (size, modified) = package::signature(&path)?;
            files.insert(
                key,
                ExportFile {
                    target,
                    path: path.to_string_lossy().into_owned(),
                    size,
                    modified,
                },
            );
        }
    }
    if files.is_empty() {
        return Err(Error::invalid(
            "No files from enabled mods are available for staging.",
        ));
    }
    package::validate_destinations(&files.values().map(|f| f.target.clone()).collect::<Vec<_>>())?;
    if files.len() > EXPORT_FILE_LIMIT || files.values().map(|f| f.size).sum::<u64>() > EXPORT_BYTE_LIMIT
    {
        return Err(Error::invalid(
            "Profile export exceeds the 100,000-file or 8-GiB staging limit.",
        ));
    }
    providers.retain(|_, names| names.len() > 1);
    Ok(ExportPlan {
        profile_id: profile_id.into(),
        profile_name,
        files,
        conflicts: providers,
    })
}

pub fn stage(root: &Path) -> Result<PathBuf> {
    let directory = root.join(".staging");
    reject_links(&directory)?;
    let path = directory.join(format!("transaction-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&path)?;
    Ok(path)
}

pub fn discard(root: &Path, path: &Path) -> Result<()> {
    let root = std::path::absolute(root)?.canonicalize()?;
    let path = std::path::absolute(path)?;
    reject_links(&path)?;
    let resolved = path.canonicalize()?;
    if resolved == root || !resolved.starts_with(&root) {
        return Err(Error::invalid(
            "Refused to remove a path outside this owned library.",
        ));
    }
    std::fs::remove_dir_all(resolved)?;
    Ok(())
}

fn output(path: &Path) -> Result<std::fs::File> {
    reject_links(path)?;
    std::fs::create_dir_all(path.parent().expect("output path has a parent"))?;
    Ok(std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?)
}

pub struct CopySource<'a> {
    pub target: &'a str,
    pub package: &'a Package,
    pub source: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Copied {
    pub size: u64,
    pub sha256: String,
}

/// Copies every member to `destination/<target>`, returning each file's size and SHA-256.
pub fn copy_plan(
    sources: &[CopySource<'_>],
    destination: &Path,
    op: &Op,
    byte_progress: bool,
) -> Result<BTreeMap<String, Copied>> {
    let sizes = sources
        .iter()
        .map(|s| {
            s.package
                .sizes()
                .get(&fold(s.source))
                .copied()
                .ok_or_else(|| Error::invalid(format!("Installer source is missing: {}", s.source)))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut total_bytes = 0u64;
    if byte_progress {
        for size in &sizes {
            total_bytes = total_bytes
                .checked_add(*size)
                .ok_or_else(|| Error::invalid("Package size exceeds the supported limit."))?;
        }
    }
    let total_bytes = total_bytes.max(1);
    let mut completed_bytes = 0u64;
    let mut manifest = BTreeMap::new();
    for (index, item) in sources.iter().enumerate() {
        op.check()?;
        let target = relative_path(item.target, false)?;
        let path = destination.join(&target);
        let (copied, sha256) = item.package.read_with(item.source, op.cancel, |stream| {
            let mut writer = output(&path)?;
            let mut copied = 0u64;
            let mut checksum = Sha256::new();
            let mut buffer = vec![0u8; 1024 * 1024];
            loop {
                op.check()?;
                let count = stream.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                copied += count as u64;
                if copied > sizes[index] {
                    return Err(Error::invalid(format!(
                        "Source changed during copy: {}",
                        item.source
                    )));
                }
                writer.write_all(&buffer[..count])?;
                checksum.update(&buffer[..count]);
                if byte_progress {
                    op.report(
                        Some((completed_bytes + copied) as f64 / total_bytes as f64),
                        &target,
                    );
                }
            }
            writer.sync_all()?;
            Ok((copied, format!("{:x}", checksum.finalize())))
        })?;
        if copied != sizes[index] {
            return Err(Error::invalid(format!(
                "Source size changed during copy: {}",
                item.source
            )));
        }
        completed_bytes += copied;
        let amount = if byte_progress {
            completed_bytes as f64 / total_bytes as f64
        } else {
            (index + 1) as f64 / sources.len().max(1) as f64
        };
        op.report(Some(amount), &target);
        manifest.insert(
            target,
            Copied {
                size: copied,
                sha256,
            },
        );
    }
    Ok(manifest)
}

fn changed(source: &Path, expected: Signature) -> Result<bool> {
    Ok(package::signature(source)? != expected)
}

/// Stages the planned files under `root/exports/<id>` and returns that folder.
pub fn export(root: &Path, plan: &ExportPlan, op: &Op) -> Result<PathBuf> {
    let destination = root
        .join("exports")
        .join(uuid::Uuid::new_v4().simple().to_string());
    reject_links(&destination)?;
    let stage = stage(root)?;
    let result = (|| {
        let count = plan.files.len();
        for (index, file) in plan.files.values().enumerate() {
            op.check()?;
            let source = Path::new(&file.path);
            reject_links(source)?;
            let expected = (file.size, file.modified);
            if changed(source, expected)? {
                return Err(Error::invalid(format!(
                    "Source changed after the staging preview: {}",
                    source.display()
                )));
            }
            let mut reader = std::fs::File::open(source)?;
            let mut writer = output(&stage.join(relative_path(&file.target, false)?))?;
            let mut copied = 0u64;
            let mut buffer = vec![0u8; 1024 * 1024];
            loop {
                op.check()?;
                let read = reader.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                copied += read as u64;
                if copied > file.size {
                    return Err(Error::invalid(format!(
                        "Source changed during staging: {}",
                        source.display()
                    )));
                }
                writer.write_all(&buffer[..read])?;
            }
            writer.sync_all()?;
            if copied != file.size || changed(source, expected)? {
                return Err(Error::invalid(format!(
                    "Source changed during staging: {}",
                    source.display()
                )));
            }
            op.report(Some((index + 1) as f64 / count as f64), &file.target);
        }
        op.check()?;
        std::fs::create_dir_all(destination.parent().expect("destination has a parent"))?;
        std::fs::rename(&stage, &destination)?;
        Ok(destination)
    })();
    if result.is_err() {
        discard(root, &stage)?;
    }
    result
}
