//! Read-only Windows pipe/process/SID verification; no tokens on disk or ACL changes.

use crate::error::{Error, Result};
use crate::process_identity::{ProcessIdentity, from_raw_handle};
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenUser};
use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken};

const QUERY_LIMITED_INFORMATION: u32 = 0x1000;

fn sid(process: HANDLE) -> Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is a live process handle and `token` a valid out pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(Error::invalid("Browser IPC peer account could not be verified."));
    }
    let result = token_sid(token);
    unsafe { CloseHandle(token) };
    result
}

fn token_sid(token: HANDLE) -> Result<String> {
    let mut size = 0u32;
    // SAFETY: the size query passes no buffer; failure here is the expected "insufficient buffer".
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut size) };
    if size == 0 || size > 65536 {
        return Err(Error::invalid("Browser IPC peer identity is unavailable."));
    }
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let capacity = size;
    // SAFETY: the buffer is at least `capacity` bytes.
    if unsafe { GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), capacity, &mut size) } == 0 {
        return Err(Error::invalid("Browser IPC peer identity is unavailable."));
    }
    // TOKEN_USER begins with the SID pointer.
    let sid = buffer[0] as usize as *mut core::ffi::c_void;
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` points into `buffer`, which outlives the call.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(Error::invalid("Browser IPC peer account is unavailable."));
    }
    // SAFETY: Windows returned a NUL-terminated string that LocalFree releases.
    let result = unsafe {
        let length = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    };
    unsafe { LocalFree(text.cast()) };
    Ok(result)
}

/// Cached after the first success.
pub fn current_sid() -> Result<String> {
    static SID: OnceLock<String> = OnceLock::new();
    if let Some(value) = SID.get() {
        return Ok(value.clone());
    }
    // SAFETY: the pseudo handle needs no cleanup.
    let value = sid(unsafe { GetCurrentProcess() })?;
    Ok(SID.get_or_init(|| value).clone())
}

/// Identity of `pid`, provided it runs under the current Windows account.
pub fn pipe_process(pid: u32) -> Result<ProcessIdentity> {
    // SAFETY: plain Win32 call; the handle is closed below.
    let handle = unsafe { OpenProcess(QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(Error::invalid("Browser destination process is unavailable."));
    }
    let result = sid(handle).and_then(|peer| {
        if peer == current_sid()? {
            from_raw_handle(pid, handle)
        } else {
            Err(Error::invalid(
                "Browser IPC peer belongs to another Windows account.",
            ))
        }
    });
    unsafe { CloseHandle(handle) };
    result
}

/// The process at the other end of a named-pipe handle (`server`: the pipe's server, else its client).
pub fn pipe_peer(pipe: &impl AsRawHandle, server: bool) -> Result<ProcessIdentity> {
    let pipe: RawHandle = pipe.as_raw_handle();
    let mut pid = 0u32;
    // SAFETY: `pipe` is a live pipe handle and `pid` a valid out pointer.
    let found = unsafe {
        if server {
            GetNamedPipeServerProcessId(pipe, &mut pid)
        } else {
            GetNamedPipeClientProcessId(pipe, &mut pid)
        }
    };
    if found == 0 {
        return Err(Error::invalid(
            "Browser IPC endpoint identity could not be verified.",
        ));
    }
    pipe_process(pid)
}
