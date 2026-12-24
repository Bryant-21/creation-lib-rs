//! Supervised launch of a runtime process inside the project filespace (MBVFS).
//!
//! The process is created suspended inside a kill-on-close job, its identity is handed to
//! `before_resume` for persistence, the filespace is injected, and only then is it resumed.

use crate::error::{Error, Result};
use crate::fs::{LinkCheck, in_parallel, reject_link_at, reject_links};
use crate::process_identity::{ProcessIdentity, from_raw_handle};
use crate::read_process::command_line;
use crate::text::fold;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, IsProcessInJob, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    QueryInformationJobObject, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, OpenProcess, PROCESS_INFORMATION, ResumeThread,
    STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute, WaitForSingleObject,
};

const SUPERVISION_LIMIT: usize = 4096;
const CONFIG_LIMIT: usize = 100 * 1024 * 1024;
const CREATE_SUSPENDED: u32 = 4;
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x80000;
const CREATE_UNICODE_ENVIRONMENT: u32 = 0x400;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const PROC_THREAD_ATTRIBUTE_JOB_LIST: usize = 0x2000D;
const JOB_KILL_ON_CLOSE: u32 = 0x2000;
const JOB_EXTENDED_LIMITS: i32 = 9;
const JOB_PROCESS_ID_LIST: i32 = 3;
const QUERY_LIMITED_AND_SYNCHRONIZE: u32 = 0x1000 | 0x100000;
const ERROR_INVALID_PARAMETER: u32 = 87;
const WAIT_FAILED: u32 = 0xFFFF_FFFF;
const WAIT_TIMEOUT: u32 = 258;
/// LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
const LOAD_FLAGS: u32 = 0x100 | 0x800;

type CreateProcessFn = unsafe extern "system" fn(
    *const u16,
    *mut u16,
    *const SECURITY_ATTRIBUTES,
    *const SECURITY_ATTRIBUTES,
    i32,
    u32,
    *const c_void,
    *const u16,
    *const STARTUPINFOW,
    *mut PROCESS_INFORMATION,
) -> i32;

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

/// Everything `CreateProcessW` needs, already encoded.
pub struct CreateArgs {
    application: Vec<u16>,
    command: Vec<u16>,
    flags: u32,
    environment: Option<Vec<u16>>,
    cwd: Vec<u16>,
    startup: STARTUPINFOEXW,
    info: PROCESS_INFORMATION,
}

impl CreateArgs {
    fn call(&mut self, function: CreateProcessFn) -> bool {
        let environment = self
            .environment
            .as_ref()
            .map_or(std::ptr::null(), |block| block.as_ptr().cast());
        // SAFETY: every pointer refers to a buffer owned by `self` that outlives the call;
        // `startup` starts with a STARTUPINFOW whose `cb` covers the extended structure.
        unsafe {
            function(
                self.application.as_ptr(),
                self.command.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                self.flags,
                environment,
                self.cwd.as_ptr(),
                std::ptr::from_ref(&self.startup).cast(),
                &mut self.info,
            ) != 0
        }
    }

    /// Plain kernel32 creation; also what tests use to supervise disposable children.
    pub fn create_process_w(&mut self) -> bool {
        self.call(CreateProcessW)
    }

    pub fn flags(&self) -> u32 {
        self.flags
    }
}

/// The DLL-backed half of a filespace; `Vfs` owns everything else.
pub trait Native: Send {
    fn create_process(&self, args: &mut CreateArgs) -> bool;
    fn inject(&self, _process: HANDLE, _config: &Path) -> bool {
        true
    }
}

fn load(path: &Path) -> std::result::Result<libloading::os::windows::Library, libloading::Error> {
    // SAFETY: loading a DLL runs its initializers; callers load only the validated project filespace.
    unsafe { libloading::os::windows::Library::load_with_flags(path, LOAD_FLAGS) }
}

fn symbol<T: Copy>(library: &libloading::os::windows::Library, name: &str) -> Result<T> {
    // SAFETY: `T` is the exported function's exact signature at every call site below.
    unsafe { library.get::<T>(format!("{name}\0").as_bytes()) }
        .map(|symbol| *symbol)
        .map_err(|_| Error::invalid(format!("The project filespace lacks the required export {name}.")))
}

struct ProjectNative {
    _library: libloading::os::windows::Library,
    inject: unsafe extern "system" fn(HANDLE, *const u16) -> u32,
}

