//! The isolated filespace helper: validates a reviewed runtime request, builds the session's
//! output folders, mounts the filespace, starts the game suspended and supervises its tree.
//!
//! Runs as `<host exe> --modbox21-runtime-helper <request.json>` (see [`runtime_helper_main`]).

use crate::error::{Error, Result};
use crate::executables::game_binary;
use crate::fs::{LinkCheck, in_parallel, reject_links, relative_path, snapshot_directory, unlinked_fingerprint};
use crate::keys::transaction_key;
use crate::lease::FileLease;
use crate::library_runtime::Library;
use crate::library_view::{LIBRARY_MARKER, TargetState};
use crate::native_builder::Builder;
use crate::op::Op;
use crate::plugin_inventory::{Scope, validate_runtime};
use crate::process_identity::ProcessIdentity;
use crate::profile_state::{read_text, runtime_ini};
use crate::runtime::{
    HELPER_FLAG, McpSession, PROJECT_RUNTIME, RuntimePlan, profile_signature,
    validate_f4se_configuration,
};
use crate::text::fold;
use crate::{encoding, f4se_setup};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const REQUEST_LIMIT: u64 = 100 * 1024 * 1024;
const OWNER_LIMIT: u64 = 65536;
const SHARING_RETRIES: usize = 20;

/// Called with the new process's id and creation identity before it is resumed. The identity is
/// `None` only when it could not be verified.
pub type BeforeResume<'a> = &'a dyn Fn(u32, Option<&ProcessIdentity>) -> Result<()>;

/// The filespace the game runs in; `process_supervision::Vfs` in production.
pub trait Adapter {
    /// Project filespace only: where its manifest lives and which roots it must protect.
    fn configure(&mut self, owner: &Path, config: &Path, protected: &[PathBuf]) -> Result<()>;
    fn link_directory(&mut self, source: &Path, target: &Path, create: bool) -> Result<()>;
    fn link_file(&mut self, source: &Path, target: &Path) -> Result<()>;
    fn start(
        &mut self,
        argv: &[String],
        cwd: &Path,
        before_resume: Option<BeforeResume<'_>>,
        environment: Option<&BTreeMap<String, String>>,
    ) -> Result<u32>;
    fn running_processes(&mut self) -> Result<Vec<ProcessIdentity>>;
    fn exit_code(&self) -> Result<Option<u32>>;
    fn identity_unverified(&self) -> bool;
    fn close(&mut self);
}

#[cfg(windows)]
impl Adapter for crate::process_supervision::Vfs {
    fn configure(&mut self, owner: &Path, config: &Path, protected: &[PathBuf]) -> Result<()> {
        Self::configure(self, owner, config, protected)
    }

    fn link_directory(&mut self, source: &Path, target: &Path, create: bool) -> Result<()> {
        Self::link_directory(self, source, target, create)
    }

    fn link_file(&mut self, source: &Path, target: &Path) -> Result<()> {
        Self::link_file(self, source, target)
    }

    fn start(
        &mut self,
        argv: &[String],
        cwd: &Path,
        before_resume: Option<BeforeResume<'_>>,
        environment: Option<&BTreeMap<String, String>>,
    ) -> Result<u32> {
        Self::start(self, argv, cwd, before_resume, environment)
    }

    fn running_processes(&mut self) -> Result<Vec<ProcessIdentity>> {
        Self::running_processes(self)
    }

    fn exit_code(&self) -> Result<Option<u32>> {
        Self::exit_code(self)
    }

    fn identity_unverified(&self) -> bool {
        Self::identity_unverified(self)
    }

    fn close(&mut self) {
        Self::close(self)
    }
}

/// `(project filespace folder, session name)` -> the adapter for this session.
pub type Factory<'a> = &'a dyn Fn(&Path, &str) -> Result<Box<dyn Adapter>>;

fn real_wait(duration: Duration) {
    std::thread::sleep(duration);
}

pub struct HelperEnv<'a> {
    /// `None` loads the real native filespace.
    pub factory: Option<Factory<'a>>,
    pub wait: &'a dyn Fn(Duration),
    /// How long to wait for the manager's owner acknowledgement.
    pub owner_timeout: Duration,
    /// Validates the project filespace payload; required without a factory.
    pub builder: Option<&'a Builder>,
}

