use crate::cli_reader;
use crate::db::records;
use crate::error::{Error, Result};
use crate::fs::{fingerprint, reject_links};
use crate::library_runtime::{Library, RecoveryEntry};
use crate::op::Op;
use crate::plugin_state::{Catalog, Plugin, lines, plugin_name, snapshot};
use crate::text::{field as text, fold};
use crate::{encoding, keys::transaction_key};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const FILE_LIMIT: u64 = 512 * 1024 * 1024;
const STATE_LIMIT: usize = 64 * 1024 * 1024;
const ACTIONS: [&str; 5] = ["rename", "ghost", "unghost", "esm", "no-esm"];

/// What `review` found and `apply` will do; the tokens in it guard against drift.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Review {
    pub library_id: String,
    pub mod_id: String,
    pub profile_id: String,
    pub old: String,
    pub new: String,
    pub action: String,
    pub expected: String,
    pub original: Value,
    /// `(path, size, mtime_ns)` of every plugin the review depended on.
    pub inputs: Vec<(String, u64, i64)>,
    pub state: Value,
}

/// A recorded operation to undo: the metadata snapshot, the original file's fingerprint and
/// where the backup lives.
pub struct Restore {
    pub state: Value,
    pub file: Value,
    pub path: PathBuf,
}

/// Replaces the CLI flag writer in tests: `(source, staged output, action, op)`.
pub type FlagWriter<'a> = dyn Fn(&Path, &Path, &str, &Op) -> Result<()> + Sync + 'a;

fn digest(value: &Value) -> String {
    encoding::digest(value, false, false)
}

fn stamp(path: &Path) -> Result<(u64, u64, i64)> {
    let print = fingerprint(path)?;
    Ok((print.size, print.index, print.mtime_ns as i64))
}

/// `{size, sha256}` of an ordinary file of at most 512 MiB that must not change while hashed.
pub fn file(path: &Path, op: &Op) -> Result<Value> {
    reject_links(path)?;
    let before = fingerprint(path)?;
    if !path.is_file() || before.size > FILE_LIMIT {
        return Err(Error::invalid(
            "Owned plugin action requires an ordinary file of at most 512 MiB.",
        ));
    }
    let mut stream = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        op.check()?;
        hash.update(&buffer[..count]);
    }
    let after = fingerprint(path)?;
    if (before.index, before.size, before.mtime_ns) != (after.index, after.size, after.mtime_ns) {
        return Err(Error::invalid("Owned plugin changed during review."));
    }
    Ok(json!({"size":after.size,"sha256":format!("{:x}",hash.finalize())}))
}

fn rows(conn: &Connection, sql: &str) -> Result<Value> {
    Ok(json!(records(conn, sql, [])?))
}

/// Every table the action can rewrite, as one reviewable value.
pub fn state(conn: &Connection) -> Result<Value> {
    let mut result = json!({});
    for table in ["mods", "entries", "profiles", "instances"] {
        result[table] = rows(conn, &format!("SELECT * FROM {table} ORDER BY 1,2"))?;
    }
    if conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE name='launch_target_profiles'",
            [],
            |_| Ok(()),
        )
        .is_ok()
    {
        result["launch_target_profiles"] = rows(
            conn,
            "SELECT * FROM launch_target_profiles ORDER BY target_id,profile_id",
        )?;
    }
    if encoding::encode(&result, true, true).len() > STATE_LIMIT {
        return Err(Error::invalid("Owned plugin metadata review exceeds 64 MiB."));
    }
    Ok(result)
}

fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(std::path::absolute(path)?)
}

fn owned(library: &Library, mod_id: &str, source: &Path) -> Result<bool> {
    library.db(|db| {
        let row = records(
            db.conn(),
            "SELECT source,kind FROM mods WHERE id=?",
            [mod_id],
        )?
        .into_iter()
        .next();
        Ok(match row {
            Some(row) => {
                row["kind"] == "owned"
                    && absolute(Path::new(text(&row, "source")))? == absolute(source)?
            }
            None => false,
        })
    })
}

