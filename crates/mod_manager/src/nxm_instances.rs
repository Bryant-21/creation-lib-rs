//! Browser-link routing between running manager windows over per-instance named pipes.
//!
//! Each window publishes `nxm-instances/<id>.json` and listens on `\\.\pipe\ModBox21-Nexus-<id>`.
//! Messages are a little-endian `u32` length followed by JSON. Peers are checked by process
//! creation identity and account SID on both ends; receipts under `nxm-receipts/` make delivery
//! idempotent and hold no key, expiry or user id.

use crate::error::{Error, Result};
use crate::fs::reject_links;
use crate::nexus::{GAMES, NxmLink, parse_nxm};
use crate::pipe_peers::{pipe_peer, pipe_process};
use crate::process_identity::{
    ProcessIdentity, ProcessState, current_process_identity, process_state,
};
use crate::text::fold;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, PeekNamedPipe,
};

const MESSAGE_LIMIT: u32 = 16384;
const ERROR_PIPE_CONNECTED: i32 = 535;
const REPLY_WAIT: Duration = Duration::from_secs(2);
const SEND_WAIT: Duration = Duration::from_secs(3);
const REQUEST_QUEUE: usize = 100;
const RECEIPT_STATES: [&str; 3] = ["accepted", "delivered", "delivered_closed"];
const REPLY_STATES: [&str; 8] = [
    "accepted",
    "delivered",
    "delivered_closed",
    "stale",
    "full",
    "rejected",
    "unknown",
    "uncertain",
];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn pipe_address(instance_id: &str) -> String {
    format!(r"\\.\pipe\ModBox21-Nexus-{instance_id}")
}

/// Which library, profile and target a window would download into.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Context {
    pub library_id: String,
    pub library_root: String,
    pub profile_id: String,
    pub profile_name: String,
    pub target_id: String,
    pub target_name: String,
    pub target_root: String,
    pub game: String,
    pub ready: bool,
}

impl Context {
    /// Checks the wire/disk shape and the size bounds on a published context.
    pub fn validate(value: &Value) -> Result<Self> {
        let invalid = || Error::invalid("Browser destination context is invalid.");
        let labels = [
            "library_id",
            "library_root",
            "profile_id",
            "profile_name",
            "target_id",
            "target_name",
            "target_root",
            "game",
        ];
        let object = value
            .as_object()
            .filter(|v| v.len() == 9)
            .ok_or_else(invalid)?;
        let text = |key: &str| object.get(key).and_then(Value::as_str);
        if !object.get("ready").is_some_and(Value::is_boolean)
            || !labels.iter().all(|key| {
                text(key).is_some_and(|s| s.chars().count() <= 2048 && !s.chars().any(|c| c < ' '))
            })
        {
            return Err(invalid());
        }
        if value["ready"] == true
            && (text("library_id") == Some("")
                || text("profile_id") == Some("")
                || !GAMES.contains(&text("game").unwrap_or(""))
                || !Path::new(text("library_root").unwrap_or("")).is_absolute())
        {
            return Err(invalid());
        }
        let bound = |key: &str| {
            if matches!(key, "library_root" | "target_root") {
                2048
            } else {
                200
            }
        };
        if labels
            .iter()
            .any(|key| text(key).unwrap_or("").chars().count() > bound(key))
        {
            return Err(Error::invalid(
                "Browser destination labels exceed their safety bound.",
            ));
        }
        serde_json::from_value(value.clone()).map_err(|_| invalid())
    }
}

/// A live window that can take links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Destination {
    pub instance_id: String,
    pub address: String,
    pub process: ProcessIdentity,
    pub context: Context,
}

