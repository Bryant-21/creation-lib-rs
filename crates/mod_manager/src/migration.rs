use crate::db::records;
use crate::error::{CommittedRecord, Error, Result};
use crate::fs::{free_space, reject_links, relative_path};
use crate::library_runtime::Library;
use crate::op::{Op, Progress};
use crate::package;
use crate::payload::{self, CopySource};
use crate::text::{field as text, fold};
use crate::transactions::{self, manifest};
use crate::{encoding, executables, keys::transaction_key};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

pub const MAX_BATCH_ENTRIES: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceReview {
    pub mod_id: String,
    pub name: String,
    pub source: String,
    pub token: String,
    pub manifest: Value,
    pub directories: Vec<String>,
    pub profiles: Vec<String>,
    pub bytes: u64,
    pub allocated: u64,
    pub required: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MigrationReview {
    pub sources: Vec<SourceReview>,
    pub bytes: u64,
    pub required: u64,
    pub free: u64,
}

fn interrupted(completed: Vec<String>, total: usize, reason: &str) -> Error {
    Error::MigrationInterrupted {
        message: format!(
            "Copy stopped after {} / {total} sources. Completed copies remain owned. {reason}",
            completed.len()
        ),
        completed,
    }
}

fn cancelled(completed: Vec<String>, total: usize) -> Error {
    Error::MigrationCancelled {
        message: format!(
            "Copy cancelled after {} / {total} sources. Completed copies remain owned; the current uncommitted copy was rolled back.",
            completed.len()
        ),
        completed,
    }
}

/// Maps a sub-operation's fraction onto `offset + fraction * scale` of the whole.
struct Scaled<'a> {
    inner: &'a dyn Progress,
    offset: f64,
    scale: f64,
    prefix: String,
}

impl Progress for Scaled<'_> {
    fn report(&self, fraction: Option<f64>, detail: &str) {
        self.inner.report(
            fraction.map(|f| self.offset + f * self.scale),
            &format!("{}{detail}", self.prefix),
        );
    }
}

fn scaled<'a>(op: &Op<'a>, offset: f64, scale: f64, prefix: &str) -> Scaled<'a> {
    Scaled {
        inner: op.progress,
        offset,
        scale,
        prefix: prefix.into(),
    }
}

fn within<'a>(op: &Op<'a>, progress: &'a Scaled<'a>) -> Op<'a> {
    Op {
        cancel: op.cancel,
        progress,
        checkpoint: op.checkpoint,
    }
}

fn snapshot(conn: &Connection, library: &Library, id: &str) -> Result<Value> {
    transaction_key(id)?;
    let row = records(conn, "SELECT * FROM mods WHERE id=?", [id])?
        .into_iter()
        .next()
        .filter(|v| v["kind"] == "external" && !text(v, "source").is_empty())
        .ok_or_else(|| Error::invalid("Only available imported mod sources can be copied. Unmanaged game content, separators, and owned mods cannot be migrated."))?;
    let source = std::path::absolute(text(&row, "source"))?;
    reject_links(&source)?;
    if !source.is_dir() {
        return Err(Error::invalid(format!(
            "Imported source folder is missing: {}",
            source.display()
        )));
    }
    let source = executables::resolve(&source)?;
    let root = executables::resolve(library.root())?;
    if source.starts_with(&root) || root.starts_with(&source) {
        return Err(Error::invalid(
            "Imported source and owned library must be separate.",
        ));
    }
    let entries = records(
        conn,
        "SELECT * FROM entries WHERE mod_id=? ORDER BY profile_id",
        [id],
    )?;
    Ok(json!({"mod":row,"entries":entries}))
}