/// Why the selected plugin cannot be changed, or `""`.
pub fn unavailable(library: &Library, catalog: &Catalog, plugin: Option<&Plugin>) -> Result<String> {
    let Some(plugin) = plugin.filter(|p| !p.path.is_empty() && !p.forced && !p.mod_id.is_empty())
    else {
        return Ok("Select an ordinary manager-owned plugin; game masters and overwrite files cannot be changed here.".into());
    };
    let root = library
        .root()
        .join("mods")
        .join(transaction_key(&plugin.mod_id)?);
    if !owned(library, &plugin.mod_id, &root)?
        || absolute(Path::new(&plugin.path))?.parent() != Some(absolute(&root)?.as_path())
    {
        return Ok("Referenced MO2/source plugins are read-only. These controls require a canonical manager-owned file.".into());
    }
    Ok(if catalog.game != "fo4" {
        "Owned plugin file actions currently cover the Fallout 4 adapter only."
    } else {
        ""
    }
    .into())
}

fn extension(name: &str) -> String {
    fold(
        &Path::new(name)
            .extension()
            .unwrap_or_default()
            .to_string_lossy(),
    )
}

fn sidecars(root: &Path, name: &str) -> Result<()> {
    let stem = fold(&Path::new(name).file_stem().unwrap_or_default().to_string_lossy());
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        let suffix = extension(&path.to_string_lossy());
        let other = fold(&path.file_stem().unwrap_or_default().to_string_lossy());
        if path.is_file()
            && ["ini", "ba2", "bsa"].contains(&suffix.as_str())
            && (other == stem || other.starts_with(&format!("{stem} - ")))
        {
            return Err(Error::invalid(
                "Matching INI/archive sidecars require a reviewed multi-file rename; this action is disabled.",
            ));
        }
    }
    Ok(())
}

pub fn review(
    library: &Library,
    catalog: &Catalog,
    plugin: Option<&Plugin>,
    action: &str,
    new_name: &str,
    op: &Op,
) -> Result<Review> {
    library.runtime_write_guard()?;
    let reason = unavailable(library, catalog, plugin)?;
    let plugin = plugin.filter(|_| reason.is_empty());
    let Some(plugin) = plugin else {
        return Err(Error::invalid(reason));
    };
    if !ACTIONS.contains(&action) {
        return Err(Error::invalid(
            "Unsupported owned plugin action. ESL conversion and record compaction require a separate authoring review.",
        ));
    }
    let old = Path::new(&plugin.path)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let name = plugin.name.as_str();
    let new = match action {
        "rename" => {
            let new = plugin_name(new_name)?;
            if extension(&new) != extension(name) || fold(&new) == fold(name) {
                return Err(Error::invalid(
                    "Rename preserves the plugin extension and requires a different Windows filename.",
                ));
            }
            new
        }
        "ghost" => format!("{name}.ghost"),
        "unghost" => name.to_string(),
        _ => old.clone(),
    };
    let root = library
        .root()
        .join("mods")
        .join(transaction_key(&plugin.mod_id)?);
    reject_links(&root.join(&new))?;
    if new != old && root.join(&new).exists() {
        return Err(Error::invalid(
            "Owned plugin destination already exists; files are never replaced by rename/ghost.",
        ));
    }
    if (action == "ghost" && fold(&old).ends_with(".ghost"))
        || (action == "unghost" && !fold(&old).ends_with(".ghost"))
    {
        return Err(Error::invalid("Plugin ghost state changed. Refresh this inventory."));
    }
    if ["esm", "no-esm"].contains(&action)
        && (!fold(&old).ends_with(".esp")
            || plugin
                .header
                .as_ref()
                .and_then(Value::as_object)
                .is_none_or(|v| v.is_empty())
            || plugin
                .header
                .as_ref()
                .is_some_and(|h| h["flags"]["esl"] == true))
    {
        return Err(Error::invalid(
            "Master flag editing is limited to inspected, unghosted, non-light FO4 ESP files.",
        ));
    }
    let state = library.db(|db| state(db.conn()))?;
    for row in state["profiles"].as_array().into_iter().flatten().chain(
        state["launch_target_profiles"]
            .as_array()
            .into_iter()
            .flatten(),
    ) {
        let files = encoding::parse_json(text(row, "files"))?;
        if lines(&snapshot(&files, "plugins.txt"), true)?
            .iter()
            .any(|(n, a)| *a && fold(n) == fold(name))
        {
            return Err(Error::invalid(
                "Deactivate this plugin in every local profile and launch target before changing its owned file.",
            ));
        }
    }
    if state["entries"].as_array().into_iter().flatten().any(|r| {
        r["mod_id"] == plugin.mod_id
            && r["enabled"].as_i64().unwrap_or(0) != 0
            && r["profile_id"] != catalog.profile_id
    }) {
        return Err(Error::invalid(
            "This owned provider is enabled in another profile. Cross-profile plugin refactoring is unsupported; disable that provider there first.",
        ));
    }
    let mut inputs = Vec::new();
    for other in &catalog.plugins {
        op.check()?;
        if !other.path.is_empty() {
            if other.header.is_none() || other.masters.is_none() {
                return Err(Error::invalid(
                    "Inspect all plugin details before reviewing an owned file action.",
                ));
            }
            let path = Path::new(&other.path);
            reject_links(path)?;
            let (size, _, modified) = stamp(path)?;
            if Some((size, modified)) != other.fingerprint {
                return Err(Error::invalid(
                    "Plugin inventory changed. Refresh details before this action.",
                ));
            }
            inputs.push((path.to_string_lossy().into_owned(), size, modified));
        }
        if ["rename", "ghost"].contains(&action)
            && fold(&other.name) != fold(name)
            && other.masters.iter().flatten().any(|m| fold(m) == fold(name))
        {
            return Err(Error::invalid(
                "Another available plugin names this master. Automatic dependent/master-reference rewriting is unsupported.",
            ));
        }
        if action == "rename" && fold(&other.name) == fold(&new) {
            return Err(Error::invalid(
                "Rename would collide with an existing plugin in this profile.",
            ));
        }
    }
    if action == "rename" {
        sidecars(&root, name)?;
    }
    Ok(Review {
        library_id: library.id().into(),
        mod_id: plugin.mod_id.clone(),
        profile_id: catalog.profile_id.clone(),
        original: file(&root.join(&old), op)?,
        old,
        new,
        action: action.into(),
        expected: digest(&state),
        inputs,
        state,
    })
}

