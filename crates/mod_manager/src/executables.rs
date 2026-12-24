use crate::error::{Error, Result};
use crate::fs::{Fingerprint, fingerprint, reject_links, windows_arguments};
use crate::text::fold;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub use crate::text::field as text;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Executable {
    pub id: String,
    pub title: String,
    pub binary: String,
    pub arguments: String,
    pub working_directory: String,
    pub mode: String,
    pub instance_id: String,
    pub hidden: bool,
    pub steam_app_id: String,
}

impl Default for Executable {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            binary: String::new(),
            arguments: String::new(),
            working_directory: String::new(),
            mode: "profile".into(),
            instance_id: String::new(),
            hidden: false,
            steam_app_id: String::new(),
        }
    }
}

impl Executable {
    /// Open-data entry point: the stored/UI record must be an object of string fields.
    pub fn from_value(value: &Value) -> Result<Self> {
        if !value.is_object() {
            return Err(Error::invalid("Invalid executable definition."));
        }
        let mut result = Self::default();
        for (key, slot) in [
            ("id", &mut result.id),
            ("title", &mut result.title),
            ("binary", &mut result.binary),
            ("arguments", &mut result.arguments),
            ("working_directory", &mut result.working_directory),
            ("instance_id", &mut result.instance_id),
            ("steam_app_id", &mut result.steam_app_id),
        ] {
            match value.get(key) {
                None => {}
                Some(Value::String(text)) => *slot = text.clone(),
                Some(_) => return Err(Error::invalid("Executable text fields must be strings.")),
            }
        }
        if let Some(mode) = value.get("mode") {
            result.mode = mode.as_str().unwrap_or("").into();
        }
        result.hidden = value
            .get("hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(result)
    }

    /// Key-sorted JSON, the stored form.
    pub fn json(&self) -> Value {
        serde_json::to_value(self).expect("executable serializes")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchPlan {
    pub executable: Executable,
    pub argv: Vec<String>,
    pub cwd: String,
    pub signature: (u64, u64, u64, i64),
    pub profile_id: String,
    pub profile_name: String,
    pub runtime: String,
}

pub fn local_mod_target(path: &Path) -> Result<bool> {
    let path = std::path::absolute(path)?;
    if path.to_string_lossy().starts_with("\\\\") || path.parent().is_none() {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDriveTypeW(root: *const u16) -> u32;
        }
        let root = path.ancestors().last().unwrap();
        let root: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: `root` is NUL terminated.
        if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `pathlib.Path.resolve()` (non-strict): real path of the existing prefix, no `\\?\` form.
pub fn resolve(path: &Path) -> std::io::Result<PathBuf> {
    let resolved = if path.exists() {
        std::fs::canonicalize(path)?
    } else {
        let absolute = std::path::absolute(path)?;
        match (absolute.parent(), absolute.file_name()) {
            (Some(parent), Some(name)) => resolve(parent)?.join(name),
            _ => absolute,
        }
    };
    let text = resolved.to_string_lossy();
    Ok(if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        resolved
    })
}

pub fn launch_local_path(raw: &str, label: &str, directory: bool) -> Result<PathBuf> {
    let path: PathBuf = PathBuf::from(raw).components().collect();
    if raw.is_empty() || !path.is_absolute() || !local_mod_target(&path)? {
        return Err(Error::invalid(format!(
            "{label} must be an absolute path on a local drive."
        )));
    }
    reject_links(&path)?;
    let present = if directory {
        path.is_dir()
    } else {
        path.is_file()
    };
    if !present {
        return Err(Error::invalid(format!(
            "{label} is missing or is not a {}: {}",
            if directory { "directory" } else { "file" },
            path.display()
        )));
    }
    Ok(path)
}

/// The game a game executable or its script-extender loader runs; `None` for a tool.
pub fn binary_game(binary: &Path) -> Option<&'static str> {
    match fold(&binary.file_name().unwrap_or_default().to_string_lossy()).as_str() {
        "fallout4.exe" | "f4se_loader.exe" => Some("fo4"),
        "starfield.exe" | "sfse_loader.exe" => Some("starfield"),
        _ => None,
    }
}

pub fn game_binary(binary: &Path) -> bool {
    binary_game(binary).is_some()
}

/// The filespace DLL is injected as x64 only, so a tool must be an x64 image.
pub fn require_x64_tool(binary: &Path) -> Result<()> {
    if crate::pe_metadata::pe_machine(binary)? != 0x8664 {
        return Err(Error::invalid(
            "32-bit tools are not supported in the filespace yet; use the tool's 64-bit build (for example FO4Edit64 or the x64 BodySlide/Outfit Studio).",
        ));
    }
    Ok(())
}

pub fn file_signature(path: &Path) -> Result<(u64, u64, u64, i64)> {
    fingerprint(path).map(signature)
}

pub fn signature(stamp: Fingerprint) -> (u64, u64, u64, i64) {
    (stamp.device, stamp.index, stamp.size, stamp.mtime_ns as i64)
}

pub fn review(executable: Executable, profile_id: &str, profile_name: &str) -> Result<LaunchPlan> {
    let executable = definition(executable)?;
    let binary = launch_local_path(&executable.binary, "Executable", false)?;
    if binary
        .extension()
        .and_then(|v| v.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
        != Some("exe")
    {
        return Err(Error::invalid(
            "Select an .exe file. Scripts and shell command strings are not executable paths.",
        ));
    }
    let working = if executable.working_directory.is_empty() {
        binary.parent().unwrap().to_string_lossy().to_string()
    } else {
        executable.working_directory.clone()
    };
    let cwd = launch_local_path(&working, "Working directory", true)?;
    let mut argv = vec![binary.to_string_lossy().to_string()];
    argv.extend(windows_arguments(&executable.arguments)?);
    if argv
        .iter()
        .map(|arg| arg.chars().count() + 3)
        .sum::<usize>()
        > 32760
    {
        return Err(Error::invalid(
            "The resulting Windows command line exceeds its size limit.",
        ));
    }
    if executable.mode == "profile" {
        if profile_id.is_empty() {
            return Err(Error::invalid(
                "Select a mod profile before reviewing a modded launch.",
            ));
        }
        return Err(Error::invalid(
            "Modded launch needs a configured VFS runtime. Imported definitions are ready to edit, but Direct mode cannot expose the selected mod profile. See the runtime choices in the manager documentation.",
        ));
    }
    Ok(LaunchPlan {
        signature: file_signature(&binary)?,
        executable,
        argv,
        cwd: cwd.to_string_lossy().into_owned(),
        profile_id: profile_id.into(),
        profile_name: profile_name.into(),
        runtime: "direct".into(),
    })
}

pub fn validate_launch(plan: &LaunchPlan) -> Result<()> {
    if plan.runtime != "direct" || plan.executable.mode != "direct" {
        return Err(Error::invalid(
            "This runtime has no verified process adapter; launch was refused.",
        ));
    }
    if review(
        plan.executable.clone(),
        &plan.profile_id,
        &plan.profile_name,
    )? != *plan
    {
        return Err(Error::invalid(
            "Executable changed after review. Review it again before running.",
        ));
    }
    Ok(())
}

fn launch_environment(
    steam_app_id: &str,
    disabled: bool,
) -> Option<std::collections::BTreeMap<String, String>> {
    if steam_app_id.is_empty() && !disabled {
        return None;
    }
    let mut environment: std::collections::BTreeMap<_, _> = std::env::vars().collect();
    if !steam_app_id.is_empty() {
        environment.insert("SteamAppId".into(), steam_app_id.into());
        environment.insert("SteamGameId".into(), steam_app_id.into());
    }
    if disabled {
        environment.insert("FUSIONMCP_DISABLED".into(), "1".into());
    }
    Some(environment)
}

pub fn start(
    plan: &LaunchPlan,
    spawn: &dyn Fn(&mut std::process::Command) -> std::io::Result<std::process::Child>,
    disable_mcp: bool,
) -> Result<std::process::Child> {
    validate_launch(plan)?;
    let mut command = std::process::Command::new(&plan.argv[0]);
    command
        .args(&plan.argv[1..])
        .current_dir(&plan.cwd)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    if let Some(environment) = launch_environment(&plan.executable.steam_app_id, disable_mcp)
    {
        command.env_clear().envs(environment);
    }
    spawn(&mut command).map_err(|error| {
        Error::invalid(format!(
            "Could not start {}: {error}",
            plan.executable.title
        ))
    })
}

pub fn identity(value: &str) -> String {
    format!("{:x}", Sha256::digest(fold(value).as_bytes()))[..32].into()
}

pub fn definition(mut value: Executable) -> Result<Executable> {
    if value.id.is_empty() {
        value.id = uuid::Uuid::new_v4().simple().to_string();
    }
    let title = &value.title;
    if title.trim().is_empty() || title.chars().count() > 200 || title.chars().any(|c| c < ' ') {
        return Err(Error::invalid(
            "Give this executable a short title without control characters.",
        ));
    }
    if !matches!(value.mode.as_str(), "profile" | "direct") {
        return Err(Error::invalid("Choose a supported launch mode."));
    }
    let steam = &value.steam_app_id;
    if !steam.is_empty()
        && (steam.len() > 10
            || !matches!(steam.as_bytes()[0], b'1'..=b'9')
            || !steam.bytes().all(|c| c.is_ascii_digit()))
    {
        return Err(Error::invalid(
            "Steam application ID must be a positive numeric ID or empty.",
        ));
    }
    for text in [&value.binary, &value.arguments, &value.working_directory] {
        if text.chars().count() > 32760 || text.contains(['\0', '\n', '\r']) {
            return Err(Error::invalid(
                "Executable fields must fit one Windows command line without control characters.",
            ));
        }
    }
    let args = value.arguments.to_lowercase();
    if [
        "apikey",
        "api_key",
        "api-key",
        "password",
        "accesstoken",
        "access_token",
        "access-token",
        "nxm://",
    ]
    .iter()
    .any(|key| args.contains(key))
    {
        return Err(Error::invalid(
            "Credential-bearing arguments cannot be stored in executable definitions.",
        ));
    }
    value.title = value.title.trim().into();
    value.binary = value.binary.trim().into();
    value.working_directory = value.working_directory.trim().into();
    Ok(value)
}

pub fn imported(configuration: &Value, instance: &str) -> Vec<Executable> {
    let mut result = Vec::new();
    for item in configuration
        .get("executables")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let title = text(item, "title").trim();
        if title.is_empty()
            || ["binary", "arguments", "workingdirectory"]
                .iter()
                .any(|field| text(item, field).contains("[credential-bearing"))
        {
            continue;
        }
        let value = Executable {
            id: identity(&format!("{instance}/executable/{}", fold(title))),
            title: title.into(),
            binary: text(item, "binary").into(),
            arguments: text(item, "arguments").into(),
            working_directory: text(item, "workingdirectory").into(),
            instance_id: instance.into(),
            hidden: fold(text(item, "hide")) == "true",
            steam_app_id: text(item, "steamappid").into(),
            ..Default::default()
        };
        if let Ok(value) = definition(value) {
            result.push(value);
        }
    }
    result
}

pub fn import_into(connection: &Connection, configuration: &Value, instance: &str) -> Result<()> {
    for value in imported(configuration, instance).into_iter().chain(detected(connection, configuration, instance)?) {
        connection.execute(
            "INSERT OR IGNORE INTO executables(id,instance_id,configuration) VALUES (?,?,?)",
            params![value.id, instance, value.json().to_string()],
        )?;
    }
    Ok(())
}

fn binary_key(binary: &str) -> String {
    fold(&binary.replace('/', "\\"))
}

/// The instance game's own executable and loader when no definition (removed ones included) has
/// that binary yet, so a fresh MO2 import can launch at once.
fn detected(connection: &Connection, configuration: &Value, instance: &str) -> Result<Vec<Executable>> {
    let game = &configuration["game"];
    let name = fold(text(game, "gamename"));
    let Some(kind) = crate::instances::games()
        .into_iter()
        .find(|g| g.id == text(game, "id") || (!name.is_empty() && fold(&g.name) == name))
    else {
        return Ok(Vec::new());
    };
    let root = Path::new(text(game, "gamepath"));
    if !root.is_absolute() || !root.join(&kind.binary).is_file() {
        return Ok(Vec::new());
    }
    let known: Vec<String> = connection
        .prepare("SELECT configuration FROM executables WHERE instance_id=?")?
        .query_map([instance], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .map(|row| crate::encoding::parse_json(row).map(|v| binary_key(text(&v, "binary"))))
        .collect::<Result<_>>()?;
    let imported: Vec<String> = imported(configuration, instance).iter().map(|e| binary_key(&e.binary)).collect();
    Ok(crate::instances::detected(&kind, root)?
        .into_iter()
        .filter(|e| !known.contains(&binary_key(&e.binary)) && !imported.contains(&binary_key(&e.binary)))
        .map(|mut e| {
            e.id = identity(&format!("{instance}/executable/{}", fold(&e.title)));
            e.instance_id = instance.into();
            e
        })
        .collect())
}

pub fn migrate(connection: &Connection) -> Result<()> {
    let values = connection
        .prepare("SELECT id,configuration FROM instances")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (instance, configuration) in values {
        import_into(
            connection,
            &crate::encoding::parse_json(&configuration)?,
            &instance,
        )?;
    }
    Ok(())
}

pub fn records(connection: &Connection, instance: &str) -> Result<Vec<Executable>> {
    let rows = connection
        .prepare("SELECT configuration FROM executables WHERE removed=0 AND (instance_id='' OR instance_id=?) ORDER BY json_extract(configuration,'$.title') COLLATE NOCASE,id")?
        .query_map([instance], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.iter()
        .map(|row| Executable::from_value(&crate::encoding::parse_json(row)?))
        .collect()
}

pub fn save(connection: &Connection, value: Executable) -> Result<Executable> {
    let value = definition(value)?;
    connection.execute(
        "INSERT INTO executables VALUES (?,?,?,0) ON CONFLICT(id) DO UPDATE SET instance_id=excluded.instance_id,configuration=excluded.configuration,removed=0",
        params![value.id, value.instance_id, value.json().to_string()],
    )?;
    Ok(value)
}

pub fn remove(connection: &Connection, id: &str) -> Result<()> {
    connection.execute("UPDATE executables SET removed=1 WHERE id=?", [id])?;
    Ok(())
}
