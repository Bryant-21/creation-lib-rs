//! Bounded x64 FO4 launch: the reviewed `RuntimePlan`, its signatures, and starting the
//! isolated filespace helper process that owns the game.

use crate::encoding;
use crate::error::{Error, Result};
use crate::executables::LaunchPlan;
use crate::fs::reject_links;
use crate::ini::{Ini, IniOptions};
use crate::keys::transaction_key;
use crate::lease::PortLease;
use crate::library::{ModRow, Profile};
use crate::native_builder::Builder;
use crate::op::Op;
use crate::pe_metadata::pe_machine;
use crate::plugin_inventory::Scope;
use crate::process_identity::ProcessIdentity;
use crate::profile_state::read_text;
use crate::sessions;
use crate::text::fold;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Command-line flag every host binary dispatches on before doing anything else.
pub const HELPER_FLAG: &str = "--modbox21-runtime-helper";
/// The helper's stderr, kept in its session folder so a failed launch can report why.
const HELPER_STDERR: &str = "helper.stderr";
pub const PROJECT_RUNTIME: &str = "modbox-vfs-fo4-x64";

/// `(st_dev, file index, size, mtime ns)` as recorded by `fs::fingerprint`.
pub type Signature = (u64, u64, u64, i64);
/// `(name, source, fingerprint)` of one mapped file.
pub type MappedFile = (String, String, Signature);
/// `(file name, rendered text, "plugins" | "ini")`
pub type Snapshot = (String, String, String);

fn default_runtime() -> String {
    PROJECT_RUNTIME.into()
}

/// Everything the helper needs to start one session. Serialized as `request.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimePlan {
    pub launch: LaunchPlan,
    pub library_root: String,
    pub profile_signature: String,
    pub game_root: String,
    pub bundle_root: String,
    pub files: Vec<MappedFile>,
    pub snapshots: Vec<Snapshot>,
    pub plugin_target: String,
    pub ini_target: String,
    pub save_subpath: String,
    #[serde(default)]
    pub minimal_ini: Vec<String>,
    #[serde(default)]
    pub target_signatures: Vec<(String, Signature)>,
    #[serde(default = "default_runtime")]
    pub runtime: String,
    #[serde(default)]
    pub metadata_root: String,
    #[serde(default)]
    pub target_id: String,
    #[serde(default)]
    pub root_files: Vec<MappedFile>,
    #[serde(default)]
    pub compatibility: Vec<String>,
    #[serde(default)]
    pub experimental: bool,
    #[serde(default)]
    pub save_root: String,
    #[serde(default)]
    pub protected_roots: Vec<String>,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub mcp_port: Option<u16>,
    #[serde(default)]
    pub disable_mcp: bool,
    #[serde(default)]
    pub isolate_documents: bool,
    /// The game reads and writes the real Documents INIs; INI snapshots are not mapped over them.
    #[serde(default)]
    pub main_inis: bool,
    /// Data-relative files the launch shows as absent (`--hide`); never also in `files`.
    #[serde(default)]
    pub hidden: Vec<String>,
}

impl RuntimePlan {
    pub fn record(&self) -> Value {
        serde_json::to_value(self).expect("runtime plan serializes")
    }
}

/// Digest of the profile's INI/plugin files and its ordered, enabled payload rows.
pub fn captured_signature(profile: &Profile, rows: &[ModRow]) -> String {
    let content: Vec<Value> = rows
        .iter()
        .map(|row| json!([row.id, row.source, row.priority, row.enabled, row.kind]))
        .collect();
    encoding::digest(&json!([profile.files, content]), true, true)
}

pub fn profile_signature(scope: &Scope<'_>, profile_id: &str) -> Result<String> {
    let snapshot = scope.snapshot(profile_id, false)?;
    Ok(captured_signature(&snapshot.profile, &snapshot.rows))
}

/// `(plugin target, ini target)`: the game's local-appdata plugin folder and My Games folder.
pub fn user_targets(game: &str) -> Result<(PathBuf, PathBuf)> {
    use crate::runtime_windows::runtime_known_folder;
    let local = runtime_known_folder("F1B32785-6FBA-4FCF-9D55-7B8E7F157091")?;
    let documents = runtime_known_folder("FDD39AD0-238F-46AF-ADB4-6C85480369C7")?;
    let folder = if game == "starfield" { "Starfield" } else { "Fallout4" };
    Ok((
        PathBuf::from(local).join(folder),
        PathBuf::from(documents).join("My Games").join(folder),
    ))
}

