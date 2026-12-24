//! Bounded read-only source observation; persisted notices never import fields.

use crate::db::records;
use crate::encoding;
use crate::error::{Error, Result};
use crate::executables::local_mod_target;
use crate::fs::{fingerprint, reject_links};
use crate::library_runtime::Library;
use crate::op::{CancelToken, Op};
use crate::text::field as text;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

pub const FILE_LIMIT: u64 = 1024 * 1024;
pub const BATCH_BYTES: usize = 4 * 1024 * 1024;
pub const BATCH_FILES: usize = 128;
pub const NOTICE_LIMIT: usize = 200;
pub const TARGET_LIMIT: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub owner_id: String,
    pub kind: String,
    pub name: String,
    pub path: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub owner_id: String,
    pub kind: String,
    pub name: String,
    pub path: String,
    pub change: String,
    pub observed: String,
    pub issue: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub targets: Vec<Target>,
    pub cursor: usize,
    pub visited: usize,
    pub notices: Vec<Notice>,
    pub count: usize,
    pub changed_paths: Vec<String>,
}

/// One rotating scan step: where the previous one stopped and what to look at first.
#[derive(Debug, Clone)]
pub struct ScanRequest<'a> {
    /// `None` re-reads the targets from the library.
    pub watched: Option<&'a [Target]>,
    pub cursor: usize,
    pub visited: usize,
    /// A selected mod is observed first even outside the rotating batch.
    pub selected: &'a str,
    pub batch_files: usize,
}

impl Default for ScanRequest<'_> {
    fn default() -> Self {
        Self {
            watched: None,
            cursor: 0,
            visited: 0,
            selected: "",
            batch_files: BATCH_FILES,
        }
    }
}

fn schema(conn: &Connection) -> Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS source_metadata_observations (owner_id TEXT,kind TEXT,path TEXT,name TEXT,baseline TEXT,observed TEXT,issue TEXT,changed INTEGER,PRIMARY KEY(owner_id,kind,path))")?;
    Ok(())
}

/// Normalizes separators and trailing slashes as `pathlib` would.
fn normalized(text: &str) -> PathBuf {
    Path::new(text).components().collect()
}

pub fn targets(library: &Library) -> Result<Vec<Target>> {
    let result = library.db(|db| {
        let conn = db.conn();
        let mut result = Vec::new();
        for row in records(
            conn,
            "SELECT id,name,source FROM mods WHERE kind='external' AND source!='' ORDER BY id",
            [],
        )? {
            result.push(Target {
                owner_id: text(&row, "id").into(),
                kind: "mod".into(),
                name: text(&row, "name").into(),
                path: normalized(text(&row, "source"))
                    .join("meta.ini")
                    .to_string_lossy()
                    .into_owned(),
                source: text(&row, "source").into(),
            });
        }
        for row in records(
            conn,
            "SELECT id,source,configuration FROM instances ORDER BY id",
            [],
        )? {
            let config = encoding::parse_json(text(&row, "configuration"))?;
            let root = config["paths"]["instance"].as_str().unwrap_or("");
            if !root.is_empty() {
                let path = normalized(root);
                result.push(Target {
                    owner_id: text(&row, "id").into(),
                    kind: "categories".into(),
                    name: path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    path: path.join("categories.dat").to_string_lossy().into_owned(),
                    source: root.into(),
                });
            }
        }
        Ok(result)
    })?;
    if result.len() > TARGET_LIMIT {
        return Err(Error::invalid(
            "Source metadata observation exceeds its 100,000-file bound.",
        ));
    }
    Ok(result)
}

