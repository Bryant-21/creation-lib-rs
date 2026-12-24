//! `launch`, `status` and `stop`: a profile started through the project filespace helper,
//! observed and stopped by its recorded process identities (never by a bare PID).

use super::{Agent, overrides, display, ini, profile, py_repr, session_name, to_value};
use crate::error::{Error, Result};
use crate::executables::{Executable, resolve};
use crate::fs::reject_links;
use crate::plugin_inventory::Scope;
use crate::process_identity::ProcessState;
use crate::runtime::{HelperProcess, StartOptions, session_status, validate_mcp_options};
use crate::runtime_plan::{PrepareOptions, prepare};
use crate::text::fold;
use crate::{runtime, sessions};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub type HelperSpawn = dyn Fn(&[String], &Path) -> std::io::Result<Box<dyn HelperProcess>> + Send + Sync;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// Hidden console; leaves the manager's job when Windows allows it, else stays in it.
pub(crate) fn detached<T>(attempt: impl Fn(u32) -> std::io::Result<T>) -> std::io::Result<T> {
    match attempt(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB) {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => attempt(CREATE_NO_WINDOW),
        other => other,
    }
}

#[cfg(windows)]
pub fn detached_spawn(argv: &[String], cwd: &Path) -> std::io::Result<Box<dyn HelperProcess>> {
    detached(|flags| runtime::spawn_isolated(argv, cwd, flags))
}

#[cfg(not(windows))]
pub fn detached_spawn(_: &[String], _: &Path) -> std::io::Result<Box<dyn HelperProcess>> {
    Err(std::io::Error::other("Project filespace launch requires Windows."))
}

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// `FILE:SECTION:KEY=VALUE` specs, applied after the defaults.
    pub overrides: Vec<String>,
    pub agent_defaults: bool,
    /// `auto`, `profile` or `global`.
    pub ini_source: String,
    pub accept_minimal_ini: bool,
    /// Seconds to wait for Fallout4.exe (or a tool's own process) to appear.
    pub wait_game: f64,
    pub dry_run: bool,
    pub mcp_port: Option<u16>,
    pub disable_mcp: bool,
    pub isolate_documents: Option<bool>,
    /// MO2 `modlist.txt` (or plain list) replacing the profile's mod order for this launch.
    pub mods: Option<PathBuf>,
    /// `plugins.txt` replacing the profile's plugin order and states for this launch.
    pub plugins: Option<PathBuf>,
    /// Extra folders layered above every mod for this launch, last = highest.
    pub add_mods: Vec<PathBuf>,
    pub enable: Vec<String>,
    pub disable: Vec<String>,
    /// Data-relative paths or globs (`*`, `?`, `**`) the game sees as absent for this launch.
    pub hide: Vec<String>,
    /// Skip unknown mod and plugin names and unmatched `hide` entries instead of refusing the launch.
    pub allow_missing: bool,
    /// Agent-chosen session name: every launch with it reuses one session folder, cleared first.
    pub session: Option<String>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            overrides: vec![],
            agent_defaults: false,
            ini_source: "auto".into(),
            accept_minimal_ini: false,
            wait_game: 0.0,
            dry_run: false,
            mcp_port: None,
            disable_mcp: false,
            isolate_documents: None,
            mods: None,
            plugins: None,
            add_mods: vec![],
            enable: vec![],
            disable: vec![],
            hide: vec![],
            allow_missing: false,
            session: None,
        }
    }
}

fn named_session(name: &str) -> Result<String> {
    if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return Err(Error::invalid("A session name is 1-64 letters, digits, '.', '_' or '-'."));
    }
    Ok(crate::encoding::digest(&json!(name), true, false)[..32].to_owned())
}

/// Empties a named session's folder for its next launch; refuses while its game still runs.
fn clear_session(root: &Path, id: &str) -> Result<()> {
    let path = root.join("runtime").join("sessions").join(id);
    reject_links(&path)?;
    if !path.exists() {
        return Ok(());
    }
    if sessions::active_sessions(root)?.iter().any(|(live, _)| live.file_name() == path.file_name()) {
        return Err(Error::invalid(
            "This session is still running; stop it before launching it again. No process was started.",
        ));
    }
    std::fs::remove_dir_all(&path)?;
    Ok(())
}

