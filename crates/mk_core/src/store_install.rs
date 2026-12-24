//! Store-agnostic install verification (Steam or GOG) for release workflows.
//! Only those two stores are known.

use std::path::Path;

use crate::game_profiles;
use crate::gog_install::{GogInstallResult, validate_gog_install_for_game};
use crate::steam_install::{SteamInstallResult, validate_steam_install_for_game};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreInstallResult {
    pub ok: bool,
    pub game_id: String,
    /// `"steam"`, `"gog"`, or empty when neither store verified the install.
    pub store: String,
    pub root_dir: String,
    pub local_install_valid: bool,
    pub message: String,
    pub steam: SteamInstallResult,
    pub gog: GogInstallResult,
}

/// Written by BACUP into a game folder it downloaded from Steam once every depot verified; the QR sign-in that
/// fetched it proved the account owns the game.
pub const STEAM_DOWNLOAD_MARKER: &str = ".bacup_steam/install.json";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SteamDownload {
    pub app_id: u32,
    /// e.g. "Steam download: latest, build 21234567 (2026-12-01)".
    pub label: String,
    /// The current Steam version when it was downloaded; older versions are not officially supported.
    #[serde(default)]
    pub latest: bool,
}

pub fn steam_download(root: &Path) -> Option<SteamDownload> {
    serde_json::from_str(&std::fs::read_to_string(root.join(STEAM_DOWNLOAD_MARKER)).ok()?).ok()
}

pub fn write_steam_download(root: &Path, download: &SteamDownload) -> std::io::Result<()> {
    let path = root.join(STEAM_DOWNLOAD_MARKER);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(download)?)
}

/// Accept the install if either Steam or GOG ownership can be verified, or it is a finished BACUP Steam download.
pub fn validate_store_install_for_game(game_id: &str, root_or_data_dir: &str) -> StoreInstallResult {
    let steam = validate_steam_install_for_game(game_id, root_or_data_dir);
    if steam.ok {
        let message = steam.message.clone();
        return result(game_id, "steam", message, steam, None);
    }
    if steam.local_install_valid
        && let Some(download) = steam_download(Path::new(&steam.root_dir)).filter(|d| Some(d.app_id) == steam.app_id)
    {
        return result(game_id, "steam", download.label, steam, None);
    }

    let gog = validate_gog_install_for_game(game_id, root_or_data_dir);
    if gog.ok {
        let message = gog.message.clone();
        return result(game_id, "gog", message, steam, Some(gog));
    }

    // A folder that is not the game at all is the more useful thing to say, and both validators agree on it.
    if !steam.local_install_valid {
        let message = steam.message.clone();
        return result(game_id, "", message, steam, Some(gog));
    }

    let display_name = game_profiles::get_profile(game_id).map_or(game_id, |p| p.display_name);
    let message = format!(
        "{display_name} was not recognized as a Steam or GOG install.\nSteam: {}\nGOG: {}",
        steam.message, gog.message
    );
    result(game_id, "", message, steam, Some(gog))
}