fn observe(path: &Path, op: &Op) -> Result<(String, usize)> {
    if !local_mod_target(path)? {
        return Err(Error::invalid(
            "Source metadata requires an ordinary local path.",
        ));
    }
    reject_links(path)?;
    let info = match std::fs::metadata(path) {
        Ok(info) => info,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                encoding::encode(&json!({"state": "missing"}), true, false),
                0,
            ));
        }
        Err(e) => return Err(e.into()),
    };
    if !info.is_file() || info.len() > FILE_LIMIT {
        return Err(Error::invalid(
            "Observed metadata must be an ordinary file of at most 1 MiB.",
        ));
    }
    op.check()?;
    let before = fingerprint(path)?;
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(FILE_LIMIT + 1)
        .read_to_end(&mut data)?;
    op.check()?;
    reject_links(path)?;
    let after = fingerprint(path)?;
    if data.len() as u64 > FILE_LIMIT || before != after {
        return Err(Error::invalid(
            "Metadata changed during observation; retry without importing fields.",
        ));
    }
    let stamp = json!([after.device, after.index, after.size, after.mtime_ns as i64]);
    Ok((
        encoding::encode(
            &json!({"state": "file", "stamp": stamp, "sha256": format!("{:x}", Sha256::digest(&data))}),
            true,
            false,
        ),
        data.len(),
    ))
}

/// `(observed state, issue, bytes read)`; unreadable sources are reported, not raised.
pub fn fingerprint_target(target: &Target, op: &Op) -> Result<(String, String, usize)> {
    let path = std::path::absolute(&target.path)?;
    match observe(&path, op) {
        Ok((observed, size)) => Ok((observed, String::new(), size)),
        Err(error @ (Error::Io(_) | Error::Invalid(_))) => {
            let message = error.to_string();
            Ok((
                encoding::encode(
                    &json!({"state": "unavailable", "reason": message}),
                    true,
                    false,
                ),
                message,
                0,
            ))
        }
        Err(error) => Err(error),
    }
}

fn current(conn: &Connection, target: &Target) -> Result<bool> {
    if target.kind == "mod" {
        let rows = records(
            conn,
            "SELECT source,kind FROM mods WHERE id=?",
            [&target.owner_id],
        )?;
        Ok(rows
            .first()
            .is_some_and(|v| text(v, "kind") == "external" && text(v, "source") == target.source))
    } else {
        let rows = records(
            conn,
            "SELECT configuration FROM instances WHERE id=?",
            [&target.owner_id],
        )?;
        match rows.first() {
            None => Ok(false),
            Some(v) => Ok(
                encoding::parse_json(text(v, "configuration"))?["paths"]["instance"]
                    .as_str()
                    .unwrap_or("")
                    == target.source,
            ),
        }
    }
}

fn notices(conn: &Connection) -> Result<(Vec<Notice>, usize)> {
    let condition = "changed=1 AND ((kind='mod' AND EXISTS(SELECT 1 FROM mods m WHERE m.id=o.owner_id AND m.kind='external')) OR (kind='categories' AND EXISTS(SELECT 1 FROM instances i WHERE i.id=o.owner_id)))";
    let count: usize = conn.query_row(
        &format!("SELECT count(*) FROM source_metadata_observations o WHERE {condition}"),
        [],
        |row| row.get(0),
    )?;
    let mut result = Vec::new();
    for row in records(
        conn,
        &format!(
            "SELECT * FROM source_metadata_observations o WHERE {condition} ORDER BY kind,owner_id,path LIMIT {NOTICE_LIMIT}"
        ),
        [],
    )? {
        let old = encoding::parse_json(text(&row, "baseline"))?;
        let new = encoding::parse_json(text(&row, "observed"))?;
        let change = if !text(&row, "issue").is_empty() {
            "unavailable"
        } else if text(&new, "state") == "missing" {
            "removed"
        } else if text(&old, "state") == "missing" {
            "created"
        } else {
            "changed"
        };
        result.push(Notice {
            owner_id: text(&row, "owner_id").into(),
            kind: text(&row, "kind").into(),
            name: text(&row, "name").into(),
            path: text(&row, "path").into(),
            change: change.into(),
            observed: text(&row, "observed").into(),
            issue: text(&row, "issue").into(),
        });
    }
    Ok((result, count))
}

