use crate::db::Db;
use crate::error::{Error, Result};
use crate::executables::{self, Executable};
use crate::fs::reject_links;
use crate::lease::FileLease;
use crate::library::{
    self, DeletedProfile, DownloadRecord, InstanceConfiguration, MigrationRun, ModChange, ModRow,
    Origin, Profile, ProfileSnapshot,
};
use crate::library_view::{LIBRARY_MARKER, LibraryBase, TargetState};
use crate::migration::{self, MigrationReview};
use crate::mo2_import;
use crate::mo2_inspection::ImportPreview;
use crate::nexus::NxmLink;
use crate::op::Op;
use crate::package::Package;
use crate::payload::{self, ExportPlan, NexusSource};
use crate::sessions;
use crate::transactions::{HistoryEntry, NexusOrigin, OwnedInstall, OwnedReview, RestoreEntry};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// A line of the recovery report shown after opening a library.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum RecoveryEntry {
    Message(String),
    /// Structured results, e.g. `{"kind":"plugin-file","id":...,"committed":...}`.
    Record(Value),
}

pub type InstallPlan = BTreeMap<String, String>;
pub type InstallOutcome = String;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOutcome {
    pub imported: usize,
    pub repaired: usize,
}

pub struct InstallOptions<'a> {
    pub enabled: bool,
    pub nexus: Option<NexusOrigin>,
    pub restore_directories: Vec<String>,
    pub validate_before_commit: Option<&'a (dyn Fn() -> Result<()> + Sync)>,
}

impl Default for InstallOptions<'_> {
    fn default() -> Self {
        Self {
            enabled: true,
            nexus: None,
            restore_directories: Vec::new(),
            validate_before_commit: None,
        }
    }
}

/// Paths and ids only: cheap to clone onto worker threads.
#[derive(Clone, Debug)]
pub struct Library {
    root: PathBuf,
    id: String,
    database: PathBuf,
    /// Session-folder timestamps of the last check that found no live runtime; while they are
    /// unchanged no session can have started, so the check is skipped.
    idle_sessions: Arc<Mutex<Option<SessionStamp>>>,
}

type SessionStamp = Vec<(PathBuf, Option<SystemTime>)>;

const RUNTIME_LOCKED: &str = "This library has a running native runtime. Close it before changing library metadata or payloads.";

/// Validates (or, with `create`, writes) the ownership marker and returns the library id.
fn open_marker(root: &Path, create: bool) -> Result<String> {
    reject_links(root)?;
    let marker = root.join(LIBRARY_MARKER);
    reject_links(&marker)?;
    if !marker.is_file() {
        if !create {
            return Err(Error::invalid(
                "Choose a manager-owned library, or create one in an empty folder.",
            ));
        }
        if root.exists() && std::fs::read_dir(root)?.next().transpose()?.is_some() {
            return Err(Error::invalid(
                "A new library requires an empty folder; existing folders cannot be adopted.",
            ));
        }
        std::fs::create_dir_all(root)?;
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)?;
        write!(
            file,
            "{}",
            serde_json::json!({"format":1,"id":uuid::Uuid::new_v4().simple().to_string()})
        )?;
    }
    let ownership: Value = serde_json::from_slice(&std::fs::read(&marker)?)
        .map_err(|e| Error::invalid(format!("Invalid library ownership marker: {e}")))?;
    if ownership.get("format").and_then(Value::as_i64) != Some(1) {
        return Err(Error::invalid(
            "Invalid library ownership marker: Unsupported manager library version.",
        ));
    }
    let id = ownership.get("id").and_then(Value::as_str).unwrap_or("");
    crate::keys::transaction_key(id).map_err(|_| {
        Error::invalid("Invalid library ownership marker: Invalid owned transaction identifier.")
    })?;
    for name in ["mods", ".staging", "exports", "downloads"] {
        let path = root.join(name);
        reject_links(&path)?;
        std::fs::create_dir_all(path)?;
    }
    Ok(id.to_string())
}

