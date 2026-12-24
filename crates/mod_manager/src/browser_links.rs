//! The `nxm:` protocol handler registration in the current user's registry hive.

use crate::error::{Error, Result};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};

/// `"<ModBox21.exe>" --nxm "%1"`: the host binary handles `--nxm` (forward or open the workspace).
pub fn protocol_command(exe: &Path) -> String {
    format!("\"{}\" --nxm \"%1\"", exe.display())
}

/// The registry operations the registration needs; tests substitute their own.
pub trait Registry {
    /// Default value of the effective `nxm\shell\open\command` key, `""` when there is none.
    fn current_handler(&self) -> Result<String>;
    /// Sets string values under a key below the user's hive, creating it. Name `""` is the default.
    fn set_values(&self, path: &str, values: &[(&str, &str)]) -> Result<()>;
}

fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain([0])
        .collect()
}

fn status(code: u32) -> Result<()> {
    match code {
        0 => Ok(()),
        code => Err(std::io::Error::from_raw_os_error(code as i32).into()),
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key was opened by this module and is closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

/// The real registry. A scratch base redirects both reading and writing below a private key of
/// the user's hive, so tests never touch the actual handler.
pub struct WindowsRegistry {
    scratch: Option<String>,
}

impl WindowsRegistry {
    pub fn system() -> Self {
        Self { scratch: None }
    }

    /// `base` is a path below `HKEY_CURRENT_USER`, e.g. `Software\ModBox21-Test\<id>`.
    pub fn scratch(base: &str) -> Self {
        Self {
            scratch: Some(base.into()),
        }
    }

    pub fn remove_scratch(&self) -> Result<()> {
        let Some(base) = &self.scratch else {
            return Ok(());
        };
        // SAFETY: valid NUL terminated subkey path.
        match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(base).as_ptr()) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            code => status(code),
        }
    }

    fn below(&self, path: &str) -> String {
        match &self.scratch {
            Some(base) => format!(r"{base}\{path}"),
            None => path.into(),
        }
    }
}

impl Registry for WindowsRegistry {
    fn current_handler(&self) -> Result<String> {
        let (root, path) = match &self.scratch {
            Some(_) => (
                HKEY_CURRENT_USER,
                self.below(r"Software\Classes\nxm\shell\open\command"),
            ),
            None => (HKEY_CLASSES_ROOT, r"nxm\shell\open\command".into()),
        };
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: valid NUL terminated path and out pointer.
        match unsafe { RegOpenKeyExW(root, wide(&path).as_ptr(), 0, KEY_READ, &mut key) } {
            ERROR_FILE_NOT_FOUND => return Ok(String::new()),
            code => status(code)?,
        }
        let key = Key(key);
        let name = wide("");
        let mut size = 0u32;
        // SAFETY: the size query passes no buffer.
        match unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        } {
            ERROR_FILE_NOT_FOUND => return Ok(String::new()),
            code => status(code)?,
        }
        let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
        let mut capacity = (buffer.len() * 2) as u32;
        // SAFETY: `buffer` holds `capacity` bytes.
        status(unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut capacity,
            )
        })?;
        buffer.truncate(capacity as usize / 2);
        while buffer.last() == Some(&0) {
            buffer.pop();
        }
        Ok(String::from_utf16_lossy(&buffer))
    }

    fn set_values(&self, path: &str, values: &[(&str, &str)]) -> Result<()> {
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: valid NUL terminated path, null class/security, valid out pointers.
        status(unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide(&self.below(path)).as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_WRITE,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        })?;
        let key = Key(key);
        for (name, value) in values {
            let data = wide(value);
            // SAFETY: `data` is `len * 2` bytes of NUL terminated UTF-16.
            status(unsafe {
                RegSetValueExW(
                    key.0,
                    wide(name).as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr().cast(),
                    (data.len() * 2) as u32,
                )
            })?;
        }
        Ok(())
    }
}

/// Registers this host as the `nxm:` handler and returns the previous handler command.
pub fn register_handler(confirmed: bool, registry: &dyn Registry, exe: &Path) -> Result<String> {
    if !confirmed {
        return Err(Error::invalid(
            "Confirm the browser protocol change in setup before registering it.",
        ));
    }
    let command = protocol_command(exe);
    let previous = registry.current_handler()?;
    let entries: [(&str, Vec<(&str, &str)>); 7] = [
        (
            r"Software\Classes\nxm",
            vec![
                ("", "URL:ModBox21 Nexus download link"),
                ("URL Protocol", ""),
            ],
        ),
        (
            r"Software\Classes\nxm\shell\open\command",
            vec![("", &command)],
        ),
        (
            r"Software\Classes\ModBox21.nxm",
            vec![("", "ModBox21 Nexus download link"), ("URL Protocol", "")],
        ),
        (
            r"Software\Classes\ModBox21.nxm\shell\open\command",
            vec![("", &command)],
        ),
        (
            r"Software\ModBox21\Capabilities",
            vec![("ApplicationName", "ModBox21")],
        ),
        (
            r"Software\ModBox21\Capabilities\URLAssociations",
            vec![("nxm", "ModBox21.nxm")],
        ),
        (
            r"Software\RegisteredApplications",
            vec![("ModBox21", r"Software\ModBox21\Capabilities")],
        ),
    ];
    for (path, values) in entries {
        registry.set_values(path, &values)?;
    }
    Ok(previous)
}