/// The executable named by id or title; `f4se` also means the loader beside the game.
fn executable(library: &crate::library_runtime::Library, instance: &str, game_root: &str, wanted: &str) -> Result<Executable> {
    let folded = fold(wanted);
    let game = resolve(Path::new(game_root)).unwrap_or_else(|_| PathBuf::from(game_root));
    let (mut choices, mut matches, mut loaders) = (Vec::new(), Vec::new(), Vec::new());
    for item in library.executables(instance)? {
        choices.push(item.title.clone());
        if item.id == wanted || fold(&item.title) == folded {
            matches.push(item.clone());
        }
        let binary = PathBuf::from(&item.binary);
        if folded == "f4se"
            && fold(&binary.file_name().unwrap_or_default().to_string_lossy()) == "f4se_loader.exe"
            && resolve(binary.parent().unwrap_or(&binary)).is_ok_and(|parent| parent == game)
        {
            loaders.push(item);
        }
    }
    if matches.is_empty() {
        matches = loaders;
    }
    if matches.len() != 1 {
        return Err(Error::invalid(format!(
            "No executable uniquely matches {}. Choose one of: {}",
            py_repr(wanted),
            choices.join(", ")
        )));
    }
    Ok(matches.remove(0))
}

/// The launch's effective plugins.txt as `{name, enabled}` in load order.
fn plugin_order(plan: &runtime::RuntimePlan) -> Result<Value> {
    let text = plan.snapshots.iter().find(|(name, _, _)| fold(name) == "plugins.txt").map_or("", |s| s.1.as_str());
    let plugins = crate::plugin_state::lines(text, true)?;
    Ok(Value::Array(plugins.into_iter().map(|(name, enabled)| json!({"name": name, "enabled": enabled})).collect()))
}

/// Writes the session's `agent-mappings.json`; returns its path, the output folders and the
/// number of mapped files.
fn write_mappings(
    library: &crate::library_runtime::Library,
    plan: &runtime::RuntimePlan,
) -> Result<(PathBuf, Value, usize)> {
    let output_root = library
        .root()
        .join("runtime")
        .join("sessions")
        .join(session_name(&plan.session_id)?)
        .join("output");
    let (game, ini_target) = (PathBuf::from(&plan.game_root), PathBuf::from(&plan.ini_target));
    let text = |path: PathBuf| json!(path.to_string_lossy());
    let mut output = json!({
        "overwrite": text(output_root.join("overwrite")),
        "saves": text(output_root.join("saves")),
        "ini": text(output_root.join("ini")),
        "plugins": text(output_root.join("plugins")),
        "f4se_logs": text(output_root.join("f4se-logs")),
        "game_root": text(output_root.join("game-root")),
    });
    output["documents"] = text(if plan.isolate_documents { output_root.join("ini") } else { ini_target.clone() });
    if !plan.isolate_documents {
        output["saves"] = text(ini_target.join("Saves"));
        output["f4se_logs"] = text(ini_target.join("F4SE"));
    }
    let mut mounts = serde_json::Map::new();
    for (target, key) in [
        (game.join("Data"), "overwrite"),
        (PathBuf::from(&plan.plugin_target), "plugins"),
        (ini_target.clone(), "ini"),
        (ini_target.join("F4SE"), "f4se_logs"),
        (ini_target.join(&plan.save_subpath), "saves"),
        (game, "game_root"),
    ] {
        if !plan.isolate_documents && ["ini", "saves", "f4se_logs"].contains(&key) {
            continue;
        }
        mounts.insert(target.to_string_lossy().into_owned(), output[key].clone());
    }
    let mut files = Vec::new();
    for (list, prefix) in [(&plan.files, "Data/"), (&plan.root_files, "")] {
        for (name, source, _) in list {
            files.push(json!({"path": format!("{prefix}{name}"), "source": source}));
        }
    }
    let path = output_root.join("agent-mappings.json");
    reject_links(&path)?;
    std::fs::create_dir_all(&output_root)?;
    let temporary = path.with_file_name("agent-mappings.json.new");
    reject_links(&temporary)?;
    std::fs::write(&temporary, json!({"files": files, "mounts": mounts}).to_string())?;
    std::fs::rename(&temporary, &path)?;
    Ok((path, output, files.len()))
}