fn review_source(
    conn: &Connection,
    library: &Library,
    id: &str,
    op: &Op,
) -> Result<(SourceReview, Value)> {
    let state = snapshot(conn, library, id)?;
    let source = text(&state["mod"], "source");
    let manifest = manifest(Path::new(source), op)?;
    let inventory = package::directory(Path::new(source), op.cancel)?;
    let mut directories: Vec<String> = inventory.directories.iter().cloned().collect();
    directories.sort();
    let files = inventory.files();
    let sizes = inventory.sizes();
    let changed = || Error::invalid("Source changed while reviewing; review the copy again.");
    if files.len() != manifest.as_object().expect("manifest is an object").len() {
        return Err(changed());
    }
    for name in files.values() {
        if sizes[&fold(name)] != manifest[name]["size"].as_u64().unwrap_or(u64::MAX) {
            return Err(changed());
        }
    }
    let profiles = records(conn, "SELECT p.name FROM profiles p JOIN entries e ON e.profile_id=p.id WHERE e.mod_id=? ORDER BY p.id", [id])?
        .iter()
        .map(|v| text(v, "name").to_owned())
        .collect();
    let sizes: Vec<u64> = manifest
        .as_object()
        .expect("manifest is an object")
        .values()
        .map(|v| v["size"].as_u64().unwrap_or(0))
        .collect();
    let bytes: u64 = sizes.iter().sum();
    let allocated: u64 = sizes
        .iter()
        .map(|size| 4096.max(size.div_ceil(4096) * 4096))
        .sum::<u64>()
        + 4096 * directories.len() as u64;
    let token = encoding::digest(
        &json!({"snapshot":state,"files":manifest,"directories":directories}),
        true,
        false,
    );
    Ok((
        SourceReview {
            mod_id: id.into(),
            name: text(&state["mod"], "name").into(),
            source: source.into(),
            token,
            manifest,
            directories,
            profiles,
            bytes,
            allocated,
            required: allocated + (64 * 1024 * 1024).max(allocated / 20),
        },
        state,
    ))
}

fn copy_one(library: &Library, plan: &SourceReview, op: &Op) -> Result<String> {
    let owned = library.owned();
    let _lease = library.lock(false)?;
    owned.recover_locked()?;
    let review_progress = scaled(op, 0., 0.25, "");
    let (current, state) = library.db(|db| {
        review_source(db.conn(), library, &plan.mod_id, &within(op, &review_progress))
    })?;
    if current != *plan {
        return Err(Error::invalid(
            "Source files, metadata, directories, or profile references changed after review. Review the copy again.",
        ));
    }
    if free_space(library.root())? < plan.required {
        return Err(Error::invalid(
            "Insufficient free space for this copy and its safety headroom. No destination was created.",
        ));
    }
    let root = library.root();
    let destination = root.join("mods").join(transaction_key(&plan.mod_id)?);
    reject_links(&destination)?;
    if destination.exists() {
        return Err(Error::invalid(
            "Owned destination is occupied; no existing content was overwritten.",
        ));
    }
    let origin = encoding::digest(&json!(plan.source), true, false);
    let record = transactions::begin(root, library.id(), "migrate", &plan.mod_id, false, Some(&origin))?;
    op.hit("transactions.journal")?;
    let [_, stage, destination, _] = transactions::journal_paths(root, library.id(), &record)?;
    let mut committed = false;
    let result = (|| -> Result<String> {
        std::fs::create_dir(&stage)?;
        let inventory = package::directory(Path::new(&plan.source), op.cancel)?;
        let names: Vec<String> = inventory.files().into_values().collect();
        let copied = (|| {
            let sources: Vec<_> = names
                .iter()
                .map(|name| CopySource {
                    target: name,
                    package: &inventory,
                    source: name,
                })
                .collect();
            let copy_progress = scaled(op, 0.25, 0.5, "Copying ");
            let manifest = payload::copy_plan(&sources, &stage, &within(op, &copy_progress), true)?;
            for name in &plan.directories {
                op.check()?;
                let directory = stage.join(relative_path(name, false)?);
                reject_links(&directory)?;
                std::fs::create_dir_all(directory)?;
            }
            Ok::<_, Error>(serde_json::to_value(manifest).expect("manifest serializes"))
        })();
        drop(inventory);
        let manifest = copied?;
        if manifest != plan.manifest {
            return Err(Error::invalid(
                "Source bytes changed during copying; review the copy again.",
            ));
        }
        op.hit("transactions.prepared")?;
        library.db(|db| {
            db.immediate(|tx| {
                let latest_progress = scaled(op, 0.75, 0.24, "");
                let (latest, _) =
                    review_source(tx, library, &plan.mod_id, &within(op, &latest_progress))?;
                if latest != *plan {
                    return Err(Error::invalid(
                        "Source or organization changed during copying; review the copy again.",
                    ));
                }
                op.check()?;
                std::fs::rename(&stage, &destination)?;
                op.hit("transactions.placed")?;
                tx.execute(
                    "UPDATE mods SET kind='owned',source=?,manifest=? WHERE id=?",
                    params![destination.to_string_lossy(), manifest.to_string(), plan.mod_id],
                )?;
                tx.execute("INSERT INTO origins(mod_id,source,identity) VALUES (?,?,?) ON CONFLICT(mod_id) DO UPDATE SET source=excluded.source,identity=excluded.identity,copied=CURRENT_TIMESTAMP",params![plan.mod_id,plan.source,encoding::digest(&json!({"source":plan.source,"files":plan.manifest}),true,false)])?;
                transactions::record_operation(tx, &record, &state)?;
                op.hit("transactions.before-commit")?;
                op.check()
            })
        })?;
        committed = true;
        op.hit("transactions.committed")?;
        op.report(Some(1.), "Copy committed");
        transactions::finish(root, library.id(), &record)?;
        Ok(plan.mod_id.clone())
    })();
    match result {
        Ok(id) => Ok(id),
        Err(original) => {
            let confirmed = if committed {
                Ok(true)
            } else {
                transactions::abort(library, &record)
            };
            match confirmed {
                Err(recovery) => Err(Error::invalid(format!(
                    "Copy interrupted; rollback needs recovery on library reopen. Retained journal: {}. {recovery}",
                    text(&record, "id")
                ))),
                Ok(true) => Err(Error::Committed(CommittedRecord {
                    mod_id: text(&record, "mod_id").into(),
                    kind: text(&record, "kind").into(),
                })),
                Ok(false) => Err(original),
            }
        }
    }
}

