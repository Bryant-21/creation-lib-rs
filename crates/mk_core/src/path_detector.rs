//! Per game, detection tries in order: the Steam uninstall registry key, GOG registry entries, Steam
//! `libraryfolders.vdf`, then a scan of common Steam folders on every drive.

use std::fs;
use std::path::{Path, PathBuf};

use crate::game_profiles::{self, GameProfile};

/// Steam folder names for games whose `steamapps/common` folder differs from the display name.
fn steam_folder_names(game_id: &str) -> Option<&'static [&'static str]> {
    Some(match game_id {
        "fo3" => &["Fallout 3 GOTY", "Fallout 3"],
        "fnv" => &["Fallout New Vegas", "Fallout New Vegas enplczru"],
        "fo4" => &["Fallout 4"],
        "skyrimse" => &["Skyrim Special Edition"],
        "fo76" => &["Fallout76", "Fallout 76"],
        "starfield" => &["Starfield"],
        _ => return None,
    })
}

/// Primary Steam app id first, then the other store ids that ship the same game.
pub fn steam_app_ids(profile: &GameProfile) -> impl Iterator<Item = u32> + '_ {
    profile.steam_app_id.into_iter().chain(profile.extra_steam_app_ids.iter().copied())
}

pub fn steam_folder_candidates(game_id: &str, profile: &GameProfile) -> Vec<String> {
    match steam_folder_names(game_id) {
        Some(names) => names.iter().map(|n| n.to_string()).collect(),
        None => vec![profile.display_name.to_string()],
    }
}

/// Which detection strategies run; tests turn the machine-global ones off.
#[derive(Debug, Clone)]
pub struct DetectOptions {
    pub steam_registry: bool,
    pub gog_registry: bool,
    pub common_paths: bool,
    /// Overrides the `ProgramFiles(x86)` environment variable.
    pub program_files_x86: Option<PathBuf>,
}

impl Default for DetectOptions {
    fn default() -> Self {
        Self { steam_registry: true, gog_registry: true, common_paths: true, program_files_x86: None }
    }
}

pub fn detect_game_path(game_id: &str) -> Option<String> {
    detect_game_path_with(game_id, &DetectOptions::default())
}

pub fn detect_game_path_with(game_id: &str, options: &DetectOptions) -> Option<String> {
    let profile = game_profiles::get_profile(game_id)?;
    let steam_folders = steam_folder_candidates(game_id, profile);

    if options.steam_registry
        && let Some(path) = steam_app_ids(profile).find_map(|app_id| detect_from_registry(app_id, profile)) {
            return Some(path);
        }
    if options.gog_registry
        && let Some(path) = detect_from_gog_registry(profile) {
            return Some(path);
        }
    if let Some(path) = detect_from_steam_vdf(&steam_folders, profile, options.program_files_x86.as_deref()) {
        return Some(path);
    }
    if options.common_paths {
        return detect_from_common_paths(&steam_folders, profile);
    }
    None
}

/// True when `path` holds the game executable and a `Data/` directory with at least one archive.
pub fn validate_game_path(game_id: &str, path: &str) -> bool {
    game_profiles::get_profile(game_id).is_some_and(|profile| validate(path, profile))
}

/// `str(Path(...))`: separators and `.`/duplicate-separator cleanup as Python's pathlib does.
pub(crate) fn path_text(path: &Path) -> String {
    path.components().collect::<PathBuf>().to_string_lossy().into_owned()
}

/// The install root for a game folder or its `Data` subfolder; `None` for blank input.
pub fn install_root_from_path(game_id: &str, value: &str) -> Option<PathBuf> {
    let text = value.trim();
    if text.is_empty() {
        return None;
    }
    let home = || std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    let expanded = match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => match home() {
            Some(home) => PathBuf::from(home).join(rest.trim_start_matches(['/', '\\'])),
            None => PathBuf::from(text),
        },
        _ => PathBuf::from(text),
    };
    let path: PathBuf = expanded.components().collect();
    let subpath = game_profiles::get_profile(game_id).map_or("Data", |p| p.data_subpath);
    let suffix: Vec<_> = Path::new(subpath).components().collect();
    let parts: Vec<_> = path.components().collect();
    if parts.len() >= suffix.len()
        && parts[parts.len() - suffix.len()..].iter().zip(&suffix).all(|(a, b)| {
            a.as_os_str().to_string_lossy().eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
        })
    {
        Some(parts[..parts.len() - suffix.len()].iter().collect())
    } else {
        Some(path)
    }
}