/// Creates the schema and adds the `mods` columns older libraries lack.
pub fn schema(connection: &rusqlite::Connection) -> Result<()> {
    connection.execute_batch(include_str!("library_schema.sql"))?;
    let columns = connection
        .prepare("PRAGMA table_info(mods)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<std::collections::BTreeSet<_>>>()?;
    for (name, definition) in [
        ("nexus_game", "TEXT NOT NULL DEFAULT ''"),
        ("nexus_mod_id", "INTEGER NOT NULL DEFAULT 0"),
        ("nexus_file_id", "INTEGER NOT NULL DEFAULT 0"),
        ("manifest", "TEXT NOT NULL DEFAULT ''"),
        ("categories_json", "TEXT NOT NULL DEFAULT ''"),
    ] {
        if !columns.contains(name) {
            connection.execute_batch(&format!("ALTER TABLE mods ADD COLUMN {name} {definition}"))?;
        }
    }
    Ok(())
}

fn owned_directories(root: &Path) -> Result<()> {
    for name in [".transactions", ".history"] {
        let path = root.join(name);
        reject_links(&path)?;
        match std::fs::create_dir(&path) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

impl Library {
    pub const MARKER: &'static str = LIBRARY_MARKER;

    /// Opens (or, with `create`, initializes) a library and, unless a runtime is active,
    /// finishes interrupted work in this order: owned transactions, plugin file actions,
    /// save transfers, overwrite changes, history and backup pruning, launch targets.
    pub fn open(root: impl AsRef<Path>, create: bool) -> Result<(Self, Vec<RecoveryEntry>)> {
        let root = std::path::absolute(root.as_ref())?;
        let id = open_marker(&root, create)?;
        let database = root.join("library.sqlite3");
        reject_links(&database)?;
        let library = Self { root, id, database, idle_sessions: Arc::default() };
        if library.runtime_active()? {
            owned_directories(&library.root)?;
            return Ok((library, Vec::new()));
        }
        library.db(|db| {
            schema(db.conn())?;
            executables::migrate(db.conn())
        })?;
        owned_directories(&library.root)?;
        let mut report = library.owned().recover()?;
        report.extend(crate::plugin_files::recover(&library)?);
        let none = Op::none();
        report.extend(crate::save_transfer::recover(&library, &none)?);
        report.extend(crate::overwrite::recover(&library)?);
        report.extend(crate::history_prune::recover(&library, &none)?);
        report.extend(crate::backup_prune::recover(&library, &none)?);
        report.extend(crate::target_review::recover(&library)?);
        Ok((library, report))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The library as a launch target sees it: the target's own state folder
    /// and id over the shared database.
    pub(crate) fn target_scope(&self, state: &TargetState) -> Library {
        Library {
            root: state.root.clone(),
            id: state.library_id.clone(),
            database: self.database.clone(),
            idle_sessions: Arc::default(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// A fresh connection per call, read-only while a runtime session is active. Database
    /// failures in that state point at the runtime instead.
    pub fn db<T>(&self, body: impl FnOnce(&mut Db) -> Result<T>) -> Result<T> {
        let locked = self.runtime_active()?;
        let mut db = Db::open(&self.database, locked)?;
        let result = body(&mut db);
        drop(db);
        match result {
            Err(Error::Database(_)) if locked => Err(Error::invalid(RUNTIME_LOCKED)),
            other => other,
        }
    }

    /// Every database call asks this, so a "no runtime" answer is reused until a session folder
    /// changes: starting a runtime always creates a session folder or an `active.json` pointer.
    pub fn runtime_active(&self) -> Result<bool> {
        let stamp = self.session_stamp();
        if self.idle_sessions.lock().unwrap().as_ref() == Some(&stamp) {
            return Ok(false);
        }
        let active = !sessions::active_sessions(&self.root)?.is_empty();
        *self.idle_sessions.lock().unwrap() = (!active).then_some(stamp);
        Ok(active)
    }

    fn session_stamp(&self) -> SessionStamp {
        let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let children = |path: &Path| -> Vec<PathBuf> {
            let mut found: Vec<PathBuf> = std::fs::read_dir(path).into_iter().flatten().flatten().map(|e| e.path()).collect();
            found.sort();
            found
        };
        let mut folders = Vec::new();
        let mut runtime = |root: &Path| {
            folders.push(root.join("runtime/sessions"));
            let profiles = root.join("runtime/profiles");
            folders.extend(children(&profiles));
            folders.push(profiles);
        };
        runtime(&self.root);
        let targets = self.root.join(".launch-targets");
        for target in children(&targets) {
            runtime(&target);
        }
        folders.push(targets);
        folders.into_iter().map(|folder| {
            let time = modified(&folder);
            (folder, time)
        }).collect()
    }

    pub fn runtime_write_guard(&self) -> Result<()> {
        if self.runtime_active()? {
            return Err(Error::invalid(
                "Close this library's running runtime before changing installed payloads.",
            ));
        }
        Ok(())
    }

    /// Lease on `<root>/.library.lock`; held for the length of an owned operation.
    pub fn lock(&self, shared: bool) -> Result<FileLease> {
        FileLease::acquire(&self.root.join(".library.lock"), shared)
    }

    pub fn profiles(&self) -> Result<Vec<Profile>> {
        self.db(|db| library::profiles(db.conn()))
    }

    pub fn rows(&self, profile: &str) -> Result<Vec<ModRow>> {
        self.db(|db| library::rows(db.conn(), profile))
    }

    pub fn unmanaged_names(&self, profile: &str) -> Result<Vec<String>> {
        self.db(|db| library::unmanaged_names(db.conn(), profile))
    }

    pub fn profile_snapshot(
        &self,
        profile: &str,
        include_signature: bool,
    ) -> Result<ProfileSnapshot> {
        self.db(|db| db.transaction(|tx| library::profile_snapshot(tx, profile, include_signature)))
    }

    pub fn import_mo2(
        &self,
        preview: &ImportPreview,
        selected: Option<&[String]>,
        reconcile: bool,
        op: &Op,
    ) -> Result<ImportOutcome> {
        self.import_mo2_replacing(preview, selected, reconcile, &[], op)
    }

    /// `import_mo2` that first drops the restore snapshots of the `replace` deleted profiles, in
    /// the same transaction, so they import fresh and a failed import keeps the snapshots.
    pub fn import_mo2_replacing(
        &self,
        preview: &ImportPreview,
        selected: Option<&[String]>,
        reconcile: bool,
        replace: &[String],
        op: &Op,
    ) -> Result<ImportOutcome> {
        let preview = serde_json::to_value(preview)
            .map_err(|e| Error::invalid(format!("Invalid import preview: {e}")))?;
        self.db(|db| {
            db.immediate(|tx| {
                for id in replace {
                    tx.execute("DELETE FROM deleted_profiles WHERE id=?", [id])?;
                }
                let (imported, repaired) =
                    mo2_import::import_mo2(tx, &self.root, &preview, selected, reconcile, false, op)?;
                Ok(ImportOutcome { imported, repaired })
            })
        })
    }

    /// Replaces an imported profile's mod list, order and MO2 profile files with the instance's.
    /// `target` is the selected launch target, whose own plugin files and mod switches would hide the synced ones.
    pub fn sync_mo2(
        &self,
        preview: &ImportPreview,
        profile: &str,
        target: Option<&str>,
        op: &Op,
    ) -> Result<ImportOutcome> {
        let preview = serde_json::to_value(preview)
            .map_err(|e| Error::invalid(format!("Invalid import preview: {e}")))?;
        let selected = [profile.to_owned()];
        self.db(|db| {
            db.immediate(|tx| {
                let (imported, repaired) =
                    mo2_import::import_mo2(tx, &self.root, &preview, Some(&selected), true, true, op)?;
                if let Some(target) = target {
                    crate::target_profiles::reset_plugins(tx, target, profile)?;
                    crate::target_sources::replace_switches(tx, target, profile, &json!({}))?;
                }
                Ok(ImportOutcome { imported, repaired })
            })
        })
    }

    pub fn save_migration_run(&self, source: &str, state: &str, report: &Value) -> Result<()> {
        self.db(|db| mo2_import::save_migration(db.conn(), source, state, report))
    }

    pub fn create_profile(
        &self,
        name: &str,
        clone: &str,
        template: &str,
        op: &Op,
    ) -> Result<Profile> {
        let id = self.db(|db| {
            db.immediate(|tx| {
                let id = library::create_profile(tx, name, clone, template, op)?;
                self.runtime_write_guard()?;
                Ok(id)
            })
        })?;
        self.profiles()?
            .into_iter()
            .find(|profile| profile.id == id)
            .ok_or_else(|| Error::invalid("Profile no longer exists in this library."))
    }

    pub fn delete_profile(&self, id: &str, op: &Op) -> Result<()> {
        self.db(|db| db.immediate(|tx| library::delete_profile(tx, id, op)))
    }

    pub fn restore_profile(&self, id: &str, op: &Op) -> Result<()> {
        self.db(|db| db.immediate(|tx| library::restore_profile(tx, id, op)))
    }
    pub fn customize(&self, profile: &str, mod_id: &str, change: &ModChange) -> Result<()> {
        self.db(|db| db.immediate(|tx| library::customize(tx, profile, mod_id, change)))
    }

    pub fn reorder(&self, profile: &str, mod_id: &str, priority: i64) -> Result<()> {
        self.db(|db| db.immediate(|tx| library::reorder(tx, profile, mod_id, priority)))
    }

    pub fn install(
        &self,
        package: &Package,
        plan: &InstallPlan,
        name: &str,
        profile: &str,
        opts: &InstallOptions<'_>,
        op: &Op,
    ) -> Result<InstallOutcome> {
        self.runtime_write_guard()?;
        let mut options = OwnedInstall::new(name, profile);
        options.enabled = opts.enabled;
        options.nexus = opts.nexus.clone();
        options.restore_directories = opts.restore_directories.clone();
        options.validate_before_commit = opts.validate_before_commit;
        self.owned().install(Some(package), plan, &options, op)
    }

    pub fn review_owned(&self, mod_id: &str, op: &Op) -> Result<OwnedReview> {
        self.owned().review(mod_id, op)
    }

    pub fn reinstall(
        &self,
        review: &OwnedReview,
        package: &Package,
        plan: &InstallPlan,
        opts: &InstallOptions<'_>,
        op: &Op,
    ) -> Result<InstallOutcome> {
        self.runtime_write_guard()?;
        let mut options = OwnedInstall::new(&review.name, "");
        options.enabled = opts.enabled;
        options.nexus = opts.nexus.clone();
        options.review = Some(review.clone());
        options.restore_directories = opts.restore_directories.clone();
        options.validate_before_commit = opts.validate_before_commit;
        self.owned().install(Some(package), plan, &options, op)
    }

    /// Returns the recovery operation id that `restore` takes.
    pub fn uninstall(&self, review: &OwnedReview, op: &Op) -> Result<String> {
        self.runtime_write_guard()?;
        self.owned().uninstall(review, op)
    }

    pub fn history(&self) -> Result<Vec<HistoryEntry>> {
        self.owned().history()
    }

    pub fn review_restore(
        &self,
        operation: &str,
        op: &Op,
    ) -> Result<(RestoreEntry, Option<OwnedReview>)> {
        self.owned().review_restore(operation, op)
    }

    pub fn restore(
        &self,
        operation: &str,
        review: Option<&OwnedReview>,
        backup_token: Option<&str>,
        op: &Op,
    ) -> Result<String> {
        self.runtime_write_guard()?;
        self.owned().restore(operation, review, backup_token, op)
    }

    pub fn empty_mod(&self, profile: &str, name: &str, after: &str, op: &Op) -> Result<String> {
        self.owned().empty_mod(profile, name, after, op)
    }

    pub fn review_migration(&self, mod_ids: &[String], op: &Op) -> Result<MigrationReview> {
        migration::review(self, mod_ids, op)
    }

    pub fn migrate(&self, review: &MigrationReview, op: &Op) -> Result<Vec<String>> {
        self.runtime_write_guard()?;
        migration::copy(self, review, op)
    }

    pub fn export_plan(&self, profile: &str, op: &Op) -> Result<ExportPlan> {
        self.db(|db| payload::export_plan(db.conn(), profile, op))
    }

    pub fn export(&self, plan: &ExportPlan, op: &Op) -> Result<PathBuf> {
        payload::export(&self.root, plan, op)
    }

    pub fn download_nexus(
        &self,
        client: &dyn NexusSource,
        link: &NxmLink,
        op: &Op,
    ) -> Result<PathBuf> {
        self.db(|db| payload::download_nexus(&self.root, db.conn(), client, link, op))
    }

    pub fn executables(&self, instance: &str) -> Result<Vec<Executable>> {
        self.db(|db| executables::records(db.conn(), instance))
    }

    pub fn save_executable(&self, executable: &Executable) -> Result<Executable> {
        self.db(|db| executables::save(db.conn(), executable.clone()))
    }

    pub fn remove_executable(&self, id: &str) -> Result<()> {
        self.db(|db| executables::remove(db.conn(), id))
    }

    pub fn configurations(&self) -> Result<Vec<InstanceConfiguration>> {
        self.db(|db| library::configurations(db.conn()))
    }

    pub fn origins(&self) -> Result<BTreeMap<String, Origin>> {
        self.db(|db| library::origins(db.conn()))
    }

    pub fn downloads(&self) -> Result<Vec<DownloadRecord>> {
        self.db(|db| library::downloads(db.conn()))
    }

    pub fn migration_runs(&self) -> Result<Vec<MigrationRun>> {
        self.db(|db| library::migration_runs(db.conn()))
    }

    pub fn deleted_profiles(&self) -> Result<Vec<DeletedProfile>> {
        self.db(|db| library::deleted_profiles(db.conn()))
    }
}

impl LibraryBase for Library {
    fn root(&self) -> &Path {
        &self.root
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn runtime_write_guard(&self) -> Result<()> {
        Library::runtime_write_guard(self)
    }
}