/// Rejects an effective `f4se.ini` that is ambiguous or selects another game executable.
/// `files` are the mapped `(name, source)` pairs; the profile's overwrite copy wins.
pub fn validate_f4se_configuration(
    game_root: &Path,
    library_root: &Path,
    profile_id: &str,
    files: &[(String, PathBuf)],
) -> Result<Option<PathBuf>> {
    let overwrite = library_root
        .join("runtime")
        .join("profiles")
        .join(profile_id)
        .join("overwrite")
        .join("F4SE")
        .join("f4se.ini");
    reject_links(&overwrite)?;
    let mut configured = game_root.join("Data").join("F4SE").join("f4se.ini");
    if let Some((_, source)) = files.iter().find(|(name, _)| fold(name) == "f4se/f4se.ini") {
        configured = source.clone();
    }
    if overwrite.is_file() {
        configured = overwrite;
    }
    reject_links(&configured)?;
    if !configured.is_file() {
        return Ok(None);
    }
    let text = read_text(&configured, 8 * 1024 * 1024)?;
    let ini = Ini::parse(&text, IniOptions::read_string(true, false)).map_err(|_| {
        Error::invalid("Ambiguous or invalid effective F4SE INI; correct it before launching.")
    })?;
    let loaders: Vec<&str> = ini.sections().filter(|s| fold(s) == "loader").collect();
    if loaders.len() > 1 {
        return Err(Error::invalid(
            "Ambiguous Loader sections in the effective F4SE INI.",
        ));
    }
    if let Some(section) = loaders.first() {
        let name = ini.get(section, "RuntimeName").unwrap_or_default();
        let name = name.trim().trim_matches('"');
        if !name.is_empty() && fold(name) != "fallout4.exe" {
            return Err(Error::invalid(
                "Effective F4SE RuntimeName selects another executable; this adapter supports the reviewed game-root Fallout4.exe only.",
            ));
        }
    }
    Ok(Some(configured))
}

/// `status.json` of a session; `{"state": "starting"}` until the helper writes one.
pub fn session_status(session: &Path) -> Result<Value> {
    let path = session.join("status.json");
    reject_links(&path)?;
    if !path.is_file() {
        return Ok(json!({"state": "starting"}));
    }
    if std::fs::metadata(&path)?.len() > 65536 {
        return Err(Error::invalid("Runtime status exceeds its safety limit."));
    }
    encoding::parse_json(&std::fs::read_to_string(path)?)
}

/// Command line that makes `exe` run the helper for `request`: `<exe> FLAG <request>`.
pub fn helper_command(request: &Path, exe: &Path) -> Result<Vec<String>> {
    let exe = crate::executables::launch_local_path(
        &exe.to_string_lossy(),
        "Application runtime helper",
        false,
    )?;
    if pe_machine(&exe)? != 0x8664 {
        return Err(Error::invalid("Application runtime helper must be x64."));
    }
    Ok(vec![
        exe.to_string_lossy().into_owned(),
        HELPER_FLAG.into(),
        request.to_string_lossy().into_owned(),
    ])
}

/// The spawned helper, as far as `start` needs to supervise it.
pub trait HelperProcess {
    fn id(&self) -> u32;
    fn identity(&self) -> Result<ProcessIdentity>;
    fn exited(&mut self) -> Result<bool>;
    /// Kills only when the retained handle still matches `identity`.
    fn terminate_owned(&mut self, identity: &ProcessIdentity) -> Result<()>;
    fn wait(&mut self, timeout: Duration) -> Result<()>;
}

/// Starts `argv` detached from the manager's console, with `cwd` as its working directory.
pub type Spawn<'a> = &'a dyn Fn(&[String], &Path) -> std::io::Result<Box<dyn HelperProcess>>;

#[cfg(windows)]
pub fn spawn_helper(argv: &[String], cwd: &Path) -> std::io::Result<Box<dyn HelperProcess>> {
    spawn_isolated(argv, cwd, 0x0800_0000)
}

/// A helper started by `spawn_isolated`; owns its process handle.
#[cfg(windows)]
pub struct IsolatedProcess {
    handle: std::os::windows::io::OwnedHandle,
    pid: u32,
}