fn validate(path: &str, profile: &GameProfile) -> bool {
    if path.is_empty() {
        return false;
    }
    let root = Path::new(path);
    if let Some(exe) = profile.executable_name
        && !source_vfs::is_file(&root.join(exe)) {
            return false;
        }
    let data_dir = root.join(profile.data_subpath);
    if !source_vfs::is_dir(&data_dir) {
        return false;
    }
    if let Some(content) = profile.unreal_content_subpath {
        let Ok(entries) = fs::read_dir(root.join(content).join("Paks")) else { return false };
        if !entries.flatten().any(|entry| {
            entry.path().extension().is_some_and(|ext| ext.eq_ignore_ascii_case("utoc") || ext.eq_ignore_ascii_case("pak"))
        }) {
            return false;
        }
    }
    // Windows globbing is case-insensitive, so are the extension checks.
    let Ok(entries) = fs::read_dir(&data_dir) else { return false };
    entries.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        profile.archive_extensions.iter().any(|ext| name.ends_with(&ext.to_lowercase()))
    })
}

fn detect_from_registry(steam_app_id: u32, profile: &GameProfile) -> Option<String> {
    let key = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Steam App {steam_app_id}");
    let location = registry::read_string(&key, "InstallLocation")?;
    validate(&location, profile).then_some(location)
}

/// GOG ids are not published anywhere stable, so enumerate the entries; `validate` already
/// proves which game a folder holds.
fn detect_from_gog_registry(profile: &GameProfile) -> Option<String> {
    [r"SOFTWARE\WOW6432Node\GOG.com\Games", r"SOFTWARE\GOG.com\Games"]
        .iter()
        .flat_map(|games_key| {
            registry::subkeys(games_key).into_iter().filter_map(move |product| {
                registry::read_string(&format!(r"{games_key}\{product}"), "path")
            })
        })
        .find(|location| !location.is_empty() && validate(location, profile))
}