fn schema(conn: &Connection) -> Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS plugin_file_operations(id TEXT PRIMARY KEY,mod_id TEXT,old TEXT,new TEXT,snapshot TEXT,expected TEXT,original TEXT,replacement TEXT)")?;
    Ok(())
}

/// `[folder, source, target, backup, stage, journal]`
fn paths(library: &Library, record: &Value) -> Result<[PathBuf; 6]> {
    if record["version"] != 1 || record["library"] != library.id() {
        return Err(Error::invalid(
            "Invalid or foreign owned plugin journal; manual review is required.",
        ));
    }
    let folder = library
        .root()
        .join(".plugin-actions")
        .join(transaction_key(text(record, "id"))?);
    let root = library
        .root()
        .join("mods")
        .join(transaction_key(text(record, "mod_id"))?);
    for field in ["old", "new"] {
        let name = text(record, field);
        plugin_name(if fold(name).ends_with(".ghost") {
            &name[..name.len() - 6]
        } else {
            name
        })?;
    }
    let paths = [
        folder.clone(),
        root.join(text(record, "old")),
        root.join(text(record, "new")),
        folder.join("original"),
        folder.join("replacement"),
        folder.join("journal.json"),
    ];
    for path in &paths {
        reject_links(path)?;
    }
    Ok(paths)
}

