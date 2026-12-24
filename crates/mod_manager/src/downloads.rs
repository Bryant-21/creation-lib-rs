use crate::error::{Error, Result};
use crate::fs::{reject_links, relative_path};
use crate::keys::transaction_key;
use crate::lease::FileLease;
use crate::library_runtime::Library;
use crate::nexus::{NxmLink, mod_identity, nexus_error};
use crate::op::Op;
use crate::{db::records, encoding};
use md5::Md5;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

pub const LIMIT: u64 = 8 * 1024u64.pow(3);
const ARCHIVE_EXTENSIONS: [&str; 4] = ["zip", "7z", "rar", "fomod"];

/// Called with the stored job after every successful `DownloadQueue::store`.
pub type Observer = dyn Fn(&DownloadJob) + Send + Sync;

/// The persisted checkpoint of one transfer; unknown fields are dropped on store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobRecord {
    pub filename: String,
    pub version: String,
    pub bytes: u64,
    pub total: u64,
    pub etag: String,
    pub sha256: String,
    pub md5: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadJob {
    pub id: String,
    pub game: String,
    pub mod_id: u64,
    pub file_id: u64,
    pub state: String,
    pub record: JobRecord,
}

pub fn hex(digest: &Sha256) -> String {
    format!("{:x}", digest.clone().finalize())
}

pub fn archive_filename(name: &str) -> bool {
    !name.contains('/')
        && ARCHIVE_EXTENSIONS.contains(
            &name
                .rsplit('.')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str(),
        )
}

/// The value when it is a strong ETag (`"..."` of visible ASCII), else `""`.
pub fn download_etag(value: &str) -> String {
    if !(3..=256).contains(&value.len())
        || !value.starts_with('"')
        || !value.ends_with('"')
        || !value.as_bytes()[1..value.len() - 1]
            .iter()
            .all(|b| *b == 0x21 || (0x23..=0x7e).contains(b))
    {
        return String::new();
    }
    value.into()
}

/// SHA-256 of the first `size` bytes (the whole file when `None`) and the byte count.
pub fn download_hash(path: &Path, size: Option<u64>, op: &Op) -> Result<(Sha256, u64)> {
    let mut digest = Sha256::new();
    let mut read = 0u64;
    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0u8; 1024 * 1024];
    while size.is_none_or(|size| read < size) {
        op.check()?;
        let length = size
            .map(|size| (size - read).min(buffer.len() as u64) as usize)
            .unwrap_or(buffer.len());
        let count = file.read(&mut buffer[..length])?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        read += count as u64;
        if read > LIMIT {
            return Err(Error::invalid(
                "Owned download exceeds the 8 GiB safety limit.",
            ));
        }
    }
    if size.is_some_and(|size| read != size) {
        return Err(Error::invalid(
            "Owned partial data is shorter than its saved checkpoint.",
        ));
    }
    Ok((digest, read))
}

pub fn download_verify_md5(partial: &Path, md5: &str, op: &Op) -> Result<()> {
    if md5.is_empty() {
        return Ok(());
    }
    let mut file = std::fs::File::open(partial)?;
    let mut digest = Md5::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        op.check()?;
        digest.update(&buffer[..count]);
    }
    if format!("{:x}", digest.finalize()) != md5.to_ascii_lowercase() {
        return Err(nexus_error(
            "Downloaded archive failed its Nexus checksum. Remove the queued download and retry.",
        ));
    }
    Ok(())
}

/// `(partial file, final folder)` of a queued download; creates `downloads/.partials`.
pub fn download_paths(root: &Path, id: &str) -> Result<(PathBuf, PathBuf)> {
    let id = transaction_key(id)?;
    let partials = root.join("downloads/.partials");
    reject_links(&partials)?;
    std::fs::create_dir_all(&partials)?;
    let partial = partials.join(format!("{id}.part"));
    let folder = root.join("downloads").join(id);
    reject_links(&partial)?;
    reject_links(&folder)?;
    Ok((partial, folder))
}