/// Observes the next batch of targets, records what changed against each baseline, and returns
/// the persisted notices.
pub fn scan(library: &Library, request: &ScanRequest<'_>, op: &Op) -> Result<Index> {
    let watched: Vec<Target> = match request.watched {
        Some(watched) => watched.to_vec(),
        None => targets(library)?,
    };
    let length = watched.len();
    let mut batch: Vec<&Target> = (0..request.batch_files.min(length))
        .map(|step| &watched[(request.cursor + step) % length])
        .collect();
    let mut inserted = false;
    if let Some(target) = watched
        .iter()
        .find(|t| t.kind == "mod" && t.owner_id == request.selected)
        && !batch.contains(&target)
    {
        batch.insert(0, target);
        inserted = true;
    }
    let mut samples = Vec::new();
    let mut bytes = 0;
    let mut consumed = 0;
    for (index, target) in batch.into_iter().enumerate() {
        op.check()?;
        let (value, issue, size) = fingerprint_target(target, op)?;
        samples.push((target, value, issue));
        bytes += size;
        if !inserted || index > 0 {
            consumed += 1;
        }
        if bytes >= BATCH_BYTES {
            break;
        }
    }
    library.runtime_write_guard()?;
    let (notices, count, changed) = library.db(|db| {
        db.immediate(|tx| {
            schema(tx)?;
            let mut changed = Vec::new();
            for (target, value, issue) in &samples {
                op.check()?;
                if !current(tx, target)? {
                    continue;
                }
                let Target {
                    owner_id: id,
                    kind,
                    path,
                    name,
                    ..
                } = target;
                tx.execute(
                    "DELETE FROM source_metadata_observations WHERE owner_id=? AND kind=? AND path!=?",
                    params![id, kind, path],
                )?;
                let previous = records(
                    tx,
                    "SELECT baseline,observed FROM source_metadata_observations WHERE owner_id=? AND kind=? AND path=?",
                    params![id, kind, path],
                )?;
                let baseline = if let Some(previous) = previous.first() {
                    if text(previous, "observed") != value {
                        changed.push(path.clone());
                    }
                    text(previous, "baseline").to_owned()
                } else if !issue.is_empty() {
                    encoding::encode(&json!({"state": "missing"}), true, false)
                } else {
                    value.clone()
                };
                tx.execute(
                    "INSERT INTO source_metadata_observations VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(owner_id,kind,path) DO UPDATE SET name=excluded.name,observed=excluded.observed,issue=excluded.issue,changed=excluded.changed",
                    params![id, kind, path, name, baseline, value, issue, baseline != *value],
                )?;
            }
            op.check()?;
            let (notices, count) = notices(tx)?;
            Ok((notices, count, changed))
        })
    })?;
    Ok(Index {
        cursor: if length > 0 {
            (request.cursor + consumed) % length
        } else {
            0
        },
        visited: length.min(request.visited + consumed),
        targets: watched,
        notices,
        count,
        changed_paths: changed,
    })
}

/// Accepts the observed state of a notice as its new baseline.
pub fn dismiss(library: &Library, notice: &Notice) -> Result<()> {
    library.runtime_write_guard()?;
    let path = PathBuf::from(&notice.path);
    let target = Target {
        owner_id: notice.owner_id.clone(),
        kind: notice.kind.clone(),
        name: notice.name.clone(),
        path: notice.path.clone(),
        source: path
            .parent()
            .unwrap_or(Path::new(""))
            .to_string_lossy()
            .into_owned(),
    };
    if fingerprint_target(&target, &Op::none())?.0 != notice.observed {
        return Err(Error::invalid(
            "Source metadata changed again. Refresh notices before dismissing it.",
        ));
    }
    library.db(|db| {
        db.immediate(|tx| {
            schema(tx)?;
            if !current(tx, &target)? {
                return Err(Error::invalid(
                    "The source reference changed. Refresh notices before dismissal.",
                ));
            }
            let rows = records(
                tx,
                "SELECT observed FROM source_metadata_observations WHERE owner_id=? AND kind=? AND path=?",
                params![notice.owner_id, notice.kind, notice.path],
            )?;
            if rows
                .first()
                .is_none_or(|v| text(v, "observed") != notice.observed)
            {
                return Err(Error::invalid(
                    "Metadata notice changed; refresh it before dismissal.",
                ));
            }
            tx.execute(
                "UPDATE source_metadata_observations SET baseline=observed,changed=0 WHERE owner_id=? AND kind=? AND path=?",
                params![notice.owner_id, notice.kind, notice.path],
            )?;
            Ok(())
        })
    })
}