/// Completes or rolls back one journaled action; the result says whether it had committed.
pub fn recover_one(library: &Library, record: &Value, op: &Op) -> Result<Value> {
    let [_folder, source, target, backup, stage, journal] = paths(library, record)?;
    let committed = library.db(|db| {
        schema(db.conn())?;
        Ok(db
            .conn()
            .query_row(
                "SELECT 1 FROM plugin_file_operations WHERE id=?",
                [text(record, "id")],
                |_| Ok(()),
            )
            .is_ok())
    })?;
    if !owned(library, text(record, "mod_id"), source.parent().expect("plugin has a folder"))? {
        return Err(Error::invalid(
            "Owned plugin journal no longer matches canonical mod ownership; files were preserved.",
        ));
    }
    if committed {
        if !target.is_file() || file(&target, op)? != record["replacement"] {
            return Err(Error::invalid(
                "Committed owned plugin changed before journal finalization; files and backup were preserved.",
            ));
        }
    } else if backup.exists() {
        if file(&backup, op)? != record["original"] {
            return Err(Error::invalid(
                "Owned plugin backup changed; recovery preserved all files.",
            ));
        }
        if target.exists() {
            if record["replacement"].is_null() || file(&target, op)? != record["replacement"] {
                return Err(Error::invalid(
                    "Uncommitted owned plugin destination changed; recovery preserved all files.",
                ));
            }
            std::fs::remove_file(&target)?;
        }
        if source.exists() {
            return Err(Error::invalid(
                "Owned plugin rollback source is occupied; recovery preserved all files.",
            ));
        }
        std::fs::rename(&backup, &source)?;
    } else if !source.is_file() || file(&source, op)? != record["original"] {
        return Err(Error::invalid(
            "Uncommitted owned plugin original is unavailable; manual recovery is required.",
        ));
    }
    let cleanup = (|| -> std::io::Result<()> {
        if stage.exists() {
            std::fs::remove_file(&stage)?;
        }
        std::fs::remove_file(&journal)
    })();
    if let Err(error) = cleanup {
        if committed {
            return Err(Error::invalid(format!(
                "Owned plugin action {} committed, but journal finalization failed. Its current file and backup were preserved; reopen the library to retry recovery.",
                text(record, "id")
            )));
        }
        return Err(error.into());
    }
    Ok(json!({"kind":"plugin-file","id":record["id"],"committed":committed}))
}

fn write_journal(journal: &Path, record: &Value) -> Result<()> {
    let temporary = journal.with_extension("tmp");
    reject_links(&temporary)?;
    let mut stream = std::fs::File::create(&temporary)?;
    stream.write_all(record.to_string().as_bytes())?;
    stream.sync_all()?;
    drop(stream);
    std::fs::rename(temporary, journal)?;
    Ok(())
}

fn update_profiles(
    conn: &Connection,
    state: &Value,
    rename: Option<(&str, &str)>,
) -> Result<()> {
    for table in ["profiles", "launch_target_profiles"] {
        for row in state[table].as_array().into_iter().flatten() {
            let files = if let Some((old, new)) = rename {
                let mut files = encoding::parse_json(text(row, "files"))?;
                let fields = files
                    .as_object_mut()
                    .ok_or_else(|| Error::invalid("Invalid profile files"))?;
                fields.remove("_modbox_plugin_validation");
                fields.remove("_modbox_plugin_backup");
                if !old.is_empty() {
                    for (field, data) in fields.iter_mut() {
                        if ["plugins.txt", "loadorder.txt", "lockedorder.txt"]
                            .contains(&fold(field).as_str())
                        {
                            let mut updated = String::new();
                            for line in data.as_str().unwrap_or("").split_inclusive('\n') {
                                let stripped = line.trim().trim_start_matches('*');
                                let logical = stripped.split('|').next().unwrap_or("").trim();
                                if fold(logical) == fold(old) {
                                    updated.push_str(&line.replacen(logical, new, 1));
                                } else {
                                    updated.push_str(line);
                                }
                            }
                            *data = json!(updated);
                        }
                    }
                }
                files.to_string()
            } else {
                text(row, "files").to_string()
            };
            if table == "profiles" {
                conn.execute(
                    "UPDATE profiles SET files=? WHERE id=?",
                    params![files, text(row, "id")],
                )?;
            } else {
                conn.execute(
                    "UPDATE launch_target_profiles SET files=? WHERE target_id=? AND profile_id=?",
                    params![files, text(row, "target_id"), text(row, "profile_id")],
                )?;
            }
        }
    }
    conn.execute("DELETE FROM plugin_metadata", [])?;
    Ok(())
}

