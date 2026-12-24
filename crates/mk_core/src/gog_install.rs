//! Local GOG-install checks for release workflows.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::game_profiles;
use crate::path_detector::{install_root_from_path, path_text, validate_game_path};

const INFO_GLOB: &str = "goggame-*.info";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GogInstallResult {
    pub ok: bool,
    pub game_id: String,
    pub root_dir: String,
    pub local_install_valid: bool,
    pub info_present: bool,
    pub info_parsed: bool,
    pub play_task_present: bool,
    pub product_id: String,
    pub info_path: String,
    pub message: String,
}

#[derive(Default)]
struct Rejection {
    local_install_valid: bool,
    info_present: bool,
    info_parsed: bool,
    product_id: String,
    info_path: String,
}

fn rejected(game_id: &str, root_dir: String, message: String, found: Rejection) -> GogInstallResult {
    GogInstallResult {
        ok: false,
        game_id: game_id.to_string(),
        root_dir,
        local_install_valid: found.local_install_valid,
        info_present: found.info_present,
        info_parsed: found.info_parsed,
        play_task_present: false,
        product_id: found.product_id,
        info_path: found.info_path,
        message,
    }
}

pub fn validate_gog_install_for_game(game_id: &str, root_or_data_dir: &str) -> GogInstallResult {
    let profile = game_profiles::get_profile(game_id);
    let root_dir = install_root_from_path(game_id, root_or_data_dir);
    let root_text = root_dir.as_deref().map_or_else(|| root_or_data_dir.to_string(), path_text);

    let Some(profile) = profile else {
        return rejected(game_id, root_text, "Unknown game profile.".into(), Rejection::default());
    };
    let display = profile.display_name;

    let valid_root = root_dir.filter(|root| validate_game_path(game_id, &path_text(root)));
    let Some(root_dir) = valid_root else {
        let message = format!("{display} install is invalid: executable or Data archives not found.");
        return rejected(game_id, root_text, message, Rejection::default());
    };

    let info_files = info_files(&root_dir);
    let Some(first_info) = info_files.first() else {
        let message = format!("No GOG {INFO_GLOB} manifest was found in the {display} folder.");
        return rejected(game_id, root_text, message, Rejection { local_install_valid: true, ..Default::default() });
    };

    let parsed: Vec<(&PathBuf, String)> = info_files
        .iter()
        .filter_map(|path| Some((path, product_id(path)?)))
        .collect();
    if parsed.is_empty() {
        let message = format!(
            "GOG manifest {} could not be read or has no gameId.",
            file_name(first_info)
        );
        let found = Rejection {
            local_install_valid: true,
            info_present: true,
            info_path: path_text(first_info),
            ..Default::default()
        };
        return rejected(game_id, root_text, message, found);
    }

    let launching = parsed.iter().find(|(path, _)| has_resolvable_play_task(path, &root_dir));
    let Some((info_path, product_id)) = launching else {
        let (info_path, product_id) = &parsed[0];
        let message = format!(
            "GOG manifest {} does not launch any executable present in the {display} folder.",
            file_name(info_path)
        );
        let found = Rejection {
            local_install_valid: true,
            info_present: true,
            info_parsed: true,
            product_id: product_id.clone(),
            info_path: path_text(info_path),
        };
        return rejected(game_id, root_text, message, found);
    };

    GogInstallResult {
        ok: true,
        game_id: game_id.to_string(),
        root_dir: root_text,
        local_install_valid: true,
        info_present: true,
        info_parsed: true,
        play_task_present: true,
        product_id: product_id.clone(),
        info_path: path_text(info_path),
        message: format!("{display} GOG install verified."),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `goggame-*.info` files in the install root, ordered like Windows `sorted(Path.glob(...))`.
fn info_files(root_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root_dir) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = file_name(path).to_lowercase();
            name.len() >= "goggame-.info".len() && name.starts_with("goggame-") && name.ends_with(".info")
        })
        .collect();
    files.sort_by_key(|path| file_name(path).to_lowercase());
    files
}

/// GOG writes these as UTF-8, occasionally with a BOM.
fn load_info(path: &Path) -> Option<serde_json::Map<String, Value>> {
    let bytes = source_vfs::read(path).ok()?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    match serde_json::from_str(&String::from_utf8_lossy(bytes)).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn product_id(path: &Path) -> Option<String> {
    let payload = load_info(path)?;
    let id = match payload.get("gameId")? {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) if !n.is_f64() => n.to_string(),
        _ => return None,
    };
    (!id.is_empty()).then_some(id)
}

