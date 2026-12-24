//! Handle-derived Windows process identities; recovery never terminates by PID.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// `created` is the 64-bit FILETIME creation time as decimal text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub created: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Alive,
    Exited,
    Reused,
    Unverified,
}

impl ProcessState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::Exited => "exited",
            Self::Reused => "reused",
            Self::Unverified => "unverified",
        }
    }
}

impl ProcessIdentity {
    /// Exactly `{"pid": positive u32, "created": canonical decimal u64 text}`.
    pub fn parse(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        if object.len() != 2 {
            return None;
        }
        let pid = u32::try_from(object.get("pid")?.as_u64()?).ok()?;
        let created = object.get("created")?.as_str()?;
        let canonical = !created.is_empty()
            && created.len() <= 20
            && !created.starts_with('0')
            && created.bytes().all(|c| c.is_ascii_digit())
            && created.parse::<u64>().is_ok();
        (pid != 0 && canonical).then(|| Self {
            pid,
            created: created.to_owned(),
        })
    }
}

pub fn valid_process_identity(value: &Value) -> bool {
    ProcessIdentity::parse(value).is_some()
}

/// Verdict for a recorded process whose PID cannot be opened, from the creation time Windows
/// lists for that PID now (`None`: no longer listed). Another creation time proves the PID went
/// to a different process; only the recorded process itself, still listed, stays unverified.
pub fn unopened_process_state(identity: &ProcessIdentity, listed: Option<u64>) -> ProcessState {
    match listed {
        None => ProcessState::Exited,
        Some(created) if created.to_string() == identity.created => ProcessState::Unverified,
        Some(_) => ProcessState::Reused,
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::io::{AsRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessId, GetProcessTimes, OpenProcess, WaitForSingleObject,
    };

    const QUERY_LIMITED_AND_SYNCHRONIZE: u32 = 0x101000;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const WAIT_TIMEOUT: u32 = 258;
    const SYSTEM_PROCESS_INFORMATION: u32 = 5;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

    /// Head of a `SYSTEM_PROCESS_INFORMATION` entry, up to the process id.
    #[repr(C)]
    struct Listed {
        next: u32,
        threads: u32,
        counters: [u64; 3],
        created: i64,
        cpu_times: [i64; 2],
        image: [usize; 2],
        priority: i32,
        pid: usize,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            class: u32,
            buffer: *mut std::ffi::c_void,
            length: u32,
            returned: *mut u32,
        ) -> i32;
    }

    /// The creation time Windows lists for `pid` now, read from the system process list, which
    /// needs no handle and so also covers processes this user may not open. `Some(None)` when
    /// no such process is listed; `None` when the list could not be read.
    pub(super) fn listed_created(pid: u32) -> Option<Option<u64>> {
        let mut buffer = vec![0u64; 1 << 17];
        for _ in 0..8 {
            let bytes = buffer.len() * 8;
            let mut needed = 0u32;
            // SAFETY: `buffer` is writable for `bytes` bytes.
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_PROCESS_INFORMATION,
                    buffer.as_mut_ptr().cast(),
                    bytes as u32,
                    &mut needed,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                buffer.resize((needed as usize / 8 + (1 << 14)).max(buffer.len() * 2), 0);
                continue;
            }
            if status != 0 {
                return None;
            }
            let mut offset = 0usize;
            loop {
                if offset + size_of::<Listed>() > bytes {
                    return None;
                }
                // SAFETY: the entry lies inside `buffer` (checked above).
                let entry = unsafe {
                    buffer.as_ptr().cast::<u8>().add(offset).cast::<Listed>().read_unaligned()
                };
                if entry.pid == pid as usize {
                    return Some(Some(entry.created as u64));
                }
                if entry.next == 0 {
                    return Some(None);
                }
                offset += entry.next as usize;
            }
        }
        None
    }

    /// The handle needs PROCESS_QUERY_LIMITED_INFORMATION and stays owned by the caller.
    pub fn from_handle(pid: u32, handle: &impl AsRawHandle) -> Result<ProcessIdentity> {
        from_raw_handle(pid, handle.as_raw_handle())
    }

    pub(crate) fn from_raw_handle(pid: u32, handle: RawHandle) -> Result<ProcessIdentity> {
        // SAFETY: `handle` is a live process handle supplied by the caller.
        if pid == 0 || unsafe { GetProcessId(handle) } != pid {
            return Err(Error::invalid(
                "Runtime process handle identity could not be verified.",
            ));
        }
        let mut created = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut exited, mut kernel, mut user) = (created, created, created);
        // SAFETY: all four out pointers are valid FILETIMEs.
        let timed = unsafe {
            GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user)
        };
        if timed == 0 {
            return Err(Error::invalid(
                "Runtime process creation time could not be verified.",
            ));
        }
        let value = (created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64;
        if value == 0 {
            return Err(Error::invalid("Runtime process creation time is invalid."));
        }
        Ok(ProcessIdentity {
            pid,
            created: value.to_string(),
        })
    }

    pub fn current() -> Result<ProcessIdentity> {
        // SAFETY: the pseudo handle needs no cleanup.
        from_raw_handle(std::process::id(), unsafe { GetCurrentProcess() })
    }

    pub fn state(identity: &ProcessIdentity) -> Result<ProcessState> {
        // SAFETY: plain Win32 calls; the handle is closed on every path below.
        let handle = unsafe { OpenProcess(QUERY_LIMITED_AND_SYNCHRONIZE, 0, identity.pid) };
        if handle.is_null() {
            return Ok(if unsafe { GetLastError() } == ERROR_INVALID_PARAMETER {
                ProcessState::Exited
            } else {
                // Not ours to open (access denied): the PID may since have gone to another process.
                listed_created(identity.pid).map_or(ProcessState::Unverified, |listed| {
                    unopened_process_state(identity, listed)
                })
            });
        }
        let result = match from_raw_handle(identity.pid, handle) {
            Err(Error::Invalid(_)) => Ok(ProcessState::Unverified),
            Err(error) => Err(error),
            Ok(actual) if actual != *identity => Ok(ProcessState::Reused),
            Ok(_) => Ok(match unsafe { WaitForSingleObject(handle, 0) } {
                WAIT_TIMEOUT => ProcessState::Alive,
                0 => ProcessState::Exited,
                _ => ProcessState::Unverified,
            }),
        };
        unsafe { CloseHandle(handle) };
        result
    }
}

