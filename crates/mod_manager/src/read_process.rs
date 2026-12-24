//! A supervised child whose whole process tree dies with its job object.

use crate::error::{Error, Result};
use std::ffi::c_void;
use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use windows_sys::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetCurrentProcess, GetExitCodeProcess, InitializeProcThreadAttributeList,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x20002;
const PROC_THREAD_ATTRIBUTE_JOB_LIST: usize = 0x2000D;

/// Handles are stored as integers so the reader can move between threads.
#[derive(Debug)]
pub struct ReadProcess {
    job: usize,
    process: usize,
}

/// Python's `subprocess.list2cmdline`.
pub(crate) fn command_line(argv: &[String]) -> String {
    let mut result = String::new();
    for (index, argument) in argv.iter().enumerate() {
        if index > 0 {
            result.push(' ');
        }
        let quote = argument.is_empty() || argument.contains([' ', '\t']);
        if quote {
            result.push('"');
        }
        let mut backslashes = 0;
        for c in argument.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    result.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                    result.push('"');
                    backslashes = 0;
                }
                _ => {
                    result.extend(std::iter::repeat_n('\\', backslashes));
                    result.push(c);
                    backslashes = 0;
                }
            }
        }
        result.extend(std::iter::repeat_n('\\', backslashes));
        if quote {
            result.extend(std::iter::repeat_n('\\', backslashes));
            result.push('"');
        }
    }
    result
}

fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

impl ReadProcess {
    /// Starts `argv` (argv[0] is the executable) with stdin from NUL and stdout/stderr
    /// redirected to the given files, inside a kill-on-close job.
    pub fn new(argv: &[String], output: &File, errors: &File) -> Result<Self> {
        let mut reader = Self { job: 0, process: 0 };
        let mut inherited: Vec<HANDLE> = Vec::new();
        let result = reader.start(argv, output, errors, &mut inherited);
        for handle in inherited {
            // SAFETY: each is a duplicate owned by this function.
            unsafe { CloseHandle(handle) };
        }
        match result {
            Ok(()) => Ok(reader),
            Err(error) => reader.close().and(Err(error)),
        }
    }