fn has_resolvable_play_task(path: &Path, root_dir: &Path) -> bool {
    let Some(payload) = load_info(path) else { return false };
    let Some(Value::Array(tasks)) = payload.get("playTasks") else { return false };
    tasks.iter().any(|task| {
        let Some(rel) = task.get("path").and_then(Value::as_str).filter(|r| !r.trim().is_empty()) else {
            return false;
        };
        source_vfs::is_file(&root_dir.join(rel.replace('\\', "/").trim_start_matches('/')))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn gog_root(base: &Path) -> PathBuf {
        let root = base.join("GOG Games").join("Fallout 4");
        fs::create_dir_all(root.join("Data")).unwrap();
        fs::write(root.join("Fallout4.exe"), b"exe").unwrap();
        fs::write(root.join("Data").join("Fallout4 - Main.ba2"), b"ba2").unwrap();
        root
    }

    fn write_info(root: &Path, product_id: &str, play_task_path: Option<&str>) -> PathBuf {
        let mut payload = json!({"gameId": product_id, "name": "Fallout 4", "version": 1});
        if let Some(path) = play_task_path {
            payload["playTasks"] = json!([{"category": "game", "isPrimary": true, "name": "Fallout 4", "path": path, "type": "FileTask"}]);
        }
        let info = root.join(format!("goggame-{product_id}.info"));
        fs::write(&info, payload.to_string()).unwrap();
        info
    }

    #[test]
    fn accepts_manifest_with_matching_play_task_and_skips_dlc_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let root = gog_root(tmp.path());
        let info = write_info(&root, "1998527297", Some("Fallout4.exe"));
        let result = validate_gog_install_for_game("fo4", &path_text(&root));
        assert_eq!(
            result,
            GogInstallResult {
                ok: true,
                game_id: "fo4".into(),
                root_dir: path_text(&root),
                local_install_valid: true,
                info_present: true,
                info_parsed: true,
                play_task_present: true,
                product_id: "1998527297".into(),
                info_path: path_text(&info),
                message: "Fallout 4 GOG install verified.".into(),
            }
        );

        let dlc_root = gog_root(&tmp.path().join("dlc-case"));
        write_info(&dlc_root, "1000000001", None);
        let base_info = write_info(&dlc_root, "1998527297", Some("Fallout4.exe"));
        let result = validate_gog_install_for_game("fo4", &path_text(&dlc_root));
        assert!(result.ok);
        assert_eq!(result.info_path, path_text(&base_info));
        assert_eq!(result.product_id, "1998527297");
    }

    #[test]
    fn accepts_backslash_play_task_path_and_data_dir_input() {
        let tmp = tempfile::tempdir().unwrap();
        let root = gog_root(tmp.path());
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin").join("launcher.exe"), b"exe").unwrap();
        write_info(&root, "1998527297", Some(r"bin\launcher.exe"));
        assert!(validate_gog_install_for_game("fo4", &path_text(&root)).ok);

        let data_root = gog_root(&tmp.path().join("data-dir-case"));
        write_info(&data_root, "1998527297", Some("Fallout4.exe"));
        let result = validate_gog_install_for_game("fo4", &path_text(&data_root.join("Data")));
        assert!(result.ok);
        assert_eq!(result.root_dir, path_text(&data_root));
    }

    #[test]
    fn accepts_info_encoding_and_game_id_variants() {
        for bom in [false, true] {
            for game_id in [json!("1998527297"), json!(1998527297)] {
                let tmp = tempfile::tempdir().unwrap();
                let root = gog_root(tmp.path());
                let payload = json!({"gameId": game_id, "playTasks": [{"path": "Fallout4.exe", "type": "FileTask"}]});
                let mut bytes = if bom { b"\xEF\xBB\xBF".to_vec() } else { Vec::new() };
                bytes.extend(payload.to_string().into_bytes());
                fs::write(root.join("goggame-1998527297.info"), bytes).unwrap();
                let result = validate_gog_install_for_game("fo4", &path_text(&root));
                assert!(result.ok, "bom={bom}");
                assert_eq!(result.product_id, "1998527297");
            }
        }
    }

    #[test]
    fn rejects_missing_malformed_gameidless_and_non_launching_manifests() {
        let tmp = tempfile::tempdir().unwrap();

        let root = gog_root(&tmp.path().join("missing"));
        let r = validate_gog_install_for_game("fo4", &path_text(&root));
        assert!(!r.ok && !r.info_present && r.local_install_valid);
        assert_eq!(r.message, "No GOG goggame-*.info manifest was found in the Fallout 4 folder.");

        let root = gog_root(&tmp.path().join("malformed"));
        fs::write(root.join("goggame-1998527297.info"), "{not json").unwrap();
        let r = validate_gog_install_for_game("fo4", &path_text(&root));
        assert!(!r.ok && r.info_present && !r.info_parsed);
        assert!(r.message.contains("could not be read or has no gameId"));

        let root = gog_root(&tmp.path().join("no-id"));
        fs::write(root.join("goggame-1998527297.info"), json!({"name": "Fallout 4"}).to_string()).unwrap();
        let r = validate_gog_install_for_game("fo4", &path_text(&root));
        assert!(!r.ok && r.info_present && !r.info_parsed);

        let root = gog_root(&tmp.path().join("no-exe"));
        write_info(&root, "1998527297", Some("NotHere.exe"));
        let r = validate_gog_install_for_game("fo4", &path_text(&root));
        assert!(!r.ok && r.info_parsed && !r.play_task_present);
        assert_eq!(r.product_id, "1998527297");
        assert!(r.message.contains("does not launch any executable present in the Fallout 4 folder"));

        let r = validate_gog_install_for_game("fo4", &path_text(&tmp.path().join("invalid")));
        assert!(!r.ok && !r.local_install_valid);
        assert_eq!(r.message, "Fallout 4 install is invalid: executable or Data archives not found.");
    }
}