impl Destination {
    pub fn label(&self) -> String {
        let root = Path::new(&self.context.library_root);
        let name = root.file_name().unwrap_or_default().to_string_lossy();
        let target = if self.context.target_name.is_empty() {
            "No native target"
        } else {
            &self.context.target_name
        };
        format!("{name} / {} / {target}", self.context.profile_name)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub id: String,
    pub link: NxmLink,
    pub destination: Option<Destination>,
    pub uncertain: bool,
}

impl Request {
    pub fn new(id: &str, link: NxmLink) -> Self {
        Self {
            id: id.into(),
            link,
            destination: None,
            uncertain: false,
        }
    }

    fn identity(&self) -> (String, u64, u64) {
        identity(&self.link)
    }
}

fn identity(link: &NxmLink) -> (String, u64, u64) {
    (link.game.clone(), link.mod_id, link.file_id)
}

/// The answer to a delivery or status query. Receipt states carry every field; the others only
/// `state`. The receipt file on disk is the same shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<ProcessIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<(String, u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Context>,
}

impl Reply {
    pub fn state(state: &str) -> Self {
        Self {
            state: state.into(),
            id: None,
            instance_id: None,
            process: None,
            identity: None,
            context: None,
        }
    }
}

fn identifier(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|v| {
            v.len() == 32
                && v.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
        .ok_or_else(|| Error::invalid("Browser routing identity is invalid."))
}

fn read_json(path: &Path) -> Result<Value> {
    reject_links(path)?;
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MESSAGE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MESSAGE_LIMIT as usize {
        return Err(Error::invalid(
            "Browser routing record exceeds its safety bound.",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::invalid("Browser routing record is invalid."))
}

fn read_reply(path: &Path) -> Result<Reply> {
    serde_json::from_value(read_json(path)?)
        .map_err(|_| Error::invalid("Browser routing record is invalid."))
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    reject_links(path)?;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(value).expect("plain data serializes"))?;
        file.flush()?;
        drop(file);
        // std::fs::rename replaces an existing destination on Windows.
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    let _ = fs::remove_file(temporary);
    result
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    format: u32,
    instance_id: String,
    address: String,
    process: ProcessIdentity,
    context: Context,
}

impl Record {
    fn destination(&self) -> Destination {
        Destination {
            instance_id: self.instance_id.clone(),
            address: self.address.clone(),
            process: self.process.clone(),
            context: self.context.clone(),
        }
    }
}

/// Live windows for `game` (any when empty), sorted by label. Stale records of dead processes
/// are pruned; unreadable records are ignored.
pub fn discover(directory: &Path, game: &str) -> Result<Vec<Destination>> {
    let folder = directory.join("nxm-instances");
    reject_links(&folder)?;
    let mut found = Vec::new();
    let (mut count, mut live) = (0, 0);
    if folder.exists() {
        for entry in fs::read_dir(&folder)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name
                .strip_suffix(".json")
                .is_none_or(|s| identifier(&json!(s)).is_err())
            {
                continue;
            }
            count += 1;
            if count > 256 {
                return Err(Error::invalid(
                    "Browser discovery exceeds 256 app-owned records. Review stale routing metadata before continuing.",
                ));
            }
            if let Ok(Some(destination)) = candidate(&folder.join(&name), &name, game, &mut live) {
                found.push(destination);
            }
        }
    }
    if live > 64 {
        return Err(Error::invalid(
            "Browser discovery exceeds 64 live instances; no automatic destination is chosen.",
        ));
    }
    found.sort_by_cached_key(|d| (fold(&d.label()), d.instance_id.clone()));
    Ok(found)
}

fn candidate(path: &Path, name: &str, game: &str, live: &mut u32) -> Result<Option<Destination>> {
    let data = read_json(path)?;
    let keys = ["format", "instance_id", "address", "process", "context"];
    if !data
        .as_object()
        .is_some_and(|v| v.len() == 5 && keys.iter().all(|k| v.contains_key(*k)))
        || data["format"] != 1
    {
        return Ok(None);
    }
    let id = identifier(&data["instance_id"])?;
    let Some(process) = ProcessIdentity::parse(&data["process"]) else {
        return Ok(None);
    };
    if name != format!("{id}.json") || data["address"] != pipe_address(id) {
        return Ok(None);
    }
    match process_state(&process)? {
        ProcessState::Exited | ProcessState::Reused => {
            if read_json(path)? == data {
                fs::remove_file(path)?;
            }
            return Ok(None);
        }
        ProcessState::Alive => {}
        ProcessState::Unverified => return Ok(None),
    }
    if pipe_process(process.pid)? != process {
        return Ok(None);
    }
    *live += 1;
    if *live > 64 {
        return Ok(None);
    }
    let record: Record =
        serde_json::from_value(data).map_err(|_| Error::invalid("Invalid record."))?;
    Context::validate(&serde_json::to_value(&record.context).expect("plain data serializes"))?;
    let context = &record.context;
    if !context.ready || (!game.is_empty() && context.game != game) {
        return Ok(None);
    }
    let root = Path::new(&context.library_root);
    reject_links(root)?;
    Ok(root.is_dir().then(|| record.destination()))
}

fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain([0])
        .collect()
}