fn apply_locked(
    library: &Library,
    plan: &Review,
    writer: Option<&FlagWriter<'_>>,
    restore: Option<&Restore>,
    op: &Op,
) -> Result<String> {
    let operation = uuid::Uuid::new_v4().simple().to_string();
    let mut record = json!({"version":1,"library":plan.library_id,"id":operation,"mod_id":plan.mod_id,"old":plan.old,"new":plan.new,"original":plan.original});
    let [folder, source, target, backup, stage, journal] = paths(library, &record)?;
    if folder.exists() {
        return Err(Error::invalid("Owned plugin transaction folder is occupied."));
    }
    let source_folder = source.parent().expect("plugin has a folder");
    if !owned(library, &plan.mod_id, source_folder)? {
        return Err(Error::invalid(
            "Owned plugin review no longer matches canonical mod ownership.",
        ));
    }
    library.db(|db| {
        if digest(&state(db.conn())?) != plan.expected || file(&source, op)? != plan.original {
            return Err(Error::invalid(
                "Owned plugin or local metadata changed after review. Review again.",
            ));
        }
        Ok(())
    })?;
    if source != target && target.exists() {
        return Err(Error::invalid("Owned plugin destination became occupied."));
    }
    std::fs::create_dir_all(folder.parent().expect("folder has a parent"))?;
    std::fs::create_dir(&folder)?;
    write_journal(&journal, &record)?;
    let result = (|| -> Result<String> {
        op.hit("plugin_files.journal")?;
        if let Some(restore) = restore {
            if file(&restore.path, op)? != restore.file {
                return Err(Error::invalid("Owned plugin undo backup changed."));
            }
            std::fs::copy(&restore.path, &stage)?;
        } else if ["esm", "no-esm"].contains(&plan.action.as_str()) {
            match writer {
                Some(writer) => writer(&source, &stage, &plan.action, op)?,
                None => {
                    cli_reader::plugin_write_flag(&source, &stage, &plan.action, op)?;
                    let (header, _) = crate::plugin_inventory::metadata(&stage, "fo4", op)?;
                    if (header["flags"]["esm"] == true) != (plan.action == "esm") {
                        return Err(Error::invalid(
                            "Staged master flag failed CLI verification; the owned original was preserved.",
                        ));
                    }
                }
            }
        } else {
            std::fs::copy(&source, &stage)?;
        }
        record["replacement"] = file(&stage, op)?;
        write_journal(&journal, &record)?;
        op.hit("plugin_files.prepared")?;
        op.check()?;
        library.db(|db| {
            db.immediate(|tx| {
                if digest(&state(tx)?) != plan.expected || file(&source, op)? != plan.original {
                    return Err(Error::invalid(
                        "Owned plugin or local metadata changed during preparation. Review again.",
                    ));
                }
                for (path, size, modified) in &plan.inputs {
                    let path = Path::new(path);
                    reject_links(path)?;
                    let (current_size, _, current_modified) = stamp(path)?;
                    if current_size != *size || current_modified != *modified {
                        return Err(Error::invalid(
                            "Plugin dependency/provider changed after review.",
                        ));
                    }
                }
                if source != target && target.exists() {
                    return Err(Error::invalid(
                        "Owned plugin destination became occupied during preparation.",
                    ));
                }
                if plan.action == "rename" {
                    sidecars(source_folder, &plan.old)?;
                }
                std::fs::rename(&source, &backup)?;
                op.hit("plugin_files.old-moved")?;
                std::fs::rename(&stage, &target)?;
                op.hit("plugin_files.placed")?;
                op.check()?;
                let metadata = restore.map_or(&plan.state, |r| &r.state);
                let mod_row = metadata["mods"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|r| r["id"] == plan.mod_id)
                    .ok_or_else(|| Error::invalid("Owned mod metadata missing"))?;
                let manifest = if restore.is_none() {
                    let raw = text(mod_row, "manifest");
                    let mut manifest = encoding::parse_json(if raw.is_empty() { "{}" } else { raw })?;
                    manifest
                        .as_object_mut()
                        .ok_or_else(|| Error::invalid("Invalid owned manifest"))?
                        .retain(|k, _| fold(k) != fold(&plan.old));
                    manifest[&plan.new] = record["replacement"].clone();
                    manifest.to_string()
                } else {
                    text(mod_row, "manifest").to_string()
                };
                tx.execute(
                    "UPDATE mods SET manifest=? WHERE id=?",
                    params![manifest, plan.mod_id],
                )?;
                update_profiles(
                    tx,
                    metadata,
                    restore.is_none().then_some((
                        if plan.action == "rename" { plan.old.as_str() } else { "" },
                        plan.new.as_str(),
                    )),
                )?;
                schema(tx)?;
                let expected = digest(&state(tx)?);
                tx.execute(
                    "INSERT INTO plugin_file_operations VALUES (?,?,?,?,?,?,?,?)",
                    params![
                        operation,
                        plan.mod_id,
                        plan.old,
                        plan.new,
                        plan.state.to_string(),
                        expected,
                        plan.original.to_string(),
                        record["replacement"].to_string()
                    ],
                )?;
                op.hit("plugin_files.before-commit")?;
                op.check()
            })
        })?;
        op.hit("plugin_files.committed")?;
        recover_one(library, &record, op)?;
        Ok(operation.clone())
    })();
    match result {
        Ok(operation) => Ok(operation),
        Err(error) => {
            let recovered = recover_one(library, &record, &Op::none())?;
            if recovered["committed"] == true {
                Ok(operation)
            } else {
                Err(error)
            }
        }
    }
}