impl Default for HelperEnv<'_> {
    fn default() -> Self {
        Self {
            factory: None,
            wait: &real_wait,
            owner_timeout: Duration::from_secs(30),
            builder: None,
        }
    }
}

fn is_sharing_conflict(error: &std::io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

/// Writes `status.json` atomically with the helper's identity; the replace is retried only
/// for Windows reader sharing conflicts.
pub fn write_status(path: &Path, fields: &Value) -> Result<()> {
    write_status_with(path, fields, &|from, to| std::fs::rename(from, to), &|| {
        std::thread::sleep(Duration::from_millis(10))
    })
}

pub fn write_status_with(
    path: &Path,
    fields: &Value,
    replace: &dyn Fn(&Path, &Path) -> std::io::Result<()>,
    pause: &dyn Fn(),
) -> Result<()> {
    let temporary = path.with_extension("tmp");
    reject_links(path)?;
    reject_links(&temporary)?;
    let mut status = json!({
        "helper_pid": std::process::id(),
        "helper_identity": current_identity()?,
    });
    status.as_object_mut().expect("status is an object").extend(
        fields
            .as_object()
            .ok_or_else(|| Error::invalid("Invalid runtime status fields."))?
            .clone(),
    );
    write_text(&temporary, &status.to_string(), false)?;
    for attempt in 0..SHARING_RETRIES {
        match replace(&temporary, path) {
            Ok(()) => return Ok(()),
            Err(error) if is_sharing_conflict(&error) && attempt + 1 < SHARING_RETRIES => pause(),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn current_identity() -> Result<ProcessIdentity> {
    crate::process_identity::current_process_identity()
}

#[cfg(not(windows))]
fn current_identity() -> Result<ProcessIdentity> {
    Err(Error::invalid("Project filespace launch requires Windows."))
}

/// `Path.write_text(encoding="utf-8")`: newlines become CRLF on Windows unless `raw`.
fn write_text(path: &Path, text: &str, raw: bool) -> Result<()> {
    if cfg!(windows) && !raw {
        std::fs::write(path, text.replace('\n', "\r\n"))?;
    } else {
        std::fs::write(path, text)?;
    }
    Ok(())
}

fn replace_file(source: &Path, target: &Path) -> Result<()> {
    std::fs::rename(source, target)?;
    Ok(())
}

/// Session folders copied from the profile whose changes go back to it when the game exits.
/// Saves stay per session (`import-saves` carries one forward); plugin lists are manager-owned.
const PERSISTED: [&str; 2] = ["overwrite", "ini"];

fn stamps(root: &Path) -> Result<BTreeMap<String, (u64, std::time::SystemTime)>> {
    let mut tree = crate::fs::FileTree::new(root)?;
    let mut result = BTreeMap::new();
    while let Some(entry) = tree.next_entry() {
        let (name, _, info) = entry?;
        result.insert(name, (info.len(), info.modified()?));
    }
    Ok(result)
}

/// Copies into `profile` every file the session created or changed since `copied` was taken.
/// Concurrent sessions of one profile only write back what each changed; the last one wins.
// shortcut: a file the game deleted stays in the profile, upgrade if a mod relies on deleting its own file.
fn keep_changes(session: &Path, profile: &Path, copied: &BTreeMap<String, (u64, std::time::SystemTime)>) -> Result<()> {
    let mut tree = crate::fs::FileTree::new(session)?;
    while let Some(entry) = tree.next_entry() {
        let (name, path, info) = entry?;
        // FusionMCP writes per-session screenshots; carrying them makes every launch copy all earlier ones.
        if fold(&name).starts_with("fusionmcp/") {
            continue;
        }
        if copied.get(&name) != Some(&(info.len(), info.modified()?)) {
            keep_file(&path, &profile.join(&name))?;
        }
    }
    Ok(())
}

fn keep_file(source: &Path, target: &Path) -> Result<()> {
    let parent = target.parent().unwrap_or(Path::new(""));
    reject_links(parent)?;
    std::fs::create_dir_all(parent)?;
    // Unique: sessions of one profile can finish together and write the same file.
    let temporary = staged(&target.with_extension(uuid::Uuid::new_v4().simple().to_string()));
    reject_links(target)?;
    reject_links(&temporary)?;
    std::fs::copy(source, &temporary)?;
    replace_file(&temporary, target)
}

/// The position of the first file that no longer has its reviewed signature.
fn first_changed(files: &[(&str, crate::runtime::Signature)], links: &mut LinkCheck) -> Result<Option<usize>> {
    for (path, _) in files {
        links.reject_folder(Path::new(path).parent().unwrap_or(Path::new("")))?;
    }
    let same = in_parallel(files, |(path, expected)| {
        Ok(crate::executables::signature(unlinked_fingerprint(Path::new(path))?) == *expected)
    })?;
    Ok(same.iter().position(|same| !same))
}

/// Re-checks every fingerprint the review recorded; nothing may have changed since.
pub fn validate_files(plan: &RuntimePlan) -> Result<()> {
    let mut links = LinkCheck::default();
    for (name, source, expected) in &plan.root_files {
        let lower = fold(name);
        let version = lower
            .strip_prefix("f4se_")
            .and_then(|s| s.strip_suffix(".dll"))
            .is_some_and(|s| {
                let parts: Vec<_> = s.split('_').collect();
                parts.len() == 3
                    && parts
                        .iter()
                        .all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
            });
        if lower != "f4se_steam_loader.dll" && lower != "f4se_loader.exe" && !version {
            return Err(Error::invalid("Unsupported F4SE root mapping."));
        }
        if first_changed(&[(source.as_str(), *expected)], &mut links)?.is_some() {
            return Err(Error::invalid("Managed F4SE changed after launch review."));
        }
    }
    let targets: Vec<_> = plan.target_signatures.iter().map(|(path, expected)| (path.as_str(), *expected)).collect();
    if first_changed(&targets, &mut links)?.is_some() {
        return Err(Error::invalid(
            "F4SE target or configuration changed after review; no process was started.",
        ));
    }
    for (name, _, _) in &plan.files {
        relative_path(name, false)?;
    }
    let files: Vec<_> = plan.files.iter().map(|(_, source, expected)| (source.as_str(), *expected)).collect();
    if let Some(at) = first_changed(&files, &mut links)? {
        return Err(Error::invalid(format!(
            "Mod file changed after launch review: {}. Review the profile again.",
            plan.files[at].0
        )));
    }
    for name in &plan.hidden {
        relative_path(name, false)?;
    }
    let binary = plan.launch.argv.first().map_or("", String::as_str);
    if first_changed(&[(binary, plan.launch.signature)], &mut links)?.is_some() {
        return Err(Error::invalid(
            "Executable changed after review; no process was started.",
        ));
    }
    Ok(())
}

fn checkpoint(cancel: &Path) -> Result<()> {
    reject_links(cancel)?;
    if cancel.exists() {
        return Err(Error::Cancelled(
            "Launch cancelled before process creation; no game was started.".into(),
        ));
    }
    Ok(())
}

fn read_request(path: &Path) -> Result<RuntimePlan> {
    reject_links(path)?;
    if std::fs::metadata(path)?.len() > REQUEST_LIMIT {
        return Err(Error::invalid("Runtime request exceeds its safety limit."));
    }
    serde_json::from_slice(&std::fs::read(path)?)
        .map_err(|e| Error::invalid(format!("Invalid runtime request: {e}")))
}

fn read_json(path: &Path) -> Result<Value> {
    encoding::parse_json(&std::fs::read_to_string(path)?)
}

#[derive(Default)]
struct Progress {
    children: Vec<u32>,
    process_identity: Option<ProcessIdentity>,
    child_identities: Vec<ProcessIdentity>,
}

fn report(status: &Path, extra: &Map<String, Value>, fields: Value) -> Result<()> {
    let mut merged = extra.clone();
    if let Value::Object(fields) = fields {
        merged.extend(fields);
    }
    write_status(status, &Value::Object(merged))
}

fn mount(adapter: &mut dyn Adapter, source: &Path, target: &Path) -> Result<()> {
    adapter.link_directory(source, target, true)
}

/// Entry point for one request: checks the metadata owner, takes its shared library lease and
/// runs the session. Returns the helper's exit code (0 when the game exited cleanly).
pub fn run(request_path: &Path, env: &HelperEnv<'_>) -> Result<i32> {
    let request_path = std::path::absolute(request_path)?;
    let plan = read_request(&request_path)?;
    let state = PathBuf::from(&plan.library_root);
    let owner = if plan.metadata_root.is_empty() {
        state.clone()
    } else {
        PathBuf::from(&plan.metadata_root)
    };
    reject_links(&owner)?;
    reject_links(&owner.join(LIBRARY_MARKER))?;
    if !owner.join(LIBRARY_MARKER).is_file() {
        return Err(Error::invalid("Runtime metadata owner is unavailable."));
    }
    if !plan.target_id.is_empty() {
        if state
            != owner
                .join(".launch-targets")
                .join(transaction_key(&plan.target_id)?)
        {
            return Err(Error::invalid("Target runtime owner differs."));
        }
    } else if owner != state {
        return Err(Error::invalid("Unexpected runtime metadata owner."));
    }
    let _lease = FileLease::acquire(&owner.join(".library.lock"), true)?;
    run_session(&request_path, plan, env)
}

struct Session {
    adapter: Option<Box<dyn Adapter>>,
    started: bool,
    completed: bool,
    process_failed: bool,
    lock: Option<FileLease>,
    #[allow(dead_code)]
    mcp: Option<McpSession>,
    pid: Value,
}

fn run_session(request_path: &Path, plan: RuntimePlan, env: &HelperEnv<'_>) -> Result<i32> {
    let root = PathBuf::from(&plan.library_root);
    reject_links(&root)?;
    if !root.join(LIBRARY_MARKER).is_file()
        || !request_path.starts_with(root.join("runtime").join("sessions"))
    {
        return Err(Error::invalid(
            "Runtime requests must belong to a manager-owned library session.",
        ));
    }
    let session = request_path
        .parent()
        .ok_or_else(|| Error::invalid("Invalid runtime request path."))?;
    let status = session.join("status.json");
    let cancel = session.join("cancel");
    let profile_key = relative_path(&plan.launch.profile_id, false)?;
    if profile_key.contains('/') {
        return Err(Error::invalid("Invalid local profile identity."));
    }
    write_status(
        &status,
        &json!({"state": "starting", "profile_id": profile_key}),
    )?;
    let profile = session.join("output");
    reject_links(&profile)?;
    std::fs::create_dir_all(&profile)?;
    let lock_path = profile.join("active.lock");
    reject_links(&lock_path)?;
    let active_path = session.join("active.json");
    reject_links(&active_path)?;
    let isolate = plan.isolate_documents;
    let ini_target = PathBuf::from(&plan.ini_target);
    let mut extra = Map::new();
    extra.insert("output_root".into(), json!(profile.to_string_lossy()));
    extra.insert("isolate_documents".into(), json!(isolate));
    let documents = if isolate {
        profile.join("ini")
    } else {
        ini_target.clone()
    };
    extra.insert("documents_root".into(), json!(documents.to_string_lossy()));
    let logs = if isolate {
        profile.join("f4se-logs")
    } else {
        ini_target.join("F4SE")
    };
    extra.insert("f4se_logs".into(), json!(logs.to_string_lossy()));
    let progress = RefCell::new(Progress::default());
    let extra = RefCell::new(extra);
    let mut run = Session {
        adapter: None,
        started: false,
        completed: false,
        process_failed: false,
        lock: None,
        mcp: None,
        pid: Value::Null,
    };
    let result = execute(
        &mut run,
        &plan,
        env,
        &root,
        session,
        &profile,
        &lock_path,
        &active_path,
        &status,
        &cancel,
        &profile_key,
        &progress,
        &extra,
    );
    let outcome = match result {
        Ok(()) => Ok(i32::from(run.process_failed)),
        Err(error) => {
            let state = progress.borrow();
            let failed = if run.started || !state.children.is_empty() {
                "supervision-failed"
            } else if error.is_cancelled() {
                "cancelled"
            } else {
                "failed"
            };
            let unverified = run
                .adapter
                .as_ref()
                .is_some_and(|adapter| adapter.identity_unverified());
            report(
                &status,
                &extra.borrow(),
                json!({
                    "state": failed,
                    "error": error.to_string(),
                    "pid": run.pid,
                    "process_identity": state.process_identity,
                    "children": state.children,
                    "child_identities": state.child_identities,
                    "identity_unverified": unverified,
                    "profile_id": profile_key,
                }),
            )
            .map(|()| 1)
        }
    };
    if let Some(adapter) = run.adapter.as_mut() {
        adapter.close();
    }
    let unlocked = (|| -> Result<()> {
        let idle = progress.borrow().children.is_empty();
        if run.lock.is_some() && (run.completed || (!run.started && idle)) && active_path.is_file()
        {
            std::fs::remove_file(&active_path)?;
        }
        Ok(())
    })();
    run.mcp = None;
    run.lock = None;
    unlocked?;
    outcome
}

#[allow(clippy::too_many_arguments)]
fn execute(
    run: &mut Session,
    plan: &RuntimePlan,
    env: &HelperEnv<'_>,
    root: &Path,
    session: &Path,
    profile: &Path,
    lock_path: &Path,
    active_path: &Path,
    status: &Path,
    cancel: &Path,
    profile_key: &str,
    progress: &RefCell<Progress>,
    extra: &RefCell<Map<String, Value>>,
) -> Result<()> {
    let baseline_profile = root.join("runtime").join("profiles").join(profile_key);
    run.lock = Some(FileLease::acquire(lock_path, false)?);
    write_text(
        active_path,
        &json!({"session": session.file_name().unwrap_or_default().to_string_lossy()}).to_string(),
        false,
    )?;
    checkpoint(cancel)?;
    let owner_path = session.join("owner.json");
    reject_links(&owner_path)?;
    report(
        status,
        &extra.borrow(),
        json!({"state": "starting", "phase": "awaiting-owner", "profile_id": profile_key}),
    )?;
    let deadline = Instant::now() + env.owner_timeout;
    loop {
        checkpoint(cancel)?;
        if owner_path.is_file() {
            if std::fs::metadata(&owner_path)?.len() > OWNER_LIMIT {
                return Err(Error::invalid(
                    "Runtime owner acknowledgement exceeds its safety limit.",
                ));
            }
            let owner = read_json(&owner_path)?;
            let identity = ProcessIdentity::parse(&owner["helper_identity"]);
            if owner["profile_id"] != profile_key
                || owner["helper_pid"] != std::process::id()
                || identity.is_none()
                || identity != Some(current_identity()?)
            {
                return Err(Error::invalid(
                    "Runtime owner acknowledgement does not match this helper's creation identity.",
                ));
            }
            break;
        }
        if Instant::now() >= deadline {
            return Err(Error::invalid(
                "No validated runtime owner acknowledgement; no native process was started.",
            ));
        }
        (env.wait)(Duration::from_millis(50));
    }
    validate_files(plan)?;
    let f4se = Path::new(&plan.launch.executable.binary)
        .file_name()
        .is_some_and(|v| fold(&v.to_string_lossy()) == "f4se_loader.exe");
    let mapped: Vec<(String, PathBuf)> = plan
        .files
        .iter()
        .map(|(name, source, _)| (name.clone(), PathBuf::from(source)))
        .collect();
    let validate_ini = || -> Result<()> {
        if f4se {
            validate_f4se_configuration(Path::new(&plan.game_root), root, profile_key, &mapped)?;
        }
        Ok(())
    };
    validate_ini()?;
    let metadata_root = if plan.metadata_root.is_empty() {
        root.to_path_buf()
    } else {
        PathBuf::from(&plan.metadata_root)
    };
    let (base, _) = Library::open(&metadata_root, false)?;
    let target = !plan.target_id.is_empty();
    let scope = if target {
        reject_links(&metadata_root.join(LIBRARY_MARKER))?;
        let state = base.db(|db| TargetState::open(db.conn(), &base, &plan.target_id))?;
        if state.root != root {
            return Err(Error::invalid(
                "Target runtime state does not match its registered owner.",
            ));
        }
        Scope::targeted(&base, state)
    } else if metadata_root != root {
        return Err(Error::invalid("Unexpected runtime metadata root."));
    } else {
        Scope::plain(&base)
    };
    let validate_target = || -> Result<()> {
        if target {
            let found = base
                .db(|db| scope.view().target(db.conn()))?
                .ok_or_else(|| Error::invalid("This launch target no longer exists."))?;
            if game_binary(Path::new(&plan.launch.executable.binary)) {
                f4se_setup::validate_launch(&found, &Op::none(), Some(root))?;
            }
        }
        Ok(())
    };
    validate_target()?;
    if profile_signature(&scope, profile_key)? != plan.profile_signature {
        return Err(Error::invalid(
            "Profile changed after runtime review; no process was started.",
        ));
    }
    if plan.runtime != PROJECT_RUNTIME {
        return Err(Error::invalid(
            "This plan names an unsupported runtime backend; no process was started.",
        ));
    }
    let bundle = match (env.factory, env.builder) {
        (_, Some(builder)) => builder.validate(Path::new(&plan.bundle_root), &Op::none())?,
        (Some(_), None) => PathBuf::from(&plan.bundle_root),
        (None, None) => {
            return Err(Error::invalid(
                "The project filespace builder is unavailable.",
            ));
        }
    };
    let directories: BTreeMap<&str, PathBuf> = [
        "overwrite",
        "plugins",
        "ini",
        "saves",
        "f4se-logs",
        "temp",
        "game-root",
    ]
    .into_iter()
    .map(|name| (name, profile.join(name)))
    .collect();
    let saves = if target {
        base.db(|db| scope.view().owned_save_root(db.conn(), profile_key))?
    } else {
        baseline_profile.join("saves")
    };
    if !plan.save_root.is_empty() && Path::new(&plan.save_root) != saves {
        return Err(Error::invalid(
            "Owned save scope changed after runtime review.",
        ));
    }
    let namespace = if target {
        base.db(|db| scope.view().save_namespace(db.conn(), profile_key))?
    } else {
        profile_key.to_owned()
    };
    if plan.save_subpath != format!("__ModBox21Saves_{namespace}") {
        return Err(Error::invalid(
            "Owned save namespace changed after runtime review.",
        ));
    }
    let isolate = plan.isolate_documents;
    for name in ["overwrite", "ini", "saves"] {
        if name == "saves" && !isolate {
            continue;
        }
        let source = if name == "saves" {
            saves.clone()
        } else {
            baseline_profile.join(name)
        };
        snapshot_directory(&source, &directories[name])?;
    }
    // Taken before the INIs are rendered, so a rendered INI always goes back with its baseline digest.
    let copied: Vec<_> = PERSISTED.iter().map(|name| stamps(&directories[name])).collect::<Result<_>>()?;
    let mcp = McpSession::new(
        &std::env::temp_dir().join("modbox21-mcp-ports"),
        plan.mcp_port,
        plan.disable_mcp,
    )?;
    {
        let mut extra = extra.borrow_mut();
        extra.insert("mcp_port".into(), json!(mcp.port()));
        extra.insert("mcp_endpoint".into(), json!(mcp.endpoint()));
        extra.insert("mcp_disabled".into(), json!(mcp.disabled));
    }
    let mcp_environment = mcp.environment();
    run.mcp = Some(mcp);
    for path in directories.values() {
        reject_links(path)?;
        std::fs::create_dir_all(path)?;
    }
    let baseline_path = baseline_profile.join("ini_baseline.json");
    reject_links(&baseline_path)?;
    let baseline = if baseline_path.is_file() {
        read_json(&baseline_path)?
    } else {
        json!({})
    };
    let mut new_baseline = json!({});
    for (name, content, kind) in &plan.snapshots {
        if kind == "ini" {
            new_baseline[fold(name)] = json!(format!("{:x}", Sha256::digest(content.as_bytes())));
        }
    }
    for (name, content, kind) in &plan.snapshots {
        relative_path(name, false)?;
        if name.contains('/') || !matches!(kind.as_str(), "plugins" | "ini") {
            return Err(Error::invalid("Unsupported runtime snapshot path."));
        }
        let path = directories[kind.as_str()].join(name);
        reject_links(&path)?;
        if kind == "plugins" || !path.exists() || baseline[fold(name)] != new_baseline[fold(name)] {
            let temporary = staged(&path);
            reject_links(&temporary)?;
            write_text(&temporary, content, true)?;
            replace_file(&temporary, &path)?;
        }
    }
    write_text(
        &profile.join("ini_baseline.json"),
        &new_baseline.to_string(),
        false,
    )?;
    for (name, _, kind) in &plan.snapshots {
        if kind != "ini" {
            continue;
        }
        let path = directories["ini"].join(name);
        let rendered = runtime_ini(
            name,
            &read_text(&path, 8 * 1024 * 1024)?,
            if isolate { &namespace } else { "" },
        )?;
        let temporary = staged(&path);
        reject_links(&temporary)?;
        write_text(&temporary, &rendered, false)?;
        replace_file(&temporary, &path)?;
    }
    let folders: BTreeSet<&Path> = plan.files.iter().filter_map(|(name, _, _)| Path::new(name).parent()).collect();
    let mut links = LinkCheck::default();
    for folder in folders {
        let folder = directories["overwrite"].join(folder);
        links.reject_folder(&folder)?;
        std::fs::create_dir_all(folder)?;
    }
    for path in directories.values() {
        for item in crate::fs::FileTree::new(path)? {
            item?;
        }
    }
    checkpoint(cancel)?;
    let session_name = format!("b21_{}", uuid::Uuid::new_v4().simple());
    run.adapter = Some(match env.factory {
        Some(factory) => factory(&bundle, &session_name)?,
        None => native_adapter(&bundle, &session_name)?,
    });
    let active = run
        .adapter
        .as_mut()
        .expect("adapter was just built")
        .as_mut();
    active.configure(
        session,
        &session.join("filespace.txt"),
        &plan
            .protected_roots
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>(),
    )?;
    let game = PathBuf::from(&plan.game_root);
    for (name, source, _) in &plan.root_files {
        checkpoint(cancel)?;
        active.link_file(Path::new(source), &game.join(name))?;
    }
    let data = game.join("Data");
    reject_links(&data)?;
    mount(active, &directories["overwrite"], &data)?;
    let total = plan.files.len();
    for (position, (name, source, _)) in plan.files.iter().enumerate() {
        active.link_file(Path::new(source), &data.join(name))?;
        if position % 256 == 0 {
            checkpoint(cancel)?;
            report(
                status,
                &extra.borrow(),
                json!({"state": "mapping", "files": position, "total": total}),
            )?;
        }
    }
    for name in &plan.hidden {
        checkpoint(cancel)?;
        // A file mapping beats the real Data folder, and one whose source never exists is
        // neither listed nor openable: a tombstone. `hidden/` is never created.
        active.link_file(&session.join("hidden").join(name), &data.join(name))?;
    }
    mount(active, &directories["overwrite"], &data)?;
    mount(
        active,
        &directories["plugins"],
        Path::new(&plan.plugin_target),
    )?;
    let ini_target = PathBuf::from(&plan.ini_target);
    if isolate {
        mount(active, &directories["ini"], &ini_target)?;
        mount(active, &directories["f4se-logs"], &ini_target.join("F4SE"))?;
    } else if !plan.main_inis {
        for (name, _, kind) in &plan.snapshots {
            if kind == "ini" {
                active.link_file(&directories["ini"].join(name), &ini_target.join(name))?;
            }
        }
    }
    mount(active, &directories["game-root"], &game)?;
    let save_target = ini_target.join(relative_path(&plan.save_subpath, false)?);
    reject_links(&save_target)?;
    if isolate && save_target.exists() {
        return Err(Error::invalid(
            "Reserved virtual save directory exists physically; launch refused.",
        ));
    }
    if isolate {
        mount(active, &directories["saves"], &save_target)?;
    }
    mount(active, &directories["temp"], &directories["temp"])?;
    checkpoint(cancel)?;
    validate_files(plan)?;
    validate_ini()?;
    if profile_signature(&scope, profile_key)? != plan.profile_signature {
        return Err(Error::invalid(
            "Profile changed during native mapping; no process was started.",
        ));
    }
    validate_target()?;
    let files = scope.snapshot(profile_key, false)?.profile.files;
    let winners: BTreeMap<String, PathBuf> = plan
        .files
        .iter()
        .map(|(name, source, _)| (fold(name), PathBuf::from(source)))
        .collect();
    validate_runtime(&files, &winners, &game, &directories["overwrite"])?;
    checkpoint(cancel)?;
    let mut environment = mcp_environment;
    environment.insert("SteamAppId".into(), "377160".into());
    environment.insert("SteamGameId".into(), "377160".into());
    let temp = directories["temp"].to_string_lossy().into_owned();
    environment.insert("TEMP".into(), temp.clone());
    environment.insert("TMP".into(), temp);
    let before_resume = |pid: u32, identity: Option<&ProcessIdentity>| -> Result<()> {
        {
            let mut state = progress.borrow_mut();
            state.children = vec![pid];
            state.process_identity = identity.cloned();
            state.child_identities = identity.cloned().into_iter().collect();
            report(
                status,
                &extra.borrow(),
                json!({
                    "state": "starting",
                    "pid": pid,
                    "process_identity": state.process_identity,
                    "children": state.children,
                    "child_identities": state.child_identities,
                    "profile_id": profile_key,
                }),
            )?;
        }
        if identity.is_none_or(|identity| identity.pid != pid) {
            return Err(Error::invalid(
                "Created process identity could not be verified; it was not resumed.",
            ));
        }
        checkpoint(cancel)
    };
    let pid = active.start(
        &plan.launch.argv,
        Path::new(&plan.launch.cwd),
        Some(&before_resume),
        Some(&environment),
    )?;
    run.pid = json!(pid);
    run.started = true;
    let title = plan.launch.executable.title.as_str();
    report(
        status,
        &extra.borrow(),
        json!({
            "state": "running",
            "pid": pid,
            "process_identity": progress.borrow().process_identity,
            "profile_id": profile_key,
            "title": title,
        }),
    )?;
    let mut empty = 0;
    while empty < 2 {
        let identities = active.running_processes()?;
        if identities.is_empty() {
            empty += 1;
        } else {
            empty = 0;
            let pids: Vec<u32> = identities.iter().map(|i| i.pid).collect();
            {
                let mut state = progress.borrow_mut();
                state.children = pids.clone();
                state.child_identities = identities.clone();
            }
            report(
                status,
                &extra.borrow(),
                json!({
                    "state": "running",
                    "pid": pid,
                    "process_identity": progress.borrow().process_identity,
                    "children": pids,
                    "child_identities": identities,
                    "profile_id": profile_key,
                    "title": title,
                }),
            )?;
        }
        (env.wait)(Duration::from_millis(200));
    }
    let exit_code = active.exit_code()?;
    run.process_failed = exit_code.is_some_and(|code| code != 0);
    for (name, copied) in PERSISTED.iter().zip(&copied) {
        keep_changes(&directories[name], &baseline_profile.join(name), copied)?;
    }
    // The digests say which profile INIs the kept copies were rendered from.
    keep_file(&profile.join("ini_baseline.json"), &baseline_profile.join("ini_baseline.json"))?;
    report(
        status,
        &extra.borrow(),
        json!({
            "state": if run.process_failed { "failed" } else { "completed" },
            "pid": pid,
            "process_identity": progress.borrow().process_identity,
            "exit_code": exit_code,
            "profile_id": profile_key,
        }),
    )?;
    run.completed = true;
    Ok(())
}

fn staged(path: &Path) -> PathBuf {
    path.with_extension(format!(
        "{}.new",
        path.extension().unwrap_or_default().to_string_lossy()
    ))
}

#[cfg(windows)]
fn native_adapter(bundle: &Path, session: &str) -> Result<Box<dyn Adapter>> {
    use crate::process_supervision::Vfs;
    Ok(Box::new(Vfs::project(bundle, session)?))
}

#[cfg(not(windows))]
fn native_adapter(_: &Path, _: &str) -> Result<Box<dyn Adapter>> {
    Err(Error::invalid("Project filespace launch requires Windows."))
}

/// Host entry: when `args` (the command line without the program name) is the helper request,
/// runs it and returns the process exit code; otherwise `None` and the host starts normally.
/// Every host binary calls this before touching its UI.
pub fn runtime_helper_main(args: &[OsString], builder: &Builder) -> Option<i32> {
    if args.first().is_none_or(|flag| *flag != HELPER_FLAG) {
        return None;
    }
    if args.len() != 2 {
        eprintln!("Runtime helper requires one owned request file.");
        return Some(2);
    }
    let env = HelperEnv {
        builder: Some(builder),
        ..HelperEnv::default()
    };
    Some(match run(Path::new(&args[1]), &env) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            1
        }
    })
}