impl ProjectNative {
    fn load(dll: &Path) -> Result<Self> {
        let library = load(dll).map_err(|error| Error::Io(std::io::Error::other(error)))?;
        let version: unsafe extern "system" fn() -> u32 = symbol(&library, "MBVFS_Version")?;
        // SAFETY: MBVFS_Version takes no arguments.
        if unsafe { version() } != 1 {
            return Err(Error::invalid("Unsupported project virtual filespace ABI."));
        }
        Ok(Self {
            inject: symbol(&library, "MBVFS_Inject")?,
            _library: library,
        })
    }
}

impl Native for ProjectNative {
    fn create_process(&self, args: &mut CreateArgs) -> bool {
        args.create_process_w()
    }

    fn inject(&self, process: HANDLE, config: &Path) -> bool {
        let config = wide(config.as_os_str());
        // SAFETY: `process` is a live suspended-process handle and `config` is NUL-terminated.
        unsafe { (self.inject)(process, config.as_ptr()) != 0 }
    }
}

pub type BeforeResume<'a> = &'a dyn Fn(u32, Option<&ProcessIdentity>) -> Result<()>;

pub struct Vfs {
    native: Box<dyn Native>,
    identity_unverified: bool,
    job: usize,
    process: Option<(usize, u32)>,
    observed: Vec<(u32, String, usize)>,
    session: String,
    files: Mappings,
    mounts: Mappings,
    links: LinkCheck,
    protected: BTreeSet<String>,
    owner: Option<PathBuf>,
    config: Option<PathBuf>,
}

/// `(target, source)` in insertion order; setting a target again replaces its source in place.
#[derive(Default)]
struct Mappings {
    items: Vec<(String, String)>,
    index: HashMap<String, usize>,
}

impl Mappings {
    fn set(&mut self, target: String, source: String) {
        match self.index.get(&target) {
            Some(&at) => self.items[at].1 = source,
            None => {
                self.index.insert(target.clone(), self.items.len());
                self.items.push((target, source));
            }
        }
    }
}

fn inside(path: &Path, root: &Path) -> bool {
    let key = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| fold(&c.as_os_str().to_string_lossy()))
            .collect()
    };
    key(path).starts_with(&key(root))
}

fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(std::path::absolute(path)?)
}

fn lossy(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn identity(pid: u32, handle: usize) -> Result<ProcessIdentity> {
    from_raw_handle(pid, handle as HANDLE)
}

/// Environment strings of this process with `overrides` applied; keys are upper-cased so
/// overrides replace inherited names regardless of case.
fn environment_block(overrides: Option<&BTreeMap<String, String>>) -> Vec<u16> {
    let mut values: BTreeMap<String, String> = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().to_uppercase(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    for (key, value) in overrides.into_iter().flatten() {
        values.insert(key.to_uppercase(), value.clone());
    }
    let text = values
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\0")
        + "\0\0";
    text.encode_utf16().collect()
}

struct AttributeList(Vec<usize>);

impl AttributeList {
    fn new() -> Result<Self> {
        let mut size = 0usize;
        // SAFETY: the sizing call is documented to fail with ERROR_INSUFFICIENT_BUFFER.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        let mut buffer = vec![0usize; size.div_ceil(8).max(1)];
        // SAFETY: `buffer` is at least `size` bytes and pointer-aligned.
        if unsafe { InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), 1, 0, &mut size) }
            == 0
        {
            return Err(Error::invalid(
                "Windows could not initialize filespace process attributes.",
            ));
        }
        Ok(Self(buffer))
    }

    fn pointer(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: initialized in `new`, deleted once.
        unsafe { DeleteProcThreadAttributeList(self.pointer()) };
    }
}

impl Vfs {
    /// Project filespace: loads `modbox_vfs.dll` from `native_root`.
    pub fn project(native_root: &Path, session: &str) -> Result<Self> {
        if !(cfg!(windows) && usize::BITS == 64) {
            return Err(Error::invalid("Project virtual filespace requires x64 Windows."));
        }
        let path = absolute(native_root)?.join("modbox_vfs.dll");
        reject_links(&path)?;
        let native = ProjectNative::load(&path)?;
        let session = session.strip_prefix("b21_").unwrap_or(session);
        Ok(Self::with_native(Box::new(native), session))
    }