pub fn review(library: &Library, mod_ids: &[String], op: &Op) -> Result<MigrationReview> {
    let mut seen = BTreeSet::new();
    let ids: Vec<_> = mod_ids
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .collect();
    if ids.is_empty() {
        return Err(Error::invalid("Select at least one imported source to copy."));
    }
    let _lease = library.lock(false)?;
    let owned = library.owned();
    library.db(|db| {
        owned.recover_locked()?;
        let mut sources = Vec::new();
        let mut entries = 0;
        for (index, id) in ids.iter().enumerate() {
            op.check()?;
            op.report(
                Some(index as f64 / ids.len() as f64),
                &format!("Hashing source {} / {}", index + 1, ids.len()),
            );
            let progress = scaled(op, index as f64 / ids.len() as f64, 1. / ids.len() as f64, "");
            let (source, _) = review_source(db.conn(), library, id, &within(op, &progress))?;
            entries += source.manifest.as_object().expect("manifest is an object").len()
                + source.directories.len();
            if entries > MAX_BATCH_ENTRIES {
                return Err(Error::invalid(
                    "Copy review exceeds the 1,000,000-entry batch limit. Select a smaller batch; no copies were started.",
                ));
            }
            sources.push(source);
        }
        let allocated: u64 = sources.iter().map(|v| v.allocated).sum();
        Ok(MigrationReview {
            bytes: sources.iter().map(|v| v.bytes).sum(),
            required: allocated + (64 * 1024 * 1024).max(allocated / 20),
            free: free_space(library.root())?,
            sources,
        })
    })
}

/// Copies each reviewed source in turn; returns the ids copied. A failure part-way reports
/// the completed ones in the error.
pub fn copy(library: &Library, review: &MigrationReview, op: &Op) -> Result<Vec<String>> {
    if free_space(library.root())? < review.required {
        return Err(Error::invalid(
            "Insufficient free space for the reviewed batch and safety headroom. No copies were started.",
        ));
    }
    let total = review.sources.len();
    let mut completed = Vec::new();
    for (index, source) in review.sources.iter().enumerate() {
        let progress = scaled(
            op,
            index as f64 / total as f64,
            1. / total as f64,
            &format!("{}: ", source.name),
        );
        let result = op
            .check()
            .and_then(|()| copy_one(library, source, &within(op, &progress)));
        match result {
            Ok(id) => completed.push(id),
            Err(error @ Error::Committed(_)) => return Err(error),
            Err(error) if error.is_cancelled() => return Err(cancelled(completed, total)),
            Err(error) => return Err(interrupted(completed, total, &error.to_string())),
        }
    }
    Ok(completed)
}
