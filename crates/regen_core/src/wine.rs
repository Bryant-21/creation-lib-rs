//! Wine compares every new file name with the whole folder, because Windows names ignore case. Appalachia's million
//! precombined meshes share one folder, so on a Steam Machine each mesh took longer than the one before it. A
//! `\\?\unix\` path names one exact file and skips that search.

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// `File::create` for a folder with very many files, whose names always have the same case.
pub fn create_in_large_folder(path: &Path) -> io::Result<File> {
    if let Some(exact) = exact_path(path)
        && let Ok(file) = File::create(exact)
    {
        return Ok(file);
    }
    File::create(path)
}

fn exact_path(path: &Path) -> Option<PathBuf> {
    let folder = unix_name(path.parent()?)?;
    unix_namespace_path(&folder, path.file_name()?.to_str()?)
}

fn unix_namespace_path(folder: &str, name: &str) -> Option<PathBuf> {
    // Wine reads a backslash as a separator, so a unix folder with one in its name has no such path.
    let rest = folder.strip_prefix('/').filter(|rest| !rest.contains('\\'))?;
    Some(PathBuf::from(format!(r"\\?\unix\{}\{name}", rest.trim_end_matches('/').replace('/', "\\"))))
}

/// `None` on Windows, where the function does not exist.
#[cfg(windows)]
fn unix_name(folder: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use std::sync::LazyLock;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapFree};

    type GetUnixFileName = unsafe extern "C" fn(*const u16) -> *mut std::ffi::c_char;
    static GET_UNIX_FILE_NAME: LazyLock<Option<GetUnixFileName>> = LazyLock::new(|| unsafe {
        let kernel32 = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
        let function = GetProcAddress(kernel32, c"wine_get_unix_file_name".as_ptr().cast())?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, GetUnixFileName>(function))
    });

    let get_unix_file_name = (*GET_UNIX_FILE_NAME)?;
    let folder: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let name = get_unix_file_name(folder.as_ptr());
        if name.is_null() {
            return None;
        }
        let unix = CStr::from_ptr(name).to_str().ok().map(str::to_owned);
        HeapFree(GetProcessHeap(), 0, name.cast());
        unix
    }
}

#[cfg(not(windows))]
fn unix_name(_: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unix_folder_becomes_a_path_wine_opens_without_a_search() {
        let path = |folder| unix_namespace_path(folder, "00012345_0000ABCD_OC.NIF");
        assert_eq!(
            path("/home/deck/BACUP/mods/SeventySix/data"),
            Some(PathBuf::from(r"\\?\unix\home\deck\BACUP\mods\SeventySix\data\00012345_0000ABCD_OC.NIF"))
        );
        assert_eq!(path(r"/home/deck/odd\name"), None);
        assert_eq!(path("relative"), None);
    }

    #[test]
    fn without_wine_the_file_is_created_at_its_own_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a_OC.NIF");
        assert_eq!(exact_path(&path), None);
        create_in_large_folder(&path).unwrap();
        assert!(path.is_file());
        let missing = create_in_large_folder(&dir.path().join("none/a_OC.NIF")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound, "the sink then makes the folder");
    }
}