#[cfg(windows)]
impl IsolatedProcess {
    fn wait_ms(&self, milliseconds: u32) -> bool {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: the handle is owned and live; WAIT_OBJECT_0 is 0.
        unsafe { windows_sys::Win32::System::Threading::WaitForSingleObject(self.handle.as_raw_handle(), milliseconds) == 0 }
    }
}

#[cfg(windows)]
impl HelperProcess for IsolatedProcess {
    fn id(&self) -> u32 {
        self.pid
    }

    fn identity(&self) -> Result<ProcessIdentity> {
        crate::process_identity::from_handle(self.pid, &self.handle)
    }

    fn exited(&mut self) -> Result<bool> {
        Ok(self.wait_ms(0))
    }

    fn terminate_owned(&mut self, identity: &ProcessIdentity) -> Result<()> {
        use std::os::windows::io::AsRawHandle;
        if self.wait_ms(0) {
            return Ok(());
        }
        if self.identity()? != *identity {
            return Err(Error::invalid(
                "Cannot verify the spawned helper handle; termination refused. No numeric PID was terminated.",
            ));
        }
        // SAFETY: the handle is owned and refers to the verified helper.
        if unsafe { windows_sys::Win32::System::Threading::TerminateProcess(self.handle.as_raw_handle(), 1) } == 0
            && !self.wait_ms(0)
        {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn wait(&mut self, timeout: Duration) -> Result<()> {
        if self.wait_ms(timeout.as_millis().min(u32::MAX as u128 - 1) as u32) {
            Ok(())
        } else {
            Err(Error::invalid("The runtime helper did not exit in time."))
        }
    }
}

/// Starts the helper with stdin/stdout on NUL and stderr in `cwd/helper.stderr`, passing it
/// exactly those three handles. A plain `Command::spawn` inherits every inheritable handle,
/// including a caller's stdout pipe, which then stays open until the game exits.
#[cfg(windows)]
pub fn spawn_isolated(argv: &[String], cwd: &Path, flags: u32) -> std::io::Result<Box<dyn HelperProcess>> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        GetCurrentProcess, InitializeProcThreadAttributeList, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    };
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x20002;
    let wide = |text: &std::ffi::OsStr| text.encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let empty = std::fs::OpenOptions::new().read(true).write(true).open("NUL")?;
    let stderr = std::fs::File::create(cwd.join(HELPER_STDERR))?;
    let mut inherited = Vec::new();
    for source in [&empty, &empty, &stderr] {
        let mut duplicate: HANDLE = std::ptr::null_mut();
        // SAFETY: duplicating a live handle of this process into this process.
        unsafe {
            let owner = GetCurrentProcess();
            if DuplicateHandle(owner, source.as_raw_handle(), owner, &mut duplicate, 0, 1, DUPLICATE_SAME_ACCESS) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            inherited.push(OwnedHandle::from_raw_handle(duplicate));
        }
    }
    let handles: Vec<HANDLE> = inherited.iter().map(|h| h.as_raw_handle()).collect();
    let mut size = 0usize;
    // SAFETY: plain Win32 calls; the attribute storage and `handles` outlive CreateProcessW.
    unsafe {
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        let mut storage = vec![0u64; size.div_ceil(8)];
        let attributes = storage.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut info: PROCESS_INFORMATION = std::mem::zeroed();
        let created = UpdateProcThreadAttribute(
            attributes,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            handles.as_ptr().cast(),
            std::mem::size_of_val(handles.as_slice()),
            std::ptr::null_mut(),
            std::ptr::null(),
        ) != 0
            && {
                let mut startup: STARTUPINFOEXW = std::mem::zeroed();
                startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
                startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
                startup.StartupInfo.hStdInput = handles[0];
                startup.StartupInfo.hStdOutput = handles[1];
                startup.StartupInfo.hStdError = handles[2];
                startup.lpAttributeList = attributes;
                let application = wide(argv[0].as_ref());
                let mut command = wide(crate::read_process::command_line(argv).as_ref());
                let directory = wide(cwd.as_os_str());
                CreateProcessW(
                    application.as_ptr(),
                    command.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    1,
                    flags | EXTENDED_STARTUPINFO_PRESENT,
                    std::ptr::null(),
                    directory.as_ptr(),
                    &startup.StartupInfo,
                    &mut info,
                ) != 0
            };
        let error = std::io::Error::last_os_error();
        DeleteProcThreadAttributeList(attributes);
        if !created {
            return Err(error);
        }
        drop(OwnedHandle::from_raw_handle(info.hThread));
        Ok(Box::new(IsolatedProcess { handle: OwnedHandle::from_raw_handle(info.hProcess), pid: info.dwProcessId }))
    }
}