fn create_pipe(address: &str, first: bool) -> std::io::Result<File> {
    let flags = PIPE_ACCESS_DUPLEX
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    let name = wide(address);
    // SAFETY: `name` is NUL terminated; null security attributes select the default DACL.
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            flags,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            65536,
            65536,
            0,
            std::ptr::null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the handle was just created and is owned by the File from here on.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Server side of the pipe; always keeps the next instance ready so clients never see a gap.
struct Listener {
    address: String,
    next: Option<File>,
}

impl Listener {
    fn bind(address: &str) -> Result<Self> {
        Ok(Self {
            address: address.into(),
            next: Some(create_pipe(address, true)?),
        })
    }

    fn accept(&mut self) -> std::io::Result<File> {
        let current = match self.next.take() {
            Some(pipe) => pipe,
            None => create_pipe(&self.address, false)?,
        };
        self.next = create_pipe(&self.address, false).ok();
        // SAFETY: `current` is a live pipe handle and no OVERLAPPED is used.
        if unsafe { ConnectNamedPipe(current.as_raw_handle(), std::ptr::null_mut()) } == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_PIPE_CONNECTED) {
                return Err(error);
            }
        }
        Ok(current)
    }
}

fn available(pipe: &File) -> std::io::Result<u32> {
    let mut bytes = 0u32;
    // SAFETY: `pipe` is a live pipe handle and `bytes` a valid out pointer.
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut bytes,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(bytes)
}