/// Applies a review (or, with `restore`, puts back a recorded state) and returns the operation id.
pub fn apply(
    library: &Library,
    plan: &Review,
    writer: Option<&FlagWriter<'_>>,
    restore: Option<&Restore>,
    op: &Op,
) -> Result<String> {
    library.runtime_write_guard()?;
    if plan.library_id != library.id() {
        return Err(Error::invalid("Owned plugin review belongs to another library."));
    }
    let _lease = library.lock(false)?;
    apply_locked(library, plan, writer, restore, op)
}

pub fn recover(library: &Library) -> Result<Vec<RecoveryEntry>> {
    let root = library.root().join(".plugin-actions");
    reject_links(&root)?;
    if !root.exists() {
        return Ok(Vec::new());
    }
    let _lease = library.lock(false)?;
    let mut folders = std::fs::read_dir(&root)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    folders.sort();
    let mut results = Vec::new();
    for folder in folders {
        transaction_key(&folder.file_name().unwrap_or_default().to_string_lossy())?;
        reject_links(&folder)?;
        let journal = folder.join("journal.json");
        reject_links(&journal)?;
        if journal.exists() {
            if journal.metadata()?.len() > 4096 {
                return Err(Error::invalid("Owned plugin recovery journal exceeds 4 KiB."));
            }
            let record = encoding::parse_json(&std::fs::read_to_string(journal)?)?;
            results.push(RecoveryEntry::Record(recover_one(library, &record, &Op::none())?));
        }
    }
    Ok(results)
}

/// Undoes a recorded operation if nothing else changed the owned metadata since.
pub fn undo(library: &Library, identifier: &str, op: &Op) -> Result<String> {
    let (row, current) = library.db(|db| {
        schema(db.conn())?;
        let row = records(
            db.conn(),
            "SELECT * FROM plugin_file_operations WHERE id=?",
            [transaction_key(identifier)?],
        )?
        .into_iter()
        .next();
        Ok((row, state(db.conn())?))
    })?;
    let blocked = || {
        Error::invalid(
            "Owned plugin metadata changed since that action; Undo is blocked to preserve later changes.",
        )
    };
    let row = row.ok_or_else(blocked)?;
    if digest(&current) != text(&row, "expected") {
        return Err(blocked());
    }
    let original = encoding::parse_json(text(&row, "replacement"))?;
    let plan = Review {
        library_id: library.id().into(),
        mod_id: text(&row, "mod_id").into(),
        profile_id: String::new(),
        old: text(&row, "new").into(),
        new: text(&row, "old").into(),
        action: "undo".into(),
        expected: text(&row, "expected").into(),
        original,
        inputs: Vec::new(),
        state: current,
    };
    let restore = Restore {
        state: encoding::parse_json(text(&row, "snapshot"))?,
        file: encoding::parse_json(text(&row, "original"))?,
        path: library
            .root()
            .join(".plugin-actions")
            .join(identifier)
            .join("original"),
    };
    apply(library, &plan, None, Some(&restore), op)
}