#[cfg(not(windows))]
pub fn spawn_helper(_: &[String], _: &Path) -> std::io::Result<Box<dyn HelperProcess>> {
    Err(std::io::Error::other(
        "Project filespace launch requires Windows.",
    ))
}

fn touch(path: &Path) -> Result<()> {
    reject_links(path)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    Ok(())
}

/// Writes the owner acknowledgement the helper waits for; returns the helper's identity.
pub fn authorize_helper(
    process: &dyn HelperProcess,
    session: &Path,
    profile_id: &str,
) -> Result<ProcessIdentity> {
    let identity = process.identity()?;
    let temporary = session.join("owner.tmp");
    let owner = session.join("owner.json");
    reject_links(&temporary)?;
    reject_links(&owner)?;
    std::fs::write(
        &temporary,
        json!({"helper_pid": process.id(), "helper_identity": identity, "profile_id": profile_id})
            .to_string(),
    )?;
    std::fs::rename(&temporary, &owner)?;
    Ok(identity)
}

pub fn validate_mcp_options(requested: Option<u16>, disabled: bool) -> Result<()> {
    if disabled && requested.is_some() {
        return Err(Error::invalid(
            "Cannot select an MCP port while MCP is disabled.",
        ));
    }
    if requested == Some(0) {
        return Err(Error::invalid("MCP port must be between 1 and 65535."));
    }
    Ok(())
}

/// A leased MCP port (or none, when disabled) and the environment that tells the game about it.
pub struct McpSession {
    lease: Option<PortLease>,
    pub disabled: bool,
}

impl McpSession {
    pub fn new(directory: &Path, requested: Option<u16>, disabled: bool) -> Result<Self> {
        validate_mcp_options(requested, disabled)?;
        Ok(Self {
            lease: if disabled {
                None
            } else {
                Some(PortLease::acquire(directory, requested)?)
            },
            disabled,
        })
    }

    pub fn port(&self) -> Option<u16> {
        self.lease.as_ref().map(|lease| lease.port)
    }

    pub fn endpoint(&self) -> Option<String> {
        self.port()
            .map(|port| format!("http://127.0.0.1:{port}/mcp"))
    }

    pub fn environment(&self) -> BTreeMap<String, String> {
        let mut values = BTreeMap::from([(
            "FUSIONMCP_DISABLED".to_string(),
            if self.disabled { "1" } else { "0" }.to_string(),
        )]);
        if let Some(port) = self.port() {
            values.insert("FUSIONMCP_PORT".into(), port.to_string());
        }
        values
    }
}

#[derive(Default)]
pub struct StartOptions<'a> {
    pub accept_minimal_ini: bool,
    pub accept_experimental: bool,
    /// `None` runs the current executable as the helper.
    pub spawn: Option<Spawn<'a>>,
    /// `None` asks Windows; Steam must be running so the game is not launched without it.
    pub steam_running: Option<&'a dyn Fn() -> Result<bool>>,
    /// Required: the project filespace validates its native payload first.
    pub builder: Option<&'a Builder>,
    /// The helper executable for `helper_command`; `None` is the current executable.
    pub helper_exe: Option<&'a Path>,
}

pub struct Started {
    pub session: PathBuf,
    pub process: Box<dyn HelperProcess>,
    pub status: Value,
}

const PREPARATION_LIMIT: Duration = Duration::from_secs(180);