    /// Supervision around any `Native`; tests supply one backed by plain `CreateProcessW`.
    pub fn with_native(native: Box<dyn Native>, session: &str) -> Self {
        Self {
            native,
            identity_unverified: false,
            job: 0,
            process: None,
            observed: Vec::new(),
            session: session.to_owned(),
            files: Mappings::default(),
            mounts: Mappings::default(),
            links: LinkCheck::default(),
            protected: BTreeSet::new(),
            owner: None,
            config: None,
        }
    }

    pub fn identity_unverified(&self) -> bool {
        self.identity_unverified
    }

    pub fn configure(&mut self, owner: &Path, config: &Path, protected: &[PathBuf]) -> Result<()> {
        let (owner, config) = (absolute(owner)?, absolute(config)?);
        reject_links(&owner)?;
        reject_links(&config)?;
        self.owner = Some(owner.clone());
        self.config = Some(config.clone());
        if !inside(&config, &owner) {
            return Err(Error::invalid(
                "Filespace configuration must be manager-owned.",
            ));
        }
        for path in protected.iter().filter(|p| !p.as_os_str().is_empty()) {
            self.protected.insert(lossy(&absolute(path)?));
        }
        Ok(())
    }

    pub fn link_file(&mut self, source: &Path, target: &Path) -> Result<()> {
        let (source, target) = (absolute(source)?, absolute(target)?);
        // `write_config` checks the files themselves, all at once.
        for folder in [source.parent(), target.parent()].into_iter().flatten() {
            self.links.reject_folder(folder)?;
        }
        self.files.set(lossy(&target), lossy(&source));
        let owned_runtime = self
            .owner
            .as_ref()
            .is_some_and(|owner| inside(&source, &owner.join("runtime")));
        if !owned_runtime && let Some(parent) = source.parent() {
            self.protected.insert(lossy(parent));
        }
        Ok(())
    }

    pub fn link_directory(&mut self, source: &Path, target: &Path, create: bool) -> Result<()> {
        if !create {
            return Err(Error::invalid(
                "Filespace directory mounts currently require owned output.",
            ));
        }
        let (source, target) = (absolute(source)?, absolute(target)?);
        reject_links(&source)?;
        reject_links(&target)?;
        if !self.owner.as_ref().is_some_and(|owner| inside(&source, owner)) {
            return Err(Error::invalid(
                "Virtual output must reside inside the manager owner.",
            ));
        }
        self.mounts.set(lossy(&target), lossy(&source));
        Ok(())
    }

    fn write_config(&self) -> Result<()> {
        let (Some(owner), Some(config)) = (&self.owner, &self.config) else {
            return Err(Error::invalid(
                "Configure filespace ownership before starting it.",
            ));
        };
        let valid = |s: &str| -> Result<()> {
            if s.contains(['\n', '\r', '\t', '\0']) {
                Err(Error::invalid(
                    "Filespace paths cannot contain control characters.",
                ))
            } else {
                Ok(())
            }
        };
        in_parallel(&self.files.items, |(target, source)| {
            reject_link_at(Path::new(target))?;
            reject_link_at(Path::new(source))
        })?;
        let mut lines = vec![
            "MBVFS1".to_owned(),
            format!("session\t{}", self.session),
            format!("owner\t{}", owner.display()),
        ];
        valid(&self.session)?;
        valid(&lossy(owner))?;
        for path in &self.protected {
            valid(path)?;
            lines.push(format!("protect\t{path}"));
        }
        for (items, prefix) in [(&self.files, "file"), (&self.mounts, "mount")] {
            for (target, source) in &items.items {
                valid(target)?;
                valid(source)?;
                lines.push(format!("{prefix}\t{target}\t{source}"));
            }
        }
        let text = lines.join("\n") + "\n";
        let content: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        if content.len() > CONFIG_LIMIT {
            return Err(Error::invalid("Filespace mapping exceeds its bound."));
        }
        reject_links(config)?;
        if let Some(parent) = config.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(config, content)?;
        Ok(())
    }