#[cfg(windows)]
mod win {
    use crate::error::{Error, Result};
    use crate::process_identity::{ProcessIdentity, from_raw_handle};
    use serde_json::Value;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, TerminateProcess};

    const QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub const TERMINATE_AND_SYNCHRONIZE: u32 = 0x0001 | 0x0010_0000;

    pub struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle came from OpenProcess and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    impl Handle {
        /// Full image path of the process, if Windows reports one.
        pub fn image(&self) -> Option<String> {
            let mut buffer = vec![0u16; 32768];
            let mut size = buffer.len() as u32;
            // SAFETY: `buffer` holds `size` UTF-16 units and the handle is live.
            let ok = unsafe { QueryFullProcessImageNameW(self.0, 0, buffer.as_mut_ptr(), &mut size) };
            (ok != 0).then(|| String::from_utf16_lossy(&buffer[..size as usize]))
        }

        pub fn terminate(&self) -> Result<()> {
            // SAFETY: the handle was opened with PROCESS_TERMINATE.
            if unsafe { TerminateProcess(self.0, 1) } == 0 {
                // SAFETY: reads the calling thread's last error.
                let code = unsafe { GetLastError() };
                return Err(Error::invalid(format!("Windows refused to stop the session helper ({code}).")));
            }
            Ok(())
        }
    }

    /// A handle to the process whose creation identity is still exactly `expected`.
    pub fn open_verified(expected: &Value, access: u32) -> Result<Option<Handle>> {
        let Some(identity) = ProcessIdentity::parse(expected) else { return Ok(None) };
        // SAFETY: plain Win32 call; a null result means the process is gone or inaccessible.
        let raw = unsafe { OpenProcess(access | QUERY_LIMITED_INFORMATION, 0, identity.pid) };
        if raw.is_null() {
            return Ok(None);
        }
        let handle = Handle(raw);
        match from_raw_handle(identity.pid, raw) {
            Ok(found) if found == identity => Ok(Some(handle)),
            Ok(_) | Err(Error::Invalid(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Image path and liveness of the session's main process and its children.
#[cfg(windows)]
pub(crate) fn processes(status: &Value) -> Result<Value> {
    let mut pairs = vec![(status["pid"].clone(), status["process_identity"].clone())];
    if let (Some(children), Some(identities)) =
        (status["children"].as_array(), status["child_identities"].as_array())
    {
        pairs.extend(children.iter().cloned().zip(identities.iter().cloned()));
    }
    let (mut result, mut seen) = (Vec::new(), std::collections::HashSet::new());
    for (pid, expected) in pairs {
        if pid.is_null() || !seen.insert(pid.to_string()) {
            continue;
        }
        let image = win::open_verified(&expected, 0)?.and_then(|handle| handle.image());
        let state = match crate::process_identity::ProcessIdentity::parse(&expected) {
            Some(identity) => crate::process_identity::process_state(&identity)?.as_str(),
            None => ProcessState::Unverified.as_str(),
        };
        result.push(json!({"pid": pid, "image": image, "state": state}));
    }
    Ok(Value::Array(result))
}

#[cfg(not(windows))]
pub(crate) fn processes(_: &Value) -> Result<Value> {
    Ok(json!([]))
}

pub fn game_pid(found: &Value) -> Value {
    image_pid(found, "fallout4.exe")
}

fn image_pid(found: &Value, name: &str) -> Value {
    found
        .as_array()
        .and_then(|items| {
            items.iter().find(|item| {
                item["state"] == "alive"
                    && item["image"].as_str().is_some_and(|image| {
                        fold(&PathBuf::from(image).file_name().unwrap_or_default().to_string_lossy())
                            == name
                    })
            })
        })
        .map_or(Value::Null, |item| item["pid"].clone())
}

impl Agent {
    pub fn processes(&self, status: &Value) -> Result<Value> {
        processes(status)
    }

    /// Reviews and starts `exe` for `profile_name`; `dry_run` stops after the mapping report.
    pub fn launch(&self, root: &Path, profile_name: &str, exe: &str, options: &LaunchOptions) -> Result<Value> {
        validate_mcp_options(options.mcp_port, options.disable_mcp)?;
        if let (Some(port), false) = (options.mcp_port, options.disable_mcp) {
            // The helper leases the port only after the game is staged; probing here fails the launch
            // before anything starts. The probe lease drops at once, so the helper can take it.
            let ports = std::env::temp_dir().join("modbox21-mcp-ports");
            if crate::lease::PortLease::acquire(&ports, Some(port)).is_err() {
                return Err(Error::invalid(format!(
                    "MCP port {port} is already in use on 127.0.0.1 (another game, manager launch, SSH tunnel or listener holds it); pick another --mcp-port or stop that process. No process was started."
                )));
            }
        }
        let library = self.library(root)?;
        let selected = profile(&library, profile_name)?;
        let id = selected.id.clone();
        let snapshot = library.profile_snapshot(&id, false)?;
        let game = snapshot.configuration["game"]["gamepath"].as_str().unwrap_or("").to_owned();
        let instance = selected.files["_modbox_instance_id"].as_str().unwrap_or("");
        let chosen = executable(&library, instance, &game, exe)?;
        let builder = self.builder.clone().unwrap_or_else(|| self.host.native_builder());
        let runner = self.build_runner.clone();
        let build_runner = runner.as_deref().map(|f| f as crate::native_builder::CommandRunner);
        let mut scope = Scope::plain(&library);
        if overrides::has_overrides(options) {
            let overwrite = library.root().join("runtime").join("profiles").join(&id).join("overwrite");
            scope.snapshot = Some(overrides::apply(snapshot, options, &overwrite)?);
        }
        let mod_order = overrides::mod_order(&scope.snapshot(&id, false)?);
        let op = self.op();
        let mut plan = prepare(
            &scope,
            &id,
            &chosen,
            &game,
            &PrepareOptions {
                user_targets: self.user_targets.clone(),
                isolate_documents: options.isolate_documents,
                builder: Some(&builder),
                build_runner,
                lenient_plugins: false,
            },
            &op,
        )?;
        plan.mcp_port = options.mcp_port;
        plan.disable_mcp = options.disable_mcp;
        // A dry run deletes its session folder, so it never takes over a named one.
        if let Some(name) = options.session.as_deref().filter(|_| !options.dry_run) {
            plan.session_id = named_session(name)?;
            clear_session(library.root(), &plan.session_id)?;
        }
        // The helper re-checks the stored profile (it never sees launch overrides), so the plan
        // must carry the stored profile's signature, not the overridden snapshot's.
        let stored = Scope::plain(&library);
        plan.profile_signature = runtime::profile_signature(&stored, &id)?;
        let mut specs = Vec::new();
        if options.agent_defaults {
            for spec in ini::AGENT_DEFAULTS {
                specs.push(ini::parse_override(spec)?);
            }
        }
        for spec in &options.overrides {
            specs.push(ini::parse_override(spec)?);
        }
        let settings = ini::apply_launch_settings(&library, &plan, &selected.files, &specs, &options.ini_source)?;
        let mut plan = settings.plan;
        overrides::hide(&mut plan, &options.hide, options.allow_missing)?;
        let (mappings, output, count) = write_mappings(&library, &plan)?;
        let mut result = json!({
            "library": display(library.root()),
            "profile": {"id": id, "name": selected.name},
            "executable": {"title": chosen.title, "argv": plan.launch.argv},
            "game_root": plan.game_root,
            "state": "planned",
            "mapped_files": count,
            "mappings": mappings.to_string_lossy(),
            "output": output,
            "mcp_disabled": options.disable_mcp,
            "minimal_ini": plan.minimal_ini,
            "compatibility": plan.compatibility,
            "ini_sources": settings.ini_sources,
            "overrides": to_value(&settings.overrides)?,
            "skipped_overrides": settings.skipped,
            "isolate_documents": plan.isolate_documents,
            "mods": mod_order,
            "plugins": plugin_order(&plan)?,
            "hidden": plan.hidden,
        });
        if options.dry_run {
            // The plan is reported inline; a dry run leaves no session folder behind.
            result["mappings"] = serde_json::from_slice(&std::fs::read(&mappings)?).map_err(|e| Error::invalid(e.to_string()))?;
            let session = mappings.parent().and_then(Path::parent).expect("mappings live in <session>/output");
            std::fs::remove_dir_all(session)?;
            return Ok(result);
        }
        let start_options = StartOptions {
            accept_minimal_ini: options.accept_minimal_ini,
            spawn: Some(&*self.helper_spawn),
            steam_running: self.steam_running.as_deref().map(|f| f as &dyn Fn() -> Result<bool>),
            builder: Some(&builder),
            ..StartOptions::default()
        };
        let started = runtime::start(&stored, &plan, &start_options, &op)?;
        let session = started.session;
        let mut status = started.status;
        let deadline = Instant::now() + Duration::from_secs_f64(options.wait_game.max(0.0));
        // A tool launch waits for the tool's own process, not for the game executable.
        let binary = Path::new(&plan.launch.executable.binary);
        let image = match crate::executables::binary_game(binary) {
            Some("starfield") => "starfield.exe".to_owned(),
            Some(_) => "fallout4.exe".to_owned(),
            None => fold(&binary.file_name().unwrap_or_default().to_string_lossy()),
        };
        let mut found = if options.wait_game != 0.0 { processes(&status)? } else { json!([]) };
        while Instant::now() < deadline && status["state"] == "running" && image_pid(&found, &image).is_null() {
            std::thread::sleep(Duration::from_millis(250));
            status = session_status(&session)?;
            found = processes(&status)?;
        }
        result["session"] = json!(session.file_name().unwrap_or_default().to_string_lossy());
        result["session_dir"] = json!(display(&session));
        result["session_name"] = json!(options.session);
        for key in ["state", "pid", "mcp_port", "mcp_endpoint"] {
            result[key] = status[key].clone();
        }
        result["children"] = status.get("children").cloned().unwrap_or(json!([]));
        result["helper_pid"] = status.get("helper_pid").cloned().unwrap_or(json!(started.process.id()));
        result["mcp_disabled"] = status.get("mcp_disabled").cloned().unwrap_or(json!(options.disable_mcp));
        result["game_pid"] = image_pid(&found, &image);
        result["processes"] = found;
        Ok(result)
    }

    /// One session's status (by identifier), or every live session of the library.
    pub fn status(&self, root: &Path, session: Option<&str>) -> Result<Value> {
        let root = std::path::absolute(root)?;
        if let Some(name) = session.filter(|s| !s.is_empty()) {
            let path = sessions::session_path(&root, name)?;
            let mut current = session_status(&path)?;
            let found = processes(&current)?;
            let liveness = crate::process_identity::session_liveness(&current).as_str();
            let record = current
                .as_object_mut()
                .ok_or_else(|| Error::invalid("Invalid session status."))?;
            record.insert("session".into(), json!(path.file_name().unwrap_or_default().to_string_lossy()));
            record.insert("liveness".into(), json!(liveness));
            record.insert("game_pid".into(), game_pid(&found));
            record.insert("processes".into(), found);
            return Ok(current);
        }
        let mut live = Vec::new();
        for (path, current) in sessions::active_sessions(&root)? {
            let found = processes(&current)?;
            let mut record = json!({
                "session": path.file_name().unwrap_or_default().to_string_lossy(),
                "session_dir": display(&path),
                "processes": found,
                "game_pid": game_pid(&found),
                "children": current.get("children").cloned().unwrap_or(json!([])),
                "mcp_disabled": current.get("mcp_disabled").cloned().unwrap_or(json!(false)),
            });
            for key in ["state", "helper_pid", "pid", "profile_id", "mcp_port", "mcp_endpoint", "output_root"] {
                record[key] = current[key].clone();
            }
            live.push(record);
        }
        Ok(json!({"library": display(&root), "sessions": live}))
    }

    /// Stops the session that owns `pid` by terminating its verified helper; the helper's job
    /// ends the game with it. A PID no live session of this library owns is refused.
    #[cfg(windows)]
    pub fn stop(&self, root: &Path, pid: u32, timeout: f64) -> Result<Value> {
        let root = std::path::absolute(root)?;
        for (path, current) in sessions::active_sessions(&root)? {
            let owns = current["helper_pid"] == pid
                || current["pid"] == pid
                || current["children"].as_array().is_some_and(|children| children.contains(&json!(pid)));
            if !owns {
                continue;
            }
            let handle = win::open_verified(&current["helper_identity"], win::TERMINATE_AND_SYNCHRONIZE)?
                .ok_or_else(|| {
                    Error::invalid(
                        "The session's helper creation identity cannot be verified; nothing was terminated.",
                    )
                })?;
            handle.terminate()?;
            drop(handle);
            let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
            let mut liveness = crate::process_identity::session_liveness(&current);
            while liveness != ProcessState::Exited && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
                liveness = crate::process_identity::session_liveness(&current);
            }
            // The killed helper never wrote its last report: listing the sessions again records
            // this one's end now, before Windows can hand its PIDs to another process.
            let _ = sessions::active_sessions(&root);
            return Ok(json!({
                "stopped": true,
                "session": path.file_name().unwrap_or_default().to_string_lossy(),
                "helper_pid": current["helper_pid"],
                "liveness": liveness.as_str(),
            }));
        }
        Err(Error::invalid(format!(
            "No live session of this library owns PID {pid}; nothing was terminated."
        )))
    }

    #[cfg(not(windows))]
    pub fn stop(&self, _: &Path, _: u32, _: f64) -> Result<Value> {
        Err(Error::invalid("Stopping a runtime session requires Windows."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_name_always_maps_to_the_same_cleared_folder() {
        let id = named_session("tales-ui").unwrap();
        assert_eq!(id, named_session("tales-ui").unwrap());
        assert_ne!(id, named_session("tales-hud").unwrap());
        assert!(crate::keys::transaction_key(&id).is_ok());
        for bad in ["", "../x", "a b", &"x".repeat(65)] {
            assert!(named_session(bad).is_err(), "{bad:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("runtime/sessions").join(&id);
        std::fs::create_dir_all(session.join("output/ini")).unwrap();
        std::fs::write(session.join("status.json"), r#"{"state":"completed"}"#).unwrap();
        clear_session(dir.path(), &id).unwrap();
        assert!(!session.exists());
        clear_session(dir.path(), &id).unwrap();
    }
}
