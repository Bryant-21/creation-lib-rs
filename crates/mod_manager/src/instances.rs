use crate::encoding;
use crate::error::{Error, Result};
use crate::executables::{Executable, definition, local_mod_target, resolve, text};
use crate::fs::reject_links;
use crate::op::Op;
use crate::profile_state::{read_text, validate_ini};
use crate::text::fold;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Game {
    pub id: String,
    pub name: String,
    pub binary: String,
    pub extender: String,
    pub ini_names: Vec<String>,
    pub native: bool,
}

pub fn games() -> Vec<Game> {
    [
        (
            "fo4",
            "Fallout 4",
            "Fallout4.exe",
            "f4se_loader.exe",
            vec!["Fallout4.ini", "Fallout4Prefs.ini", "Fallout4Custom.ini"],
        ),
        (
            "skyrimse",
            "Skyrim Special Edition",
            "SkyrimSE.exe",
            "skse64_loader.exe",
            vec!["Skyrim.ini", "SkyrimPrefs.ini"],
        ),
        (
            "skyrim",
            "Skyrim",
            "TESV.exe",
            "skse_loader.exe",
            vec!["Skyrim.ini", "SkyrimPrefs.ini"],
        ),
        (
            "fnv",
            "Fallout New Vegas",
            "FalloutNV.exe",
            "nvse_loader.exe",
            vec!["Fallout.ini", "FalloutPrefs.ini"],
        ),
        (
            "fo3",
            "Fallout 3",
            "Fallout3.exe",
            "fose_loader.exe",
            vec!["Fallout.ini", "FalloutPrefs.ini"],
        ),
        (
            "starfield",
            "Starfield",
            "Starfield.exe",
            "sfse_loader.exe",
            vec!["Starfield.ini", "StarfieldPrefs.ini", "StarfieldCustom.ini"],
        ),
    ]
    .into_iter()
    .map(|(id, name, binary, extender, inis)| Game {
        id: id.into(),
        name: name.into(),
        binary: binary.into(),
        extender: extender.into(),
        ini_names: inis.into_iter().map(String::from).collect(),
        native: matches!(id, "fo4" | "starfield"),
    })
    .collect()
}

pub fn game(id: &str) -> Result<Game> {
    games()
        .into_iter()
        .find(|v| v.id == id)
        .ok_or_else(|| Error::invalid("Choose a supported game for this instance."))
}

pub fn validate_root(id: &str, root: &Path, library: &Path) -> Result<(Game, PathBuf)> {
    let game = game(id)?;
    if !root.is_absolute()
        || ["\\\\", "//"]
            .iter()
            .any(|prefix| root.to_string_lossy().starts_with(prefix))
    {
        return Err(Error::invalid(
            "Choose an absolute local game installation directory.",
        ));
    }
    reject_links(root)?;
    if !local_mod_target(root)? {
        return Err(Error::invalid(
            "Choose a game installation on an ordinary local drive.",
        ));
    }
    let owned = std::path::absolute(library)?;
    reject_links(&owned)?;
    let root = resolve(root)?;
    let owned = resolve(&owned)?;
    if root.starts_with(&owned) || owned.starts_with(&root) {
        return Err(Error::invalid(
            "The manager library must be separate from the game installation.",
        ));
    }
    let binary = root.join(&game.binary);
    let data = root.join("Data");
    reject_links(&binary)?;
    reject_links(&data)?;
    if !binary.is_file() || !data.is_dir() {
        return Err(Error::invalid(format!(
            "Select the folder containing {} and Data.",
            game.binary
        )));
    }
    Ok((game, root))
}

/// The game executable and, when installed, its script-extender loader in `path`.
pub fn detected(game: &Game, path: &Path) -> Result<Vec<Executable>> {
    let mut executables = vec![definition(Executable {
        title: game.name.clone(),
        binary: path.join(&game.binary).to_string_lossy().into(),
        working_directory: path.to_string_lossy().into(),
        ..Default::default()
    })?];
    let extender = path.join(&game.extender);
    if !game.extender.is_empty() && extender.is_file() {
        reject_links(&extender)?;
        let title = extender
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .to_uppercase();
        executables.push(definition(Executable {
            title: title.strip_suffix("_LOADER").unwrap_or(&title).into(),
            binary: extender.to_string_lossy().into(),
            working_directory: path.to_string_lossy().into(),
            ..Default::default()
        })?);
    }
    Ok(executables)
}