pub fn download_lock(root: &Path, id: &str) -> Result<FileLease> {
    let directory = root.join("downloads/.locks");
    reject_links(&directory)?;
    std::fs::create_dir_all(&directory)?;
    let path = directory.join(format!("{}.lock", transaction_key(id)?));
    FileLease::acquire(&path, false).map_err(|error| match error {
        Error::Invalid(_) => {
            Error::invalid("Another transfer owns this download. Wait or pause it before retrying.")
        }
        other => other,
    })
}

/// Per-download process lock; independent downloads overlap, a runtime blocks all of them.
pub fn job_lock(library: &Library, id: &str) -> Result<FileLease> {
    library.runtime_write_guard()?;
    download_lock(library.root(), id)
}

fn job_from(mut row: serde_json::Value) -> Result<DownloadJob> {
    row["record"] = encoding::parse_json(crate::text::field(&row, "record"))?;
    serde_json::from_value(row).map_err(|e| Error::invalid(format!("Invalid download record: {e}")))
}

#[derive(Clone, Copy)]
pub struct DownloadQueue<'a> {
    pub library: &'a Library,
    pub observer: Option<&'a Observer>,
}

impl<'a> DownloadQueue<'a> {
    pub fn new(library: &'a Library) -> Self {
        Self {
            library,
            observer: None,
        }
    }

    pub fn with_observer(mut self, observer: Option<&'a Observer>) -> Self {
        self.observer = observer;
        self
    }

    /// Newest first.
    pub fn records(&self) -> Result<Vec<DownloadJob>> {
        self.library.db(|db| {
            let conn = db.conn();
            if records(
                conn,
                "SELECT name FROM sqlite_master WHERE type='table' AND name='download_jobs'",
                [],
            )?
            .is_empty()
            {
                return Ok(vec![]);
            }
            records(conn, "SELECT * FROM download_jobs ORDER BY rowid DESC", [])?
                .into_iter()
                .map(job_from)
                .collect()
        })
    }

    pub fn get(&self, id: &str) -> Result<DownloadJob> {
        transaction_key(id)?;
        self.library.db(|db| {
            records(db.conn(), "SELECT * FROM download_jobs WHERE id=?", [id])?
                .into_iter()
                .next()
                .map(job_from)
                .unwrap_or_else(|| Err(Error::invalid("This queued download is unavailable.")))
        })
    }