fn detect_from_steam_vdf(
    steam_folders: &[String],
    profile: &GameProfile,
    program_files_x86: Option<&Path>,
) -> Option<String> {
    let steam_default = program_files_x86.map(Path::to_path_buf).unwrap_or_else(|| {
        std::env::var_os("ProgramFiles(x86)")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"))
    });
    let mut vdf_path = steam_default.join("Steam").join("config").join("libraryfolders.vdf");
    if !source_vfs::is_file(&vdf_path) {
        vdf_path = steam_default.join("Steam").join("steamapps").join("libraryfolders.vdf");
    }
    let text = String::from_utf8_lossy(&source_vfs::read(&vdf_path).ok()?).into_owned();
    for library in vdf_paths(&text) {
        let library = library.replace(r"\\", r"\");
        let steamapps = Path::new(&library).join("steamapps");
        // The manifest's installdir names the folder, whatever the user or Steam called it.
        let mut from_manifests = steam_app_ids(profile).filter_map(|id| {
            crate::steam_install::appmanifest_install_root(&steamapps.join(format!("appmanifest_{id}.acf")), id)
        });
        if let Some(game_dir) = from_manifests.find(|dir| validate(&dir.to_string_lossy(), profile)) {
            return Some(game_dir.to_string_lossy().into_owned());
        }
        for folder in steam_folders {
            let game_dir = Path::new(&library).join("steamapps").join("common").join(folder);
            if source_vfs::is_dir(&game_dir) && validate(&game_dir.to_string_lossy(), profile) {
                return Some(game_dir.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Values of every `"path"  "<value>"` pair (`"path"\s+"([^"]+)"`).
fn vdf_paths(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("\"path\"") {
        rest = &rest[at + 6..];
        let after_ws = rest.trim_start_matches(|c: char| c.is_whitespace());
        if after_ws.len() == rest.len() {
            continue;
        }
        let Some(quoted) = after_ws.strip_prefix('"') else { continue };
        let Some(end) = quoted.find('"') else { break };
        if end > 0 {
            found.push(&quoted[..end]);
        }
        rest = &quoted[end + 1..];
    }
    found
}

fn detect_from_common_paths(steam_folders: &[String], profile: &GameProfile) -> Option<String> {
    let suffixes: Vec<String> = steam_folders
        .iter()
        .flat_map(|folder| {
            ["Steam", "SteamLibrary", r"Games\Steam", "Steam Games"]
                .iter()
                .map(move |base| format!(r"{base}\steamapps\common\{folder}"))
        })
        .collect();
    for letter in drive_letters() {
        for prefix in ["", "Program Files (x86)", "Program Files"] {
            for suffix in &suffixes {
                let candidate = if prefix.is_empty() {
                    format!(r"{letter}:\{suffix}")
                } else {
                    format!(r"{letter}:\{prefix}\{suffix}")
                };
                if source_vfs::is_dir(&Path::new(&candidate)) && validate(&candidate, profile) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(windows)]
fn drive_letters() -> Vec<char> {
    // SAFETY: GetLogicalDrives takes no arguments and only returns a bitmask.
    let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    ('A'..='Z').enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, c)| c).collect()
}

#[cfg(not(windows))]
fn drive_letters() -> Vec<char> {
    Vec::new()
}

#[cfg(windows)]
mod registry {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
        RegQueryValueExW,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    fn open(path: &str) -> Option<HKEY> {
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated and `key` is a valid out pointer.
        let status = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide(path).as_ptr(), 0, KEY_READ, &mut key) };
        (status == ERROR_SUCCESS).then_some(key)
    }

    pub fn read_string(path: &str, name: &str) -> Option<String> {
        let key = open(path)?;
        let name = wide(name);
        let mut kind = 0u32;
        let mut size = 0u32;
        // SAFETY: first call only asks for the size; the second fills a buffer of that size.
        let value = unsafe {
            let sized = RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), &mut kind, std::ptr::null_mut(), &mut size);
            if sized != ERROR_SUCCESS || kind != REG_SZ {
                None
            } else {
                let mut buf = vec![0u16; (size as usize).div_ceil(2)];
                let status = RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), &mut kind, buf.as_mut_ptr().cast(), &mut size);
                (status == ERROR_SUCCESS).then(|| {
                    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    String::from_utf16_lossy(&buf[..len])
                })
            }
        };
        // SAFETY: `key` was opened above and is closed exactly once.
        unsafe { RegCloseKey(key) };
        value
    }

    pub fn subkeys(path: &str) -> Vec<String> {
        let Some(key) = open(path) else { return Vec::new() };
        let mut names = Vec::new();
        for index in 0.. {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            // SAFETY: `buf`/`len` describe a valid writable buffer; the remaining out params are optional.
            let status = unsafe {
                RegEnumKeyExW(key, index, buf.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
            };
            if status != ERROR_SUCCESS {
                break;
            }
            names.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        // SAFETY: `key` was opened above and is closed exactly once.
        unsafe { RegCloseKey(key) };
        names
    }
}

#[cfg(not(windows))]
mod registry {
    pub fn read_string(_path: &str, _name: &str) -> Option<String> {
        None
    }
    pub fn subkeys(_path: &str) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vdf_only(pf86: &Path) -> DetectOptions {
        DetectOptions {
            steam_registry: false,
            gog_registry: false,
            common_paths: false,
            program_files_x86: Some(pf86.to_path_buf()),
        }
    }

    fn write_vdf(pf86: &Path, library: &Path) {
        fs::create_dir_all(pf86.join("Steam").join("config")).unwrap();
        let escaped = library.to_string_lossy().replace('\\', r"\\");
        fs::write(
            pf86.join("Steam").join("config").join("libraryfolders.vdf"),
            format!("\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{escaped}\"\n\t}}\n}}\n"),
        )
        .unwrap();
    }

    fn install(library: &Path, folder: &str, exe: &str, archive: &str) {
        let root = library.join("steamapps").join("common").join(folder);
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join(exe), b"x").unwrap();
        fs::write(root.join("Data").join(archive), b"x").unwrap();
    }

    #[test]
    fn fnv_folder_candidates_and_vdf_detection() {
        let candidates = steam_folder_candidates("fnv", game_profiles::get_profile("fnv").unwrap());
        // "Fallout: New Vegas" has a colon, so it cannot be a folder name.
        assert!(candidates.contains(&"Fallout New Vegas".to_string()));

        let tmp = tempfile::tempdir().unwrap();
        let (pf86, lib) = (tmp.path().join("PF86"), tmp.path().join("Lib"));
        install(&lib, "Fallout New Vegas", "FalloutNV.exe", "Fallout - Meshes.bsa");
        write_vdf(&pf86, &lib);
        let found = detect_game_path_with("fnv", &vdf_only(&pf86)).unwrap();
        assert!(found.replace('\\', "/").ends_with("Fallout New Vegas"));
    }

    #[test]
    fn vdf_detection_follows_edition_manifest_installdir() {
        let tmp = tempfile::tempdir().unwrap();
        let (pf86, lib) = (tmp.path().join("PF86"), tmp.path().join("Lib"));
        install(&lib, "My Renamed NV", "FalloutNV.exe", "Fallout - Meshes.bsa");
        fs::write(
            lib.join("steamapps").join("appmanifest_22490.acf"),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"22490\"\n\t\"installdir\"\t\t\"My Renamed NV\"\n}\n",
        )
        .unwrap();
        write_vdf(&pf86, &lib);
        let found = detect_game_path_with("fnv", &vdf_only(&pf86)).unwrap();
        assert!(found.replace('\\', "/").ends_with("My Renamed NV"));
    }

    #[test]
    fn validate_needs_exe_data_and_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = root.to_str().unwrap();
        fs::create_dir_all(root.join("Data")).unwrap();
        assert!(!validate_game_path("fo4", path));
        fs::write(root.join("Fallout4.exe"), b"x").unwrap();
        assert!(!validate_game_path("fo4", path));
        fs::write(root.join("Data").join("Fallout4 - Main.BA2"), b"x").unwrap();
        assert!(validate_game_path("fo4", path));
    }

    #[test]
    fn nested_install_requires_legacy_and_unreal_archives() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = &game_profiles::OBLIVION_REMASTERED;
        let data = tmp.path().join(profile.data_subpath);
        let paks = tmp.path().join(profile.unreal_content_subpath.unwrap()).join("Paks");
        fs::create_dir_all(&data).unwrap();
        fs::write(tmp.path().join(profile.executable_name.unwrap()), b"x").unwrap();
        fs::write(data.join("Oblivion - Meshes.bsa"), b"x").unwrap();
        assert!(!validate_game_path(profile.id, tmp.path().to_str().unwrap()));
        fs::create_dir_all(&paks).unwrap();
        fs::write(paks.join("game.UTOC"), b"x").unwrap();
        assert!(validate_game_path(profile.id, tmp.path().to_str().unwrap()));
        assert_eq!(install_root_from_path(profile.id, data.to_str().unwrap()).unwrap(), tmp.path());
        assert_eq!(install_root_from_path(profile.id, tmp.path().to_str().unwrap()).unwrap(), tmp.path());
        assert_eq!(install_root_from_path("fo4", tmp.path().join("Data").to_str().unwrap()).unwrap(), tmp.path());
    }

    #[test]
    fn vdf_scanner_matches_the_regex() {
        let text = "\"path\"\t\t\"D:\\\\Lib\"\n\"path\" \"E:\\\\Two\" \"pathx\" \"no\" \"path\"\"nows\" \"path\" \"\"";
        assert_eq!(vdf_paths(text), [r"D:\\Lib", r"E:\\Two"]);
    }
}