pub struct ObserverContext<'a> {
    pub library: Option<&'a Library>,
    pub busy: bool,
    pub runtime_active: bool,
    pub selected_id: &'a str,
    /// Paths a source-metadata review currently has open, if any.
    pub review_paths: Option<&'a [String]>,
    /// Monotonic seconds.
    pub now: f64,
}

/// What the controller must do after a poll finished a scan.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Polled {
    /// A review's input changed while it was open: drop it and tell the user.
    pub review_invalidated: bool,
    /// Observed files changed: cached filters and status columns are stale.
    pub changed: bool,
}

pub const REVIEW_INVALIDATED: &str =
    "Source metadata changed while its review was open. Review it again before selecting fields.";

/// One background scan at a time, rotating through the watched sources.
pub struct MetadataObserver {
    worker: Option<JoinHandle<Result<Index>>>,
    index: Option<Index>,
    library: Option<Library>,
    cancel: CancelToken,
    generation: u64,
    running_generation: u64,
    due: f64,
    pub error: String,
}

impl Default for MetadataObserver {
    fn default() -> Self {
        Self::new()
    }
}

impl MetadataObserver {
    pub fn new() -> Self {
        Self {
            worker: None,
            index: None,
            library: None,
            cancel: CancelToken::new(),
            generation: 0,
            running_generation: 0,
            due: f64::INFINITY,
            error: String::new(),
        }
    }

    pub fn index(&self) -> Option<&Index> {
        self.index.as_ref()
    }

    /// Drops what was observed (the inventory changed) and schedules a fresh scan.
    pub fn invalidate(&mut self, now: f64) {
        self.cancel.cancel();
        self.generation += 1;
        self.index = None;
        self.due = now + 0.2;
    }

    fn same(&self, context: &ObserverContext<'_>) -> bool {
        self.running_generation == self.generation
            && match (&self.library, context.library) {
                (Some(a), Some(b)) => a.root() == b.root() && a.id() == b.id(),
                _ => false,
            }
    }

    pub fn poll(&mut self, context: &ObserverContext<'_>) -> Polled {
        let mut polled = Polled::default();
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            let outcome = self
                .worker
                .take()
                .expect("finished worker")
                .join()
                .unwrap_or_else(|_| {
                    Err(Error::invalid("Source metadata scan stopped unexpectedly."))
                });
            match outcome {
                Ok(index) if self.same(context) => {
                    self.error.clear();
                    if let Some(paths) = context.review_paths
                        && paths.iter().any(|p| index.changed_paths.contains(p))
                    {
                        polled.review_invalidated = true;
                    }
                    polled.changed = !index.changed_paths.is_empty();
                    self.index = Some(index);
                }
                Err(error) if !error.is_cancelled() && self.same(context) => {
                    self.error = error.to_string();
                }
                _ => {}
            }
            self.due = self.due.min(context.now + 2.0);
        }
        if self.worker.is_none()
            && let Some(library) = context.library
            && !context.busy
            && !context.runtime_active
            && context.now >= self.due
        {
            self.library = Some(library.clone());
            self.cancel = CancelToken::new();
            self.running_generation = self.generation;
            let (watched, cursor, visited) = match &self.index {
                Some(index) => (Some(index.targets.clone()), index.cursor, index.visited),
                None => (None, 0, 0),
            };
            let library = library.clone();
            let cancel = self.cancel.clone();
            let selected = context.selected_id.to_owned();
            self.worker = Some(std::thread::spawn(move || {
                let request = ScanRequest {
                    watched: watched.as_deref(),
                    cursor,
                    visited,
                    selected: &selected,
                    batch_files: BATCH_FILES,
                };
                let op = Op {
                    cancel: &cancel,
                    ..Op::none()
                };
                scan(&library, &request, &op)
            }));
            self.due = f64::INFINITY;
        }
        polled
    }

    /// Cancels the running scan and waits for it.
    pub fn close(&mut self) {
        self.cancel.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for MetadataObserver {
    fn drop(&mut self) {
        self.close();
    }
}