#[cfg(windows)]
pub use win::{current as current_process_identity, from_handle, state as process_state};
#[cfg(windows)]
pub(crate) use win::from_raw_handle;

/// Terminates only when the retained handle still matches `identity`; never looks a PID up.
#[cfg(windows)]
pub fn terminate_owned_process(
    child: &mut std::process::Child,
    identity: &ProcessIdentity,
) -> Result<bool> {
    if child.try_wait()?.is_some() {
        return Ok(false);
    }
    if from_handle(child.id(), &*child)? != *identity {
        return Err(Error::invalid(
            "Cannot verify the spawned helper handle; termination refused. No numeric PID was terminated.",
        ));
    }
    child.kill()?;
    Ok(true)
}

pub fn session_liveness(status: &Value) -> ProcessState {
    #[cfg(windows)]
    let probe =
        |identity: &ProcessIdentity| process_state(identity).unwrap_or(ProcessState::Unverified);
    #[cfg(not(windows))]
    let probe = |_: &ProcessIdentity| ProcessState::Unverified;
    session_liveness_with(status, probe)
}

/// Helper, main process and every child must be accounted for; any gap is `Unverified`.
pub fn session_liveness_with(
    status: &Value,
    state: impl Fn(&ProcessIdentity) -> ProcessState,
) -> ProcessState {
    use ProcessState::{Alive, Exited, Unverified};
    let get = |key: &str| status.get(key).filter(|v| !v.is_null());
    if get("identity_unverified").is_some_and(truthy) {
        return Unverified;
    }
    let mut pairs = vec![
        (get("helper_pid"), get("helper_identity")),
        (get("pid"), get("process_identity")),
    ];
    let empty = Value::Array(Vec::new());
    let (Some(children), Some(identities)) = (
        status.get("children").unwrap_or(&empty).as_array(),
        status.get("child_identities").unwrap_or(&empty).as_array(),
    ) else {
        return Unverified;
    };
    if children.len() != identities.len() || children.len() > 4096 {
        return Unverified;
    }
    let mut pids = HashSet::new();
    for pid in children {
        match pid.as_u64().and_then(|v| u32::try_from(v).ok()) {
            Some(pid) if pid != 0 && pids.insert(pid) => {}
            _ => return Unverified,
        }
    }
    let mut mapped = BTreeMap::new();
    for identity in identities {
        let Some(parsed) = ProcessIdentity::parse(identity) else {
            return Unverified;
        };
        if !pids.contains(&parsed.pid) || mapped.insert(parsed.pid, identity).is_some() {
            return Unverified;
        }
    }
    for pid in children {
        let identity = mapped.get(&(pid.as_u64().unwrap_or(0) as u32)).copied();
        pairs.push((Some(pid), identity));
    }
    let mut states = Vec::new();
    for (pid, identity) in pairs {
        let Some(pid) = pid else { continue };
        states.push(match identity.and_then(ProcessIdentity::parse) {
            Some(identity) if pid.as_u64() == Some(identity.pid as u64) => state(&identity),
            _ => Unverified,
        });
    }
    if states.is_empty() || states.contains(&Unverified) {
        Unverified
    } else if states.contains(&Alive) {
        Alive
    } else {
        Exited
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(v) => v.as_f64() != Some(0.0),
        Value::String(v) => !v.is_empty(),
        Value::Array(v) => !v.is_empty(),
        Value::Object(v) => !v.is_empty(),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// The listing must report exactly the handle-derived creation time: that equality is what
    /// keeps a recorded process that is still running locked.
    #[test]
    fn the_process_list_reports_the_handle_creation_time() {
        let own = current_process_identity().unwrap();
        assert_eq!(win::listed_created(own.pid), Some(Some(own.created.parse().unwrap())));
        assert_eq!(win::listed_created(4_000_000_001), Some(None));
    }

    /// PID 4 (System) always exists and cannot be opened unelevated: the reuse seen in the field.
    #[test]
    fn an_unopenable_pid_with_another_creation_time_is_reused() {
        let stale = ProcessIdentity { pid: 4, created: "1".into() };
        assert_eq!(process_state(&stale).unwrap(), ProcessState::Reused);
    }
}