    fn start(
        &mut self,
        argv: &[String],
        output: &File,
        errors: &File,
        inherited: &mut Vec<HANDLE>,
    ) -> Result<()> {
        // SAFETY: plain Win32 calls with valid arguments; every handle is closed by `close`/`new`.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            self.job = job as usize;
            let mut limit: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if job.is_null()
                || SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const limit).cast(),
                    size_of_val(&limit) as u32,
                ) == 0
            {
                return Err(Error::invalid(
                    "Could not create the metadata reader's supervised process job.",
                ));
            }
            let empty = File::open("NUL")?;
            let owner = GetCurrentProcess();
            for stream in [&empty, output, errors] {
                let mut duplicate: HANDLE = std::ptr::null_mut();
                if DuplicateHandle(
                    owner,
                    stream.as_raw_handle(),
                    owner,
                    &mut duplicate,
                    0,
                    1,
                    DUPLICATE_SAME_ACCESS,
                ) == 0
                {
                    return Err(Error::invalid(
                        "Could not duplicate a metadata reader standard handle.",
                    ));
                }
                inherited.push(duplicate);
            }
            let mut size = 0usize;
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 2, 0, &mut size);
            let mut storage = vec![0u64; size.div_ceil(8)];
            let attributes = storage.as_mut_ptr().cast::<c_void>();
            if InitializeProcThreadAttributeList(attributes, 2, 0, &mut size) == 0 {
                return Err(Error::invalid(
                    "Could not initialize metadata reader process attributes.",
                ));
            }
            let started = self.create(argv, inherited, job, attributes);
            DeleteProcThreadAttributeList(attributes);
            started
        }
    }

    /// SAFETY: `attributes` is an initialized list with room for two entries.
    unsafe fn create(
        &mut self,
        argv: &[String],
        inherited: &[HANDLE],
        job: HANDLE,
        attributes: *mut c_void,
    ) -> Result<()> {
        unsafe {
            for (key, value, length) in [
                (
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                    inherited.as_ptr().cast::<c_void>(),
                    std::mem::size_of_val(inherited),
                ),
                (
                    PROC_THREAD_ATTRIBUTE_JOB_LIST,
                    (&raw const job).cast(),
                    size_of::<HANDLE>(),
                ),
            ] {
                if UpdateProcThreadAttribute(
                    attributes,
                    0,
                    key,
                    value,
                    length,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                ) == 0
                {
                    return Err(Error::invalid(
                        "Windows cannot supervise the metadata reader at process creation.",
                    ));
                }
            }
            let mut startup: STARTUPINFOEXW = std::mem::zeroed();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = inherited[0];
            startup.StartupInfo.hStdOutput = inherited[1];
            startup.StartupInfo.hStdError = inherited[2];
            startup.lpAttributeList = attributes;
            let application = wide(argv[0].as_ref());
            let mut command = wide(command_line(argv).as_ref());
            let mut info: PROCESS_INFORMATION = std::mem::zeroed();
            if CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                std::ptr::null::<SECURITY_ATTRIBUTES>(),
                std::ptr::null::<SECURITY_ATTRIBUTES>(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
                std::ptr::null(),
                std::ptr::null(),
                &startup.StartupInfo,
                &mut info,
            ) == 0
            {
                return Err(Error::invalid(format!(
                    "Could not start supervised metadata inspection (Windows error {}).",
                    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
                )));
            }
            self.process = info.hProcess as usize;
            CloseHandle(info.hThread);
        }
        Ok(())
    }

    /// `Some(exit code)` once the job holds no live process, `None` while the tree still runs.
    pub fn poll(&self) -> Result<Option<u32>> {
        // SAFETY: both handles are owned by `self`; the out structs are valid.
        unsafe {
            let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            if QueryInformationJobObject(
                self.job as HANDLE,
                JobObjectBasicAccountingInformation,
                (&raw mut accounting).cast(),
                size_of_val(&accounting) as u32,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(Error::invalid(
                    "Could not query metadata reader process ownership.",
                ));
            }
            if accounting.ActiveProcesses != 0 {
                return Ok(None);
            }
            let mut code = 0u32;
            if GetExitCodeProcess(self.process as HANDLE, &mut code) == 0 {
                return Err(Error::invalid("Could not read metadata reader exit status."));
            }
            Ok(Some(code))
        }
    }

    /// Closing the job kills any survivors. A failed step keeps its handle so a retry can finish.
    pub fn close(&mut self) -> Result<()> {
        // SAFETY: handles are only closed once; zero means already released.
        unsafe {
            if self.job != 0 {
                if CloseHandle(self.job as HANDLE) == 0 {
                    return Err(Error::invalid(
                        "Metadata process job cleanup failed; descendant exit could not be confirmed.",
                    ));
                }
                self.job = 0;
            }
            if self.process != 0 {
                if WaitForSingleObject(self.process as HANDLE, 2000) != 0 {
                    return Err(Error::invalid(
                        "Metadata process cleanup could not confirm the root process exited within two seconds.",
                    ));
                }
                if CloseHandle(self.process as HANDLE) == 0 {
                    return Err(Error::invalid(
                        "Metadata process handle cleanup failed after exit.",
                    ));
                }
                self.process = 0;
            }
        }
        Ok(())
    }
}

impl Drop for ReadProcess {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::command_line;

    #[test]
    fn matches_list2cmdline() {
        let argv = |items: &[&str]| items.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        assert_eq!(command_line(&argv(&["a b", "", "c\"d", "e\\"])), r#""a b" "" c\"d e\"#);
        assert_eq!(command_line(&argv(&["a b\\", "x"])), r#""a b\\" x"#);
    }
}