/// Re-validates a reviewed plan and starts the helper that owns the game; returns once the
/// helper confirms a hooked process (`running`/`completed`).
pub fn start(
    scope: &Scope<'_>,
    plan: &RuntimePlan,
    options: &StartOptions<'_>,
    op: &Op,
) -> Result<Started> {
    validate_mcp_options(plan.mcp_port, plan.disable_mcp)?;
    if plan.experimental && !options.accept_experimental {
        return Err(Error::invalid(
            "Managed external F4SE staging is experimental. Acknowledge its unverified real-game launch route before starting.",
        ));
    }
    if plan.runtime != PROJECT_RUNTIME {
        return Err(Error::invalid(
            "This plan names an unsupported runtime backend; review the launch again.",
        ));
    }
    if !plan.minimal_ini.is_empty() && !options.accept_minimal_ini {
        return Err(Error::invalid(
            "Acknowledge minimal local settings for missing profile INIs before launch.",
        ));
    }
    op.check()?;
    let profile_id = plan.launch.profile_id.as_str();
    if plan.profile_signature != profile_signature(scope, profile_id)? {
        return Err(Error::invalid(
            "Profile changed after runtime review; review it again.",
        ));
    }
    let record = plan.record();
    crate::runtime_helper::validate_files(plan)?;
    options
        .builder
        .ok_or_else(|| Error::invalid("The project filespace builder is unavailable."))?
        .validate(Path::new(&plan.bundle_root), op)?;
    let game = crate::executables::game_binary(Path::new(&plan.launch.executable.binary));
    let steam = !game
        || match options.steam_running {
            Some(check) => check()?,
            None => sessions::steam_running()?,
        };
    if !steam {
        return Err(Error::invalid(
            "Start Steam and sign in before launching the game or its script extender. Steam bootstrap/restart outside this VFS is not supported; no process was started.",
        ));
    }
    let session_id = if plan.session_id.is_empty() {
        uuid::Uuid::new_v4().simple().to_string()
    } else {
        plan.session_id.clone()
    };
    transaction_key(&session_id)?;
    // Best effort: a session another manager still has open must not block this launch.
    if let Err(error) = sessions::prune_finished(Path::new(&plan.library_root), sessions::KEPT_SESSIONS) {
        tracing::warn!(target: "toolkit.mod_manager", "Could not prune old runtime sessions: {error}");
    }
    let session = Path::new(&plan.library_root)
        .join("runtime")
        .join("sessions")
        .join(session_id);
    reject_links(&session)?;
    std::fs::create_dir_all(&session)?;
    let request = session.join("request.json");
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&request)?;
        file.write_all(record.to_string().as_bytes())?;
    }
    op.check()?;
    let exe = match options.helper_exe {
        Some(exe) => exe.to_path_buf(),
        None => std::env::current_exe()?,
    };
    let argv = helper_command(&request, &exe)?;
    let spawn = options.spawn.unwrap_or(&spawn_helper);
    let mut child = spawn(&argv, &session).map_err(|error| {
        Error::invalid(format!(
            "Could not start the isolated filespace helper: {error}"
        ))
    })?;
    let mut helper_identity = None;
    let result = (|| -> Result<Value> {
        let identity = child.identity()?;
        helper_identity = Some(identity.clone());
        authorize_helper(child.as_ref(), &session, profile_id)?;
        let started = Instant::now();
        loop {
            let status = session_status(&session)?;
            let state = status["state"].as_str().unwrap_or("");
            match state {
                "running" | "completed" => {
                    if status.get("helper_identity") != Some(&json!(identity)) {
                        return Err(Error::invalid(
                            "Runtime acknowledgement does not match the spawned helper's creation identity.",
                        ));
                    }
                    return Ok(status);
                }
                "cancelled" => {
                    return Err(Error::Cancelled(
                        status["error"]
                            .as_str()
                            .unwrap_or("Launch cancelled before process creation.")
                            .into(),
                    ));
                }
                "failed" | "supervision-failed" => {
                    return Err(Error::invalid(
                        status["error"]
                            .as_str()
                            .unwrap_or("Native runtime failed before launch."),
                    ));
                }
                _ => {}
            }
            if child.exited()? {
                let detail = std::fs::read_to_string(session.join(HELPER_STDERR)).unwrap_or_default();
                let detail = detail.trim();
                return Err(Error::invalid(format!(
                    "Filespace helper exited without confirming a hooked process. No direct-launch fallback was attempted.{}",
                    if detail.is_empty() { String::new() } else { format!(" Helper said: {detail}") }
                )));
            }
            if started.elapsed() >= PREPARATION_LIMIT {
                return Err(Error::invalid(
                    "Native runtime preparation exceeded 180 seconds; the helper was stopped. Review the session before retrying.",
                ));
            }
            if op.cancel.is_cancelled() {
                touch(&session.join("cancel"))?;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })();
    match result {
        Ok(status) => Ok(Started {
            session,
            process: child,
            status,
        }),
        Err(error) => {
            let marked = touch(&session.join("cancel"));
            if !child.exited()?
                && let Some(identity) = helper_identity
            {
                child.terminate_owned(&identity)?;
            }
            child.wait(Duration::from_secs(10))?;
            marked?;
            Err(error)
        }
    }
}