    /// Queues the file (or returns the id it already has); a cached owned archive is adopted as
    /// a complete job after its checksum is verified.
    pub fn enqueue(&self, link: &NxmLink, op: &Op) -> Result<String> {
        mod_identity(&link.game, &json!(link.mod_id))?;
        if !(1..1_000_000_000_000).contains(&link.file_id) {
            return Err(nexus_error(
                "This download has no supported Nexus file identity.",
            ));
        }
        let _lease = self.library.lock(false)?;
        let root = self.library.root();
        self.library.db(|db| {
            db.immediate(|tx| {
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT id FROM download_jobs WHERE game=? AND mod_id=? AND file_id=?",
                        params![link.game, link.mod_id, link.file_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(id) = existing {
                    return Ok(id);
                }
                if tx.query_row("SELECT count(*) FROM download_jobs", [], |r| r.get::<_, i64>(0))?
                    >= 1000
                {
                    return Err(Error::invalid(
                        "Download history is full. Remove a queued/history entry before adding another.",
                    ));
                }
                let mut identifier = uuid::Uuid::new_v4().simple().to_string();
                let mut state = "queued";
                let mut record = JobRecord::default();
                let cached: Option<(String, String, String)> = tx
                    .query_row(
                        "SELECT path,version,checksum FROM downloads WHERE game=? AND mod_id=? AND file_id=?",
                        params![link.game, link.mod_id, link.file_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                if let Some((path, version, checksum)) = cached {
                    let path = PathBuf::from(path);
                    reject_links(&path)?;
                    if path.is_file() {
                        let folder = path.parent().expect("a file has a parent");
                        let key = folder.file_name().and_then(|v| v.to_str()).unwrap_or("");
                        if folder.parent() != Some(root.join("downloads").as_path())
                            || transaction_key(key).is_err()
                        {
                            return Err(Error::invalid(
                                "The cached Nexus archive is outside an owned download folder.",
                            ));
                        }
                        let (digest, size) = download_hash(&path, None, op)?;
                        if hex(&digest) != checksum {
                            return Err(Error::invalid(
                                "Cached Nexus archive changed. Review the owned download before requesting it again.",
                            ));
                        }
                        identifier = key.into();
                        state = "complete";
                        record = JobRecord {
                            filename: relative_path(
                                path.file_name().and_then(|v| v.to_str()).unwrap_or(""),
                                false,
                            )?,
                            version,
                            bytes: size,
                            total: size,
                            sha256: hex(&digest),
                            ..JobRecord::default()
                        };
                    }
                }
                tx.execute(
                    "INSERT INTO download_jobs VALUES (?,?,?,?,?,?)",
                    params![
                        identifier,
                        link.game,
                        link.mod_id,
                        link.file_id,
                        state,
                        serde_json::to_string(&record).expect("plain data serializes")
                    ],
                )?;
                op.check()?;
                Ok(identifier)
            })
        })
    }

    /// Persists `record` as the job's checkpoint and updates `job` to match.
    pub fn store(&self, job: &mut DownloadJob, state: &str, record: &JobRecord) -> Result<()> {
        let changed = self.library.db(|db| {
            db.transaction(|tx| {
                Ok(tx.execute(
                    "UPDATE download_jobs SET state=?,record=? WHERE id=?",
                    params![
                        state,
                        serde_json::to_string(record).expect("plain data serializes"),
                        job.id
                    ],
                )?)
            })
        })?;
        if changed == 0 {
            return Err(Error::invalid(
                "The queued download was removed during its operation.",
            ));
        }
        job.state = state.into();
        job.record = record.clone();
        if let Some(observer) = self.observer {
            observer(job);
        }
        Ok(())
    }

    /// Verifies the committed checkpoint, moves the archive into its folder and registers it,
    /// returning the final archive path. A cancel before the commit rolls the registration back.
    pub fn finish(
        &self,
        job: &DownloadJob,
        partial: &Path,
        folder: &Path,
        op: &Op,
    ) -> Result<PathBuf> {
        let record = &job.record;
        let filename = relative_path(&record.filename, false)?;
        if !archive_filename(&filename) {
            return Err(Error::invalid("Invalid queued archive filename."));
        }
        let target = folder.join(&filename);
        reject_links(&target)?;
        let source = if target.is_file() { &target } else { partial };
        let (digest, size) = download_hash(source, None, op)?;
        if record.bytes != size || hex(&digest) != record.sha256 {
            return Err(Error::invalid(
                "Finalizing download differs from its committed checkpoint. Retained data needs review.",
            ));
        }
        std::fs::create_dir_all(folder)?;
        op.check()?;
        if source == partial {
            if target.exists() {
                return Err(Error::invalid(
                    "The final download path is occupied; no file was replaced.",
                ));
            }
            std::fs::rename(partial, &target)?;
        }
        self.library.db(|db| {
            db.immediate(|tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO downloads VALUES (?,?,?,?,?,?)",
                    params![
                        job.game,
                        job.mod_id,
                        job.file_id,
                        target.to_string_lossy(),
                        record.version,
                        record.sha256
                    ],
                )?;
                tx.execute(
                    "UPDATE download_jobs SET state='complete' WHERE id=?",
                    [&job.id],
                )?;
                op.hit("downloads.before-commit")?;
                op.check()
            })
        })?;
        Ok(target)
    }

    /// Drops the queue entry and its partial file together; a failed unlink keeps the entry.
    pub fn remove(&self, id: &str) -> Result<()> {
        let _lock = job_lock(self.library, id)?;
        let job = self.get(id)?;
        if job.state == "finalizing" {
            return Err(Error::invalid(
                "Resume this download's finalization recovery before removing its queue entry.",
            ));
        }
        let (partial, _) = download_paths(self.library.root(), &job.id)?;
        self.library.db(|db| {
            db.immediate(|tx| {
                tx.execute("DELETE FROM download_jobs WHERE id=?", [id])?;
                if partial.is_file() {
                    std::fs::remove_file(&partial)?;
                }
                Ok(())
            })
        })
    }
}
