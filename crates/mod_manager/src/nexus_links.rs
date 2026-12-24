use crate::db::records;
use crate::error::{Error, Result};
use crate::nexus::{GAMES, game_domain, mod_identity};
use crate::nexus_state::identifier;
use rusqlite::{Connection, params};
use serde_json::json;

fn profile_game(connection: &Connection, profile: &str) -> Result<String> {
    let rows = records(connection, "SELECT files FROM profiles WHERE id=?", [profile])?;
    let row = rows
        .first()
        .ok_or_else(|| Error::invalid("Select an existing local game profile."))?;
    let files: serde_json::Value =
        serde_json::from_str(row["files"].as_str().unwrap_or("{}")).unwrap_or_default();
    let game = game_domain(files["_modbox_game"].as_str().unwrap_or(""));
    if !GAMES.contains(&game.as_str()) {
        return Err(Error::invalid("This profile has no known Nexus game page."));
    }
    Ok(game)
}

pub fn game_page(connection: &Connection, profile: &str) -> Result<String> {
    Ok(format!(
        "https://www.nexusmods.com/{}",
        profile_game(connection, profile)?
    ))
}

pub fn mod_page(connection: &Connection, profile: &str, mod_id: &str) -> Result<String> {
    let rows = records(
        connection,
        "SELECT m.nexus_game,m.nexus_mod_id FROM mods m JOIN entries e ON e.mod_id=m.id WHERE e.profile_id=? AND m.id=?",
        params![profile, mod_id],
    )?;
    let unknown = || Error::invalid("Selected mod has no known Nexus mod identity.");
    let row = rows.first().ok_or_else(unknown)?;
    let id = row["nexus_mod_id"]
        .as_u64()
        .filter(|v| *v > 0 && *v < 10_000_000_000)
        .ok_or_else(unknown)?;
    let raw = row["nexus_game"].as_str().unwrap_or("");
    let domain = if raw.is_empty() {
        profile_game(connection, profile)?
    } else {
        game_domain(raw)
    };
    if !GAMES.contains(&domain.as_str()) {
        return Err(Error::invalid("Selected mod has no known Nexus game identity."));
    }
    Ok(format!("https://www.nexusmods.com/{domain}/mods/{id}"))
}

pub fn file_page(game: &str, mod_id: u64, file_id: u64) -> Result<String> {
    mod_identity(game, &json!(mod_id))?;
    let file_id = identifier(&json!(file_id))?;
    Ok(format!(
        "https://www.nexusmods.com/{game}/mods/{mod_id}?tab=files&file_id={file_id}"
    ))
}

/// Opens `url` in the default browser; false when the shell refused.
pub fn shell_open(url: &str) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(Some(0)).collect() };
        let (verb, url) = (wide("open"), wide(url));
        // ShellExecuteW reports success with a value above 32.
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                url.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        result as usize > 32
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        false
    }
}

pub fn browse(url: &str, open: &dyn Fn(&str) -> bool) -> Result<()> {
    if open(url) {
        Ok(())
    } else {
        Err(Error::invalid(
            "The default browser did not accept this Nexus page.",
        ))
    }
}

pub fn open_game(connection: &Connection, profile: &str, open: &dyn Fn(&str) -> bool) -> Result<()> {
    browse(&game_page(connection, profile)?, open)
}

pub fn open_mod(
    connection: &Connection,
    profile: &str,
    mod_id: &str,
    open: &dyn Fn(&str) -> bool,
) -> Result<()> {
    browse(&mod_page(connection, profile, mod_id)?, open)
}
