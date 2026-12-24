//! Read the file version of a Fallout 4 install from its `Fallout4.exe`.
//! Windows-only; every other platform (or an unreadable version resource) yields `None`.

use std::path::Path;

/// `a.b.c.d` file version of a Windows PE, or `None`.
pub fn detect_exe_version(exe_path: &Path) -> Option<String> {
    if !source_vfs::is_file(&exe_path) {
        return None;
    }
    read_file_version(exe_path)
}

#[cfg(windows)]
fn read_file_version(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is NUL-terminated; `buf` is sized by the preceding size query and outlives
    // the `info` pointer, which VerQueryValueW points into `buf`.
    unsafe {
        let size = GetFileVersionInfoSizeW(wide.as_ptr(), std::ptr::null_mut());
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        if GetFileVersionInfoW(wide.as_ptr(), 0, size, buf.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let mut block: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut length = 0u32;
        let root: Vec<u16> = "\\".encode_utf16().chain(Some(0)).collect();
        if VerQueryValueW(buf.as_ptr().cast(), root.as_ptr(), &mut block, &mut length) == 0
            || block.is_null()
            || (length as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let info = &*(block as *const VS_FIXEDFILEINFO);
        let (ms, ls) = (info.dwFileVersionMS, info.dwFileVersionLS);
        Some(format!("{}.{}.{}.{}", ms >> 16, ms & 0xFFFF, ls >> 16, ls & 0xFFFF))
    }
}

#[cfg(not(windows))]
fn read_file_version(_path: &Path) -> Option<String> {
    None
}

/// File version of `Fallout4.exe` under `root_dir` or its parent (`root_dir` may be the Data folder).
pub fn detect_fo4_version(root_dir: &str) -> Option<String> {
    detect_fo4_version_with(root_dir, detect_exe_version)
}

pub fn detect_fo4_version_with(
    root_dir: &str,
    read_exe: impl Fn(&Path) -> Option<String>,
) -> Option<String> {
    if root_dir.is_empty() {
        return None;
    }
    let root = Path::new(root_dir);
    let mut candidates = vec![root.join("Fallout4.exe")];
    if let Some(parent) = root.parent() {
        let parent_exe = parent.join("Fallout4.exe");
        if !candidates.contains(&parent_exe) {
            candidates.push(parent_exe);
        }
    }
    candidates.iter().find_map(|candidate| read_exe(candidate))
}

const NEXTGEN_MIN: [i64; 3] = [1, 10, 980];

fn parse_version(version: &str) -> Option<Vec<i64>> {
    if version.is_empty() {
        return None;
    }
    version.split('.').map(|part| part.trim().parse().ok()).collect()
}

/// `"og"` or `"nextgen"` for a dotted file-version string; unknown versions count as nextgen.
pub fn classify_ba2_target(version: Option<&str>) -> &'static str {
    let Some(parsed) = version.and_then(parse_version) else {
        return "nextgen";
    };
    let head = &parsed[..parsed.len().min(3)];
    if head >= NEXTGEN_MIN.as_slice() { "nextgen" } else { "og" }
}

pub fn detect_ba2_target(
    root_dir: &str,
    reader: impl Fn(&str) -> Option<String>,
) -> (&'static str, Option<String>) {
    let version = reader(root_dir);
    (classify_ba2_target(version.as_deref()), version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_root_then_parent_then_gives_up() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("Fallout4.exe");
        let root = tmp.path().to_str().unwrap();
        let data = tmp.path().join("Data");
        let data = data.to_str().unwrap();

        assert_eq!(
            detect_fo4_version_with(root, |p| (p == exe).then(|| "1.10.163.0".into())),
            Some("1.10.163.0".into())
        );
        assert_eq!(
            detect_fo4_version_with(data, |p| (p == exe).then(|| "1.10.984.0".into())),
            Some("1.10.984.0".into())
        );
        assert_eq!(detect_fo4_version_with(data, |_| None), None);
    }

    #[test]
    fn classify_ba2_target_cases() {
        for (version, expected) in [
            (Some("1.10.163.0"), "og"),
            (Some("1.10.980.0"), "nextgen"),
            (Some("1.10.984.0"), "nextgen"),
            (Some("1.10"), "og"),
            (None, "nextgen"),
            (Some(""), "nextgen"),
            (Some("garbage"), "nextgen"),
        ] {
            assert_eq!(classify_ba2_target(version), expected, "{version:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn reads_version_of_a_real_pe() {
        let system = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap();
        let version = detect_exe_version(&system.join("System32").join("notepad.exe"));
        let version = version.expect("notepad.exe carries a version resource");
        assert_eq!(version.split('.').count(), 4);
    }
}
