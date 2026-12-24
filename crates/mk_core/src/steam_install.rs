//! Local Steam-install checks for release workflows.

use std::path::{Component, Path, PathBuf};

use crate::game_profiles;
use crate::path_detector::{install_root_from_path, path_text, steam_app_ids, validate_game_path};

const STEAM_API_DLL_32: &str = "steam_api.dll";
const STEAM_API_DLL_64: &str = "steam_api64.dll";
const STEAM_32_BIT_GAMES: [&str; 2] = ["fnv", "fo3"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamInstallResult {
    pub ok: bool,
    pub game_id: String,
    pub app_id: Option<u32>,
    pub root_dir: String,
    pub local_install_valid: bool,
    pub steam_layout_valid: bool,
    pub steam_api_present: bool,
    pub appmanifest_present: bool,
    pub appmanifest_matches: bool,
    pub steam_library_dir: String,
    pub appmanifest_path: String,
    pub message: String,
}

fn rejected(
    game_id: &str,
    app_id: Option<u32>,
    root_dir: String,
    message: String,
    local_install_valid: bool,
) -> SteamInstallResult {
    SteamInstallResult {
        ok: false,
        game_id: game_id.to_string(),
        app_id,
        root_dir,
        local_install_valid,
        steam_layout_valid: false,
        steam_api_present: false,
        appmanifest_present: false,
        appmanifest_matches: false,
        steam_library_dir: String::new(),
        appmanifest_path: String::new(),
        message,
    }
}

pub fn validate_steam_install_for_game(game_id: &str, root_or_data_dir: &str) -> SteamInstallResult {
    let profile = game_profiles::get_profile(game_id);
    let root_dir = install_root_from_path(game_id, root_or_data_dir);
    let root_text = root_dir.as_deref().map_or_else(|| root_or_data_dir.to_string(), path_text);
    let app_id = profile.and_then(|p| p.steam_app_id);

    let Some(profile) = profile else {
        return rejected(game_id, None, root_text, "Unknown game profile.".into(), false);
    };
    let Some(app_id) = app_id else {
        return rejected(game_id, None, root_text, "Game has no Steam AppID.".into(), false);
    };

    let valid_root = root_dir.filter(|root| validate_game_path(game_id, &path_text(root)));
    let Some(root_dir) = valid_root else {
        let message = format!(
            "{} install is invalid: executable or Data archives not found.",
            profile.display_name
        );
        return rejected(game_id, Some(app_id), root_text, message, false);
    };

    let steam_api_dll = profile.steam_api_subpath.unwrap_or_else(|| if STEAM_32_BIT_GAMES.contains(&game_id) { STEAM_API_DLL_32 } else { STEAM_API_DLL_64 });
    let steam_api_present = source_vfs::is_file(&root_dir.join(steam_api_dll));
    let library_dir = steam_library_dir_for_install(&root_dir);
    let manifest_candidates = |id: u32| -> Vec<PathBuf> {
        let manifest_name = format!("appmanifest_{id}.acf");
        library_dir.iter().flat_map(|library| {
            [
                library.join("steamapps").join(&manifest_name),
                library.join("steamapps").join("common").join(&manifest_name),
            ]
        }).collect()
    };
    let present = |id: u32| manifest_candidates(id).into_iter().filter(|p| source_vfs::is_file(p)).collect::<Vec<_>>();
    // An edition id (e.g. FNV PCR) wins when its manifest points at this folder, then when it merely exists.
    let app_id = steam_app_ids(profile)
        .find(|&id| present(id).iter().any(|p| appmanifest_matches_install(p, id, &root_dir)))
        .or_else(|| steam_app_ids(profile).find(|&id| !present(id).is_empty()))
        .unwrap_or(app_id);
    let manifest_candidates = manifest_candidates(app_id);
    let present_manifests: Vec<&PathBuf> = manifest_candidates.iter().filter(|p| source_vfs::is_file(p)).collect();
    let matching_manifest = present_manifests
        .iter()
        .find(|path| appmanifest_matches_install(path, app_id, &root_dir))
        .copied();
    let appmanifest_present = !present_manifests.is_empty();
    let appmanifest_matches = matching_manifest.is_some();
    let manifest_path = matching_manifest
        .or_else(|| present_manifests.first().copied())
        .or_else(|| manifest_candidates.first());

    let display = profile.display_name;
    let message = if library_dir.is_none() {
        format!(r"{display} must be installed under a Steam library steamapps\common folder.")
    } else if !steam_api_present {
        format!("{display} install is missing {steam_api_dll}.")
    } else if !appmanifest_present {
        format!("Steam app manifest appmanifest_{app_id}.acf was not found.")
    } else if !appmanifest_matches {
        match manifest_path.and_then(|path| appmanifest_install_root(path, app_id)) {
            Some(manifest_root) => format!(
                "Steam app manifest expects {display} at:\n{}\nSelected folder:\n{}",
                path_text(&manifest_root),
                path_text(&root_dir)
            ),
            None => format!("Steam app manifest does not match the selected {display} folder."),
        }
    } else {
        format!("{display} Steam install verified.")
    };

    SteamInstallResult {
        ok: library_dir.is_some() && steam_api_present && appmanifest_present && appmanifest_matches,
        game_id: game_id.to_string(),
        app_id: Some(app_id),
        root_dir: path_text(&root_dir),
        local_install_valid: true,
        steam_layout_valid: library_dir.is_some(),
        steam_api_present,
        appmanifest_present,
        appmanifest_matches,
        steam_library_dir: library_dir.as_deref().map(path_text).unwrap_or_default(),
        appmanifest_path: manifest_path.map(|p| path_text(p)).unwrap_or_default(),
        message,
    }
}

fn component_text(component: Component<'_>) -> String {
    component.as_os_str().to_string_lossy().into_owned()
}

/// The library holding the install: everything before a `steamapps/common/<game>` tail.
fn steam_library_dir_for_install(root_dir: &Path) -> Option<PathBuf> {
    let parts: Vec<Component<'_>> = root_dir.components().collect();
    let lowered: Vec<String> = parts.iter().map(|c| component_text(*c).to_lowercase()).collect();
    let index = (0..lowered.len().saturating_sub(2))
        .find(|&i| lowered[i] == "steamapps" && lowered[i + 1] == "common")?;
    Some(if index == 0 { PathBuf::from(".") } else { parts[..index].iter().collect() })
}

fn appmanifest_matches_install(manifest_path: &Path, app_id: u32, root_dir: &Path) -> bool {
    let Some(manifest_root) = appmanifest_install_root(manifest_path, app_id) else {
        return false;
    };
    let name_of = |path: &Path| {
        path.file_name().map(|n| normalized_install_dir_name(&n.to_string_lossy())).unwrap_or_default()
    };
    let (selected, expected) = (name_of(root_dir), name_of(&manifest_root));
    same_path(root_dir, &manifest_root) || (!selected.is_empty() && selected == expected)
}

pub(crate) fn appmanifest_install_root(manifest_path: &Path, app_id: u32) -> Option<PathBuf> {
    let bytes = source_vfs::read(manifest_path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let manifest_app_id = acf_value(&text, "appid");
    let install_dir = acf_value(&text, "installdir");
    if manifest_app_id != app_id.to_string() || install_dir.is_empty() {
        return None;
    }
    let parent = manifest_path.parent()?;
    let in_common = parent
        .file_name()
        .is_some_and(|n| n.to_string_lossy().to_lowercase() == "common");
    let steamapps_dir = if in_common { parent.parent()? } else { parent };
    Some(steamapps_dir.join("common").join(install_dir))
}

/// First `"key"  "value"` pair, key matched case-insensitively (`"key"\s+"([^"]*)"`).
fn acf_value(text: &str, key: &str) -> String {
    let needle = format!("\"{}\"", key.to_ascii_lowercase());
    let folded = text.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = folded[from..].find(&needle) {
        let after = from + found + needle.len();
        let rest = &text[after..];
        let trimmed = rest.trim_start_matches(char::is_whitespace);
        if trimmed.len() < rest.len()
            && let Some(value) = trimmed.strip_prefix('"')
                && let Some(end) = value.find('"') {
                    return value[..end].to_string();
                }
        from = after;
    }
    String::new()
}

fn same_path(left: &Path, right: &Path) -> bool {
    if let (Ok(l), Ok(r)) = (std::fs::canonicalize(left), std::fs::canonicalize(right))
        && l == r {
            return true;
        }
    let norm = |p: &Path| {
        let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
        let text = abs.to_string_lossy().replace('/', "\\");
        if cfg!(windows) { text.to_lowercase() } else { text }
    };
    norm(left) == norm(right)
}

fn normalized_install_dir_name(value: &str) -> String {
    value.to_lowercase().chars().filter(|c| matches!(c, 'a'..='z' | '0'..='9')).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn steam_root(base: &Path, folder: &str, exe: &str, archive: &str, dll: Option<&str>) -> PathBuf {
        let root = base.join("SteamLibrary").join("steamapps").join("common").join(folder);
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join(exe), b"exe").unwrap();
        fs::write(root.join("Data").join(archive), b"x").unwrap();
        if let Some(dll) = dll {
            fs::write(root.join(dll), b"dll").unwrap();
        }
        root
    }

    fn fo4_root(base: &Path, with_api: bool) -> PathBuf {
        steam_root(base, "Fallout 4", "Fallout4.exe", "Fallout4 - Main.ba2", with_api.then_some("steam_api64.dll"))
    }

    fn write_manifest(root: &Path, app_id: u32, installdir: &str, in_common: bool) -> PathBuf {
        let dir = if in_common { root.parent().unwrap() } else { root.parent().unwrap().parent().unwrap() };
        let path = dir.join(format!("appmanifest_{app_id}.acf"));
        fs::write(
            &path,
            format!("\"AppState\"\n{{\n    \"appid\"        \"{app_id}\"\n    \"installdir\"   \"{installdir}\"\n}}"),
        )
        .unwrap();
        path
    }

    fn text(path: &Path) -> String {
        path_text(path)
    }

    #[test]
    fn accepts_matching_steam_library_install() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fo4_root(tmp.path(), true);
        let manifest = write_manifest(&root, 377160, "Fallout 4", false);

        let result = validate_steam_install_for_game("fo4", &text(&root));

        assert_eq!(
            result,
            SteamInstallResult {
                ok: true,
                game_id: "fo4".into(),
                app_id: Some(377160),
                root_dir: text(&root),
                local_install_valid: true,
                steam_layout_valid: true,
                steam_api_present: true,
                appmanifest_present: true,
                appmanifest_matches: true,
                steam_library_dir: text(&tmp.path().join("SteamLibrary")),
                appmanifest_path: text(&manifest),
                message: "Fallout 4 Steam install verified.".into(),
            }
        );
    }

    #[test]
    fn accepts_manifest_variants() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fo4_root(tmp.path(), true);
        let manifest = write_manifest(&root, 377160, "Fallout 4", true);
        let result = validate_steam_install_for_game("fo4", &text(&root));
        assert!(result.ok && result.appmanifest_path == text(&manifest));

        let case = tmp.path().join("data-dir-case");
        let data_root = fo4_root(&case, true);
        write_manifest(&data_root, 377160, "Fallout 4", false);
        let result = validate_steam_install_for_game("fo4", &text(&data_root.join("Data")));
        assert!(result.ok);
        assert_eq!(result.root_dir, text(&data_root));

        // A folder spelled differently from installdir still matches on the normalised name.
        let case = tmp.path().join("spacing-case");
        let root = fo4_root(&case, true);
        let renamed = root.with_file_name("Fallout4");
        fs::rename(&root, &renamed).unwrap();
        write_manifest(&renamed, 377160, "Fallout 4", false);
        fs::create_dir_all(renamed.with_file_name("Fallout 4")).unwrap();
        let result = validate_steam_install_for_game("fo4", &text(&renamed));
        assert!(result.ok && result.appmanifest_matches);
    }

    #[test]
    fn accepts_other_games() {
        let cases = [
            ("fo76", "Fallout76", "Fallout76.exe", "SeventySix - Startup.ba2", "steam_api64.dll", 1151340),
            ("fnv", "Fallout New Vegas", "FalloutNV.exe", "Fallout - Meshes.bsa", "steam_api.dll", 22380),
            ("fo3", "Fallout 3 GOTY", "Fallout3.exe", "Fallout - Meshes.bsa", "steam_api.dll", 22370),
            ("fnv", "Fallout New Vegas enplczru", "FalloutNV.exe", "Fallout - Meshes.bsa", "steam_api.dll", 22490),
            ("fo3", "Fallout 3", "Fallout3.exe", "Fallout - Meshes.bsa", "steam_api.dll", 22300),
        ];
        for (game, folder, exe, archive, dll, app_id) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let root = steam_root(tmp.path(), folder, exe, archive, Some(dll));
            let manifest = write_manifest(&root, app_id, folder, false);
            let result = validate_steam_install_for_game(game, &text(&root));
            assert!(result.ok && result.steam_api_present, "{game}");
            assert_eq!(result.app_id, Some(app_id));
            assert_eq!(result.appmanifest_path, text(&manifest));
        }
    }

    #[test]
    fn rejects_invalid_installs() {
        let tmp = tempfile::tempdir().unwrap();

        let plain = tmp.path().join("plain").join("Fallout 4");
        fs::create_dir_all(plain.join("Data")).unwrap();
        fs::write(plain.join("Fallout4.exe"), b"x").unwrap();
        fs::write(plain.join("steam_api64.dll"), b"x").unwrap();
        fs::write(plain.join("Data").join("Fallout4 - Main.ba2"), b"x").unwrap();
        let r = validate_steam_install_for_game("fo4", &text(&plain));
        assert!(!r.ok && !r.steam_layout_valid && r.message.contains(r"steamapps\common"));

        let root = fo4_root(&tmp.path().join("no-api"), false);
        write_manifest(&root, 377160, "Fallout 4", false);
        let r = validate_steam_install_for_game("fo4", &text(&root));
        assert!(!r.ok && !r.steam_api_present);
        assert_eq!(r.message, "Fallout 4 install is missing steam_api64.dll.");

        let root = fo4_root(&tmp.path().join("no-manifest"), true);
        let r = validate_steam_install_for_game("fo4", &text(&root));
        assert!(!r.ok && !r.appmanifest_present);
        assert_eq!(r.message, "Steam app manifest appmanifest_377160.acf was not found.");

        let root = fo4_root(&tmp.path().join("other"), true);
        write_manifest(&root, 377160, "Other Folder", false);
        let r = validate_steam_install_for_game("fo4", &text(&root));
        assert!(!r.ok && r.appmanifest_present && !r.appmanifest_matches);
        let expected_root = root.parent().unwrap().join("Other Folder");
        assert_eq!(
            r.message,
            format!(
                "Steam app manifest expects Fallout 4 at:\n{}\nSelected folder:\n{}",
                text(&expected_root),
                text(&root)
            )
        );

        let r = validate_steam_install_for_game("fo4", &text(&tmp.path().join("Fallout 4")));
        assert!(!r.ok && !r.local_install_valid);
        assert!(r.message.contains("install is invalid"));
    }

    #[test]
    fn acf_values_are_case_insensitive_keys() {
        assert_eq!(acf_value("\"AppID\"\t\t\"12\"\n\"installdir\" \"Some Game\"", "appid"), "12");
        assert_eq!(acf_value("\"appid\"\"12\"", "appid"), "");
    }
}