/// Creates (or finds) the standalone instance and its first profile; returns the profile id.
pub fn create(
    connection: &Connection,
    library: &Path,
    id: &str,
    root: &Path,
    name: &str,
    op: &Op,
) -> Result<String> {
    let (game, path) = validate_root(id, root, library)?;
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 200 || name.chars().any(|c| c < ' ') {
        return Err(Error::invalid(
            "Give the initial profile a short name without control characters.",
        ));
    }
    let executables = detected(&game, &path)?;
    op.check()?;
    crate::db::begin_immediate(connection)?;
    let mut instance_id = String::new();
    let instances = crate::db::records(connection, "SELECT id,configuration FROM instances", [])?;
    for instance in instances {
        let existing = encoding::parse_json(text(&instance, "configuration"))?;
        if existing["kind"] == "standalone"
            && existing["game"]["id"] == id
            && fold(text(&existing["game"], "gamepath")) == fold(&path.to_string_lossy())
        {
            let profiles = crate::db::records(
                connection,
                "SELECT id FROM profiles WHERE json_extract(files,'$._modbox_instance_id')=? ORDER BY name COLLATE NOCASE,id",
                [text(&instance, "id")],
            )?;
            if let Some(profile) = profiles.first() {
                return Ok(text(profile, "id").into());
            }
            instance_id = text(&instance, "id").into();
            break;
        }
    }
    if instance_id.is_empty() {
        instance_id = uuid::Uuid::new_v4().simple().to_string();
    }
    let profile_id = uuid::Uuid::new_v4().simple().to_string();
    let configuration = json!({"kind":"standalone","game":{"id":id,"name":game.name,"gamepath":path},"paths":{"mods":library.join("mods"),"downloads":library.join("downloads")}});
    let mut files = json!({"_modbox_instance_id":instance_id,"_modbox_game":game.name,"plugins.txt":"","loadorder.txt":"","lockedorder.txt":"","_modbox_minimal_inis":encoding::encode(&json!(game.ini_names),true,true)});
    for ini in &game.ini_names {
        files[ini] = json!("[General]\n");
    }
    let mut minimal = game.ini_names.clone();
    if id == "fo4" {
        let default = path.join("Fallout4_default.ini");
        reject_links(&default)?;
        if default.is_file() {
            let text = read_text(&default, 2 * 1024 * 1024)?;
            validate_ini("Fallout4.ini", &text)?;
            files["Fallout4.ini"] = json!(text);
            minimal.retain(|v| v != "Fallout4.ini");
        }
    }
    // Loose files outside Strings\ only load with archive invalidation on.
    if let Some(custom) = game.ini_names.iter().find(|v| v.ends_with("Custom.ini")) {
        files[custom] = json!("[Archive]\nbInvalidateOlderFiles=1\nsResourceDataDirsFinal=\n");
        minimal.retain(|v| v != custom);
    }
    files["_modbox_minimal_inis"] = json!(encoding::encode(&json!(minimal), true, true));
    connection.execute(
        "INSERT OR IGNORE INTO instances VALUES (?,?,?)",
        params![
            instance_id,
            "",
            encoding::encode(&configuration, true, true)
        ],
    )?;
    connection.execute(
        "INSERT INTO profiles VALUES (?,?,?,?)",
        params![profile_id, name, "", encoding::encode(&files, true, true)],
    )?;
    if crate::db::records(
        connection,
        "SELECT 1 FROM executables WHERE instance_id=?",
        [&instance_id],
    )?
    .is_empty()
    {
        for mut item in executables {
            item.instance_id = instance_id.clone();
            connection.execute(
                "INSERT INTO executables VALUES (?,?,?,0)",
                params![
                    item.id,
                    instance_id,
                    encoding::encode(&item.json(), true, true)
                ],
            )?;
        }
    }
    op.check()?;
    Ok(profile_id)
}