fn wait_for(pipe: &File, bytes: u32, deadline: Instant) -> std::io::Result<()> {
    while available(pipe)? < bytes {
        if Instant::now() >= deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn read_frame(pipe: &mut File, timeout: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    wait_for(pipe, 4, deadline)?;
    let mut length = [0u8; 4];
    pipe.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length);
    if length > MESSAGE_LIMIT {
        return Err(Error::invalid(
            "Browser routing message exceeds its safety bound.",
        ));
    }
    wait_for(pipe, length, deadline)?;
    let mut message = vec![0u8; length as usize];
    pipe.read_exact(&mut message)?;
    Ok(message)
}

fn write_frame(pipe: &mut File, message: &[u8]) -> Result<()> {
    let mut frame = (message.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(message);
    pipe.write_all(&frame)?;
    Ok(())
}

struct Shared {
    directory: PathBuf,
    state_path: PathBuf,
    data: Mutex<Record>,
    requests: SyncSender<Request>,
    stop: AtomicBool,
}

impl Shared {
    fn destination(data: &Record) -> Destination {
        data.destination()
    }

    fn receipt(&self, id: &Value) -> Result<PathBuf> {
        let path = self
            .directory
            .join("nxm-receipts")
            .join(format!("{}.json", identifier(id)?));
        reject_links(&path)?;
        Ok(path)
    }

    fn dispatch(&self, data: Value) -> Result<Reply> {
        let Some(object) = data.as_object() else {
            return Ok(Reply::state("rejected"));
        };
        let id = identifier(&data["id"])?;
        let path = self.receipt(&data["id"])?;
        if data["command"] == "status" {
            return if path.exists() {
                read_reply(&path)
            } else {
                Ok(Reply::state("unknown"))
            };
        }
        if data["command"] != "deliver"
            || object.len() != 4
            || !object.contains_key("context")
            || !object.contains_key("url")
        {
            return Ok(Reply::state("rejected"));
        }
        let link = parse_nxm(data["url"].as_str().unwrap_or(""))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        link.check_expiry(now)?;
        let link_identity = identity(&link);
        if path.exists() {
            let mut previous = read_reply(&path)?;
            if previous.identity.as_ref() != Some(&link_identity) {
                return Ok(Reply::state("rejected"));
            }
            let process = previous
                .process
                .clone()
                .ok_or_else(|| Error::invalid("Browser routing record is invalid."))?;
            if matches!(
                process_state(&process)?,
                ProcessState::Exited | ProcessState::Reused
            ) {
                if previous.state == "accepted" {
                    if read_reply(&path)? == previous {
                        fs::remove_file(&path)?;
                    }
                } else {
                    previous.state = "delivered_closed".into();
                    return Ok(previous);
                }
            } else {
                return Ok(previous);
            }
        }
        let current = lock(&self.data);
        let context = Context::validate(&data["context"])?;
        if context != current.context || !context.ready || context.game != link.game {
            return Ok(Reply::state("stale"));
        }
        fs::create_dir_all(path.parent().expect("receipts live in a folder"))?;
        let value = Reply {
            state: "accepted".into(),
            id: Some(id.into()),
            instance_id: Some(current.instance_id.clone()),
            process: Some(current.process.clone()),
            identity: Some(link_identity),
            context: Some(context),
        };
        let mut file = match OpenOptions::new().create_new(true).write(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return read_reply(&path),
            Err(e) => return Err(e.into()),
        };
        file.write_all(&serde_json::to_vec(&value).expect("plain data serializes"))?;
        drop(file);
        let request = Request {
            id: id.into(),
            link,
            destination: Some(Self::destination(&current)),
            uncertain: false,
        };
        match self.requests.try_send(request) {
            Ok(()) => Ok(value),
            Err(TrySendError::Full(_)) => {
                fs::remove_file(&path)?;
                Ok(Reply::state("full"))
            }
            Err(TrySendError::Disconnected(_)) => Err(Error::invalid("Browser inbox is closed.")),
        }
    }

    fn serve(&self, listener: &mut Listener) {
        while !self.stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok(mut connection) => {
                    let _ = self.connection(&mut connection);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    fn connection(&self, connection: &mut File) -> Result<()> {
        pipe_peer(&*connection, false)?;
        let raw = read_frame(connection, REPLY_WAIT)?;
        if self.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let reply = serde_json::from_slice::<Value>(&raw)
            .map_err(|_| Error::invalid("Browser message is invalid."))
            .and_then(|value| self.dispatch(value))
            .unwrap_or_else(|_| Reply::state("rejected"));
        write_frame(
            connection,
            &serde_json::to_vec(&reply).expect("plain data serializes"),
        )
    }
}

/// This window's end of the routing: published state, pipe listener and the queue of accepted
/// links. Dropping it closes the listener and removes the state file.
pub struct Inbox {
    pub requests: Receiver<Request>,
    shared: Arc<Shared>,
    address: String,
    thread: Option<JoinHandle<()>>,
}

impl Inbox {
    pub fn new(directory: &Path, context: Option<Context>) -> Result<Self> {
        let context = match context {
            Some(context) => {
                Context::validate(&serde_json::to_value(&context).expect("plain data serializes"))?
            }
            None => Context::default(),
        };
        let folder = directory.join("nxm-instances");
        reject_links(&folder)?;
        fs::create_dir_all(&folder)?;
        let instance_id = uuid::Uuid::new_v4().simple().to_string();
        let address = pipe_address(&instance_id);
        let mut listener = Listener::bind(&address)?;
        let record = Record {
            format: 1,
            instance_id: instance_id.clone(),
            address: address.clone(),
            process: current_process_identity()?,
            context,
        };
        let state_path = folder.join(format!("{instance_id}.json"));
        write_json(&state_path, &record)?;
        let (sender, requests) = sync_channel(REQUEST_QUEUE);
        let shared = Arc::new(Shared {
            directory: directory.into(),
            state_path,
            data: Mutex::new(record),
            requests: sender,
            stop: AtomicBool::new(false),
        });
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("nxm-inbox".into())
            .spawn(move || worker.serve(&mut listener))?;
        Ok(Self {
            requests,
            shared,
            address,
            thread: Some(thread),
        })
    }

    pub fn instance_id(&self) -> String {
        lock(&self.shared.data).instance_id.clone()
    }

    pub fn state_path(&self) -> &Path {
        &self.shared.state_path
    }

    pub fn is_listening(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    pub fn destination(&self) -> Destination {
        Shared::destination(&lock(&self.shared.data))
    }

    /// Republishes the destination when it changed (or `force`).
    pub fn publish(&self, context: &Context, force: bool) -> Result<()> {
        let context =
            Context::validate(&serde_json::to_value(context).expect("plain data serializes"))?;
        let mut data = lock(&self.shared.data);
        if force || data.context != context {
            data.context = context;
            write_json(&self.shared.state_path, &*data)?;
        }
        Ok(())
    }

    /// Records what the window did with a delivered request.
    pub fn mark(&self, request: &Request, state: &str) -> Result<()> {
        let path = self.shared.receipt(&json!(request.id))?;
        let data = lock(&self.shared.data);
        let mut value = read_reply(&path)?;
        if value.instance_id.as_deref() != Some(data.instance_id.as_str()) {
            return Err(Error::invalid(
                "This window does not own that browser receipt.",
            ));
        }
        value.state = state.into();
        write_json(&path, &value)
    }

    /// Removes the request's receipt (already gone is fine) so it can be routed again.
    pub fn discard(&self, request: &Request) -> Result<()> {
        match fs::remove_file(self.shared.receipt(&json!(request.id))?) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    pub fn close(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.shared.stop.store(true, Ordering::SeqCst);
        // A throwaway client unblocks the pending accept.
        if let Ok(mut pipe) = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.address)
        {
            let _ = write_frame(&mut pipe, b"{}");
        }
        let _ = thread.join();
        let remove = (|| -> Result<()> {
            let path = &self.shared.state_path;
            reject_links(path)?;
            if path.exists()
                && read_json(path)?["instance_id"] == json!(lock(&self.shared.data).instance_id)
            {
                fs::remove_file(path)?;
            }
            Ok(())
        })();
        drop(remove);
        while self.requests.try_recv().is_ok() {}
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        self.close();
    }
}

fn url(link: &NxmLink) -> String {
    let mut base = format!(
        "nxm://{}/mods/{}/files/{}",
        link.game, link.mod_id, link.file_id
    );
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    if !link.key.is_empty() {
        query.append_pair("key", &link.key);
        query.append_pair("expires", &link.expires.to_string());
    }
    if link.user_id != 0 {
        query.append_pair("user_id", &link.user_id.to_string());
    }
    let query = query.finish();
    if !query.is_empty() {
        base.push('?');
        base.push_str(&query);
    }
    base
}

/// Parses a reply received from a window and checks it belongs to `request`.
pub fn validate_reply(value: &Value, request: &Request) -> Result<Reply> {
    let invalid = || Error::invalid("Browser response is invalid.");
    let object = value.as_object().ok_or_else(invalid)?;
    let state = value["state"].as_str().unwrap_or("");
    if !REPLY_STATES.contains(&state) {
        return Err(invalid());
    }
    if RECEIPT_STATES.contains(&state) || object.len() != 1 {
        let mismatch = || Error::invalid("Browser receipt does not match the request.");
        if object.len() != 6
            || value["id"] != request.id
            || value["identity"] != json!(request.identity())
            || ProcessIdentity::parse(&value["process"]).is_none()
        {
            return Err(mismatch());
        }
        identifier(&value["instance_id"])?;
        Context::validate(&value["context"])?;
    }
    serde_json::from_value(value.clone()).map_err(|_| invalid())
}

fn exchange(destination: &Destination, request: &Request, status_only: bool) -> Result<Reply> {
    let mut pipe = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&destination.address)?;
    if pipe_peer(&pipe, true)? != destination.process {
        return Err(Error::invalid("Browser pipe process changed."));
    }
    let mut message =
        json!({"command": if status_only {"status"} else {"deliver"}, "id": request.id});
    if !status_only {
        message["context"] = json!(destination.context);
        message["url"] = json!(url(&request.link));
    }
    write_frame(&mut pipe, message.to_string().as_bytes())?;
    let raw = read_frame(&mut pipe, REPLY_WAIT)?;
    let value: Value =
        serde_json::from_slice(&raw).map_err(|_| Error::invalid("Browser response is invalid."))?;
    validate_reply(&value, request)
}

/// Delivers (or asks the status of) `request`; every transport problem is reported as the
/// `uncertain` state because the window may still have accepted it.
pub fn send(destination: &Destination, request: &Request, status_only: bool) -> Reply {
    let (sender, receiver) = std::sync::mpsc::channel();
    let (destination, request) = (destination.clone(), request.clone());
    let spawned = std::thread::Builder::new()
        .name("nxm-route".into())
        .spawn(move || {
            let reply = exchange(&destination, &request, status_only)
                .unwrap_or_else(|_| Reply::state("uncertain"));
            let _ = sender.send(reply);
        });
    match spawned {
        Ok(_) => receiver
            .recv_timeout(SEND_WAIT)
            .unwrap_or_else(|_| Reply::state("uncertain")),
        Err(_) => Reply::state("uncertain"),
    }
}

static PENDING_STARTUP: Mutex<Option<Request>> = Mutex::new(None);

/// Routes a browser link to the one matching running window; otherwise keeps it for this
/// process to take at startup. True when a window accepted it.
pub fn forward_link(directory: &Path, raw: &str) -> Result<bool> {
    forward_link_with(directory, raw, &|destination, request| {
        send(destination, request, false)
    })
}

pub fn forward_link_with(
    directory: &Path,
    raw: &str,
    deliver: &dyn Fn(&Destination, &Request) -> Reply,
) -> Result<bool> {
    let link = parse_nxm(raw)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    link.check_expiry(now)?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let mut request = Request::new(&id, link.clone());
    let destinations = discover(directory, &link.game).unwrap_or_default();
    if let [destination] = destinations.as_slice() {
        let reply = deliver(destination, &request);
        if matches!(reply.state.as_str(), "accepted" | "delivered") {
            *lock(&PENDING_STARTUP) = None;
            return Ok(true);
        }
        request.destination = Some(destination.clone());
        request.uncertain = reply.state == "uncertain";
    }
    *lock(&PENDING_STARTUP) = Some(request);
    Ok(false)
}

/// The request `forward_link` left for this process when it is for `link`, else a fresh one.
pub fn take_startup(link: &NxmLink) -> Request {
    match lock(&PENDING_STARTUP).take() {
        Some(pending) if pending.link == *link => pending,
        _ => Request::new(&uuid::Uuid::new_v4().simple().to_string(), link.clone()),
    }
}