fn result(
    game_id: &str,
    store: &str,
    message: String,
    steam: SteamInstallResult,
    gog: Option<GogInstallResult>,
) -> StoreInstallResult {
    let gog = gog.unwrap_or_else(|| GogInstallResult {
        game_id: game_id.to_string(),
        root_dir: steam.root_dir.clone(),
        message: "GOG verification not attempted.".into(),
        ..Default::default()
    });
    StoreInstallResult {
        ok: !store.is_empty(),
        game_id: game_id.to_string(),
        store: store.to_string(),
        root_dir: steam.root_dir.clone(),
        local_install_valid: steam.local_install_valid,
        message,
        steam,
        gog,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn steam_fo4_root(base: &Path) -> PathBuf {
        let root = base.join("SteamLibrary").join("steamapps").join("common").join("Fallout 4");
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join("Fallout4.exe"), b"exe").unwrap();
        fs::write(root.join("steam_api64.dll"), b"dll").unwrap();
        fs::write(root.join("Data").join("Fallout4 - Main.ba2"), b"ba2").unwrap();
        fs::write(
            root.parent().unwrap().parent().unwrap().join("appmanifest_377160.acf"),
            "\"AppState\"\n{\n    \"appid\"        \"377160\"\n    \"installdir\"   \"Fallout 4\"\n}",
        )
        .unwrap();
        root
    }

    fn gog_fo4_root(base: &Path) -> PathBuf {
        let root = base.join("GOG Games").join("Fallout 4");
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join("Fallout4.exe"), b"exe").unwrap();
        fs::write(root.join("Data").join("Fallout4 - Main.ba2"), b"ba2").unwrap();
        fs::write(
            root.join("goggame-1998527297.info"),
            r#"{"gameId": "1998527297", "playTasks": [{"path": "Fallout4.exe", "type": "FileTask"}]}"#,
        )
        .unwrap();
        root
    }

    fn plain_fo4_root(root: &Path) {
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join("Fallout4.exe"), b"exe").unwrap();
        fs::write(root.join("Data").join("Fallout4 - Main.ba2"), b"ba2").unwrap();
    }

    #[test]
    fn accepts_steam_and_gog_installs() {
        let tmp = tempfile::tempdir().unwrap();
        let steam = validate_store_install_for_game("fo4", steam_fo4_root(tmp.path()).to_str().unwrap());
        assert!(steam.ok);
        assert_eq!(steam.store, "steam");
        assert_eq!(steam.message, "Fallout 4 Steam install verified.");
        assert_eq!(steam.gog.message, "GOG verification not attempted.");

        let gog = validate_store_install_for_game("fo4", gog_fo4_root(&tmp.path().join("gog")).to_str().unwrap());
        assert!(gog.ok);
        assert_eq!(gog.store, "gog");
        assert_eq!(gog.message, "Fallout 4 GOG install verified.");
        assert_eq!(gog.gog.product_id, "1998527297");
    }

    #[test]
    fn rejects_neither_store_and_invalid_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Fallout 4");
        plain_fo4_root(&root);
        let r = validate_store_install_for_game("fo4", root.to_str().unwrap());
        assert!(!r.ok && r.store.is_empty() && r.local_install_valid);
        assert!(r.message.contains("was not recognized as a Steam or GOG install"));
        assert!(r.message.contains("Steam: ") && r.message.contains("GOG: "));

        let invalid = tmp.path().join("invalid-case").join("Fallout 4");
        let r = validate_store_install_for_game("fo4", invalid.to_str().unwrap());
        assert!(!r.ok && !r.local_install_valid);
        assert_eq!(r.message, "Fallout 4 install is invalid: executable or Data archives not found.");
        assert!(!r.message.contains("GOG: "));
    }

    #[test]
    fn a_finished_bacup_steam_download_counts_as_a_steam_install() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cache").join("games").join("fo76").join("21234567");
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join("Fallout76.exe"), b"exe").unwrap();
        fs::write(root.join("Data").join("SeventySix - Startup.ba2"), b"ba2").unwrap();
        let label = "Steam download (build 21234567, 2026-12-01)";
        write_steam_download(&root, &SteamDownload { app_id: 377160, label: label.into(), latest: true }).unwrap();
        assert!(!validate_store_install_for_game("fo76", root.to_str().unwrap()).ok, "another game's marker");
        write_steam_download(&root, &SteamDownload { app_id: 1151340, label: label.into(), latest: true }).unwrap();
        let r = validate_store_install_for_game("fo76", root.join("Data").to_str().unwrap());
        assert!(r.ok, "{}", r.message);
        assert_eq!((r.store.as_str(), r.message.as_str()), ("steam", label));
        assert_eq!(steam_download(&root).unwrap().label, label);
        std::fs::write(root.join(STEAM_DOWNLOAD_MARKER), r#"{"app_id": 1151340, "label": "x"}"#).unwrap();
        assert!(!steam_download(&root).unwrap().latest, "markers without the flag read as older versions");
        fs::remove_file(root.join("Fallout76.exe")).unwrap();
        assert!(!validate_store_install_for_game("fo76", root.to_str().unwrap()).ok, "the files must still be there");
    }
}