    /// Creates `argv` suspended in the job, calls `before_resume(pid, identity)`, injects the
    /// filespace and resumes it. `before_resume` receives its identity first.
    pub fn start(
        &mut self,
        argv: &[String],
        cwd: &Path,
        before_resume: Option<BeforeResume<'_>>,
        environment: Option<&BTreeMap<String, String>>,
    ) -> Result<u32> {
        let Some(program) = argv.first() else {
            return Err(Error::invalid("A runtime command line is required."));
        };
        if self.job != 0 {
            return Err(Error::invalid("This supervised session was already started."));
        }
        self.write_config()?;
        // SAFETY: unnamed job with default security.
        self.job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) } as usize;
        // SAFETY: plain-old-data structure.
        let mut limit: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limit.BasicLimitInformation.LimitFlags = JOB_KILL_ON_CLOSE;
        // SAFETY: `limit` is the structure the class describes.
        let limited = self.job != 0
            && unsafe {
                SetInformationJobObject(
                    self.job as HANDLE,
                    JOB_EXTENDED_LIMITS,
                    std::ptr::from_ref(&limit).cast(),
                    std::mem::size_of_val(&limit) as u32,
                )
            } != 0;
        if !limited {
            return Err(Error::invalid("Could not create the supervised filespace job."));
        }

        let mut attributes = AttributeList::new()?;
        let job_handle: HANDLE = self.job as HANDLE;
        // SAFETY: `job_handle` outlives the process creation below.
        if unsafe {
            UpdateProcThreadAttribute(
                attributes.pointer(),
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST,
                std::ptr::from_ref(&job_handle).cast(),
                std::mem::size_of::<HANDLE>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(Error::invalid(
                "Windows cannot attach the filespace job at creation.",
            ));
        }

        // SAFETY: both structures are plain data; zero is a valid initial state.
        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = attributes.pointer();
        let mut args = CreateArgs {
            application: wide(OsStr::new(program)),
            command: wide(OsStr::new(&command_line(argv))),
            flags: CREATE_SUSPENDED
                | EXTENDED_STARTUPINFO_PRESENT
                | CREATE_UNICODE_ENVIRONMENT
                | CREATE_NO_WINDOW,
            environment: Some(environment_block(environment)),
            cwd: wide(cwd.as_os_str()),
            startup,
            // SAFETY: plain data.
            info: unsafe { std::mem::zeroed() },
        };
        if !self.native.create_process(&mut args) {
            // SAFETY: read immediately, before any other API call can replace it.
            let code = unsafe { GetLastError() };
            return Err(Error::invalid(format!(
                "Filespace process creation failed (Windows {code})."
            )));
        }
        let (process, thread, pid) = (
            args.info.hProcess as usize,
            args.info.hThread,
            args.info.dwProcessId,
        );
        self.process = Some((process, pid));
        let resumed = self.resume(process, thread, pid, before_resume);
        // SAFETY: the thread handle is closed exactly once, whatever happened above.
        unsafe { CloseHandle(thread) };
        resumed.map(|()| pid)
    }

    fn resume(
        &mut self,
        process: usize,
        thread: HANDLE,
        pid: u32,
        before_resume: Option<BeforeResume<'_>>,
    ) -> Result<()> {
        let token = identity(pid, process)?;
        if let Some(callback) = before_resume {
            callback(pid, Some(&token))?;
        }
        let config = self.config.clone().unwrap_or_default();
        if !self.native.inject(process as HANDLE, &config) {
            // SAFETY: immediately after the failed injection.
            let code = unsafe { GetLastError() };
            return Err(Error::invalid(format!(
                "Project filespace injection/initialization failed (Windows {code}); no unhooked fallback."
            )));
        }
        // SAFETY: `thread` is the suspended primary thread.
        if unsafe { ResumeThread(thread) } == WAIT_FAILED {
            return Err(Error::invalid("Filespace process could not be resumed."));
        }
        Ok(())
    }

    pub fn running_processes(&mut self) -> Result<Vec<ProcessIdentity>> {
        let result = self.running();
        if matches!(result, Err(Error::Invalid(_))) {
            self.identity_unverified = true;
        }
        result
    }

    fn running(&mut self) -> Result<Vec<ProcessIdentity>> {
        let mut pids = BTreeSet::new();
        let mut buffer = vec![0u64; 1 + SUPERVISION_LIMIT];
        let mut returned = 0u32;
        // SAFETY: the buffer is 8 + 4096 * 8 bytes, as the class requires.
        if unsafe {
            QueryInformationJobObject(
                self.job as HANDLE,
                JOB_PROCESS_ID_LIST,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(buffer.as_slice()) as u32,
                &mut returned,
            )
        } == 0
        {
            return Err(Error::invalid("Could not enumerate the filespace job."));
        }
        let (assigned, listed) = (buffer[0] as u32 as usize, (buffer[0] >> 32) as usize);
        if listed > SUPERVISION_LIMIT || assigned > listed {
            return Err(Error::invalid(
                "Filespace descendants exceed the supervision bound.",
            ));
        }
        pids.extend(buffer[1..=listed].iter().map(|&pid| pid as u32));

        let mut result = Vec::new();
        for pid in pids {
            // SAFETY: plain query; the handle is closed below unless retained.
            let handle = unsafe { OpenProcess(QUERY_LIMITED_AND_SYNCHRONIZE, 0, pid) };
            if handle.is_null() {
                // SAFETY: read straight after the failure.
                if unsafe { GetLastError() } == ERROR_INVALID_PARAMETER {
                    continue;
                }
                return Err(Error::invalid("Could not inspect an owned filespace process."));
            }
            let mut retained = false;
            let check = self.inspect(pid, handle, &mut result, &mut retained);
            if !retained {
                // SAFETY: opened above and not stored.
                unsafe { CloseHandle(handle) };
            }
            check?;
        }
        Ok(result)
    }

    fn inspect(
        &mut self,
        pid: u32,
        handle: HANDLE,
        result: &mut Vec<ProcessIdentity>,
        retained: &mut bool,
    ) -> Result<()> {
        // SAFETY: `handle` is open for SYNCHRONIZE.
        let state = unsafe { WaitForSingleObject(handle, 0) };
        if state == WAIT_FAILED {
            return Err(Error::invalid("Windows could not verify a runtime child process."));
        }
        if state != WAIT_TIMEOUT {
            return Ok(());
        }
        let mut member = 0i32;
        // SAFETY: both handles are valid.
        if unsafe { IsProcessInJob(handle, self.job as HANDLE, &mut member) } == 0 {
            return Err(Error::invalid(
                "Windows could not verify runtime child job ownership.",
            ));
        }
        if member != 0 {
            let token = identity(pid, handle as usize)?;
            let known = self
                .observed
                .iter()
                .any(|(p, created, _)| *p == pid && *created == token.created);
            if !known {
                if self.observed.len() >= SUPERVISION_LIMIT {
                    return Err(Error::invalid(
                        "Runtime process history exceeds the supervision bound.",
                    ));
                }
                self.observed.push((pid, token.created.clone(), handle as usize));
                *retained = true;
            }
            result.push(token);
        }
        Ok(())
    }

    /// First nonzero exit code among retained children, else the root process's code
    /// (259 while it still runs); `None` before anything started.
    pub fn exit_code(&self) -> Result<Option<u32>> {
        let mut code = 0u32;
        for (_, _, handle) in &self.observed {
            // SAFETY: retained handles stay open until `close`.
            if unsafe { GetExitCodeProcess(*handle as HANDLE, &mut code) } == 0 {
                return Err(Error::invalid(
                    "Could not read a retained runtime child exit code.",
                ));
            }
            if code != 0 {
                return Ok(Some(code));
            }
        }
        Ok(match self.process {
            // SAFETY: as above.
            Some((process, _)) if unsafe { GetExitCodeProcess(process as HANDLE, &mut code) } != 0 => {
                Some(code)
            }
            _ => None,
        })
    }

    /// Waits for the root process; `true` once it has exited.
    pub fn wait_for_root(&self, milliseconds: u32) -> Result<bool> {
        let Some((process, _)) = self.process else {
            return Err(Error::invalid("No process has been started."));
        };
        // SAFETY: the root handle stays open until `close`.
        match unsafe { WaitForSingleObject(process as HANDLE, milliseconds) } {
            WAIT_FAILED => Err(Error::invalid("Windows could not wait for the process.")),
            WAIT_TIMEOUT => Ok(false),
            _ => Ok(true),
        }
    }

    /// Closes every handle (the job kills whatever is left); idempotent.
    pub fn close(&mut self) {
        for (_, _, handle) in self.observed.drain(..) {
            // SAFETY: retained by `inspect`, closed once here.
            unsafe { CloseHandle(handle as HANDLE) };
        }
        if self.job != 0 {
            // SAFETY: the job handle created in `start`.
            unsafe { CloseHandle(self.job as HANDLE) };
            self.job = 0;
        }
        if let Some((process, _)) = self.process.take() {
            // SAFETY: the root process handle returned by creation.
            unsafe { CloseHandle(process as HANDLE) };
        }
    }
}

impl Drop for Vfs {
    fn drop(&mut self) {
        self.close();
    }
}
