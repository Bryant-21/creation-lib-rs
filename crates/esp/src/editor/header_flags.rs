//! TES4 header flag toggles (port of `editor/header_flags.py`): master / localized / light (ESL) / medium / update.

use serde_json::json;

use crate::error::EspResult;
use crate::plugin_api::Plugin;

pub const FLAG_MASTER: u32 = 0x0000_0001;
pub const FLAG_LOCALIZED: u32 = 0x0000_0080;
pub const FLAG_LIGHT: u32 = 0x0000_0200;
pub const FLAG_MEDIUM: u32 = 0x0000_0400;
pub const FLAG_UPDATE: u32 = 0x0000_1000;

pub fn get_flags(plugin: &Plugin) -> EspResult<u32> {
    Ok(plugin.header()?.flags)
}

fn set_bit(plugin: &Plugin, bit: u32, on: bool) -> EspResult<()> {
    let flags = get_flags(plugin)?;
    let new = if on { flags | bit } else { flags & !bit };
    if new != flags {
        plugin.set_header_field("flags", &json!(new))?;
    }
    Ok(())
}

pub fn set_master(plugin: &Plugin, on: bool) -> EspResult<()> {
    set_bit(plugin, FLAG_MASTER, on)
}

pub fn set_light(plugin: &Plugin, on: bool) -> EspResult<()> {
    set_bit(plugin, FLAG_LIGHT, on)
}

/// Alias of [`set_light`]: modders say "ESL flag", xEdit says "Light".
pub fn set_esl(plugin: &Plugin, on: bool) -> EspResult<()> {
    set_light(plugin, on)
}

pub fn set_medium(plugin: &Plugin, on: bool) -> EspResult<()> {
    set_bit(plugin, FLAG_MEDIUM, on)
}

pub fn set_update(plugin: &Plugin, on: bool) -> EspResult<()> {
    set_bit(plugin, FLAG_UPDATE, on)
}

pub fn set_localized(plugin: &Plugin, on: bool) -> EspResult<()> {
    set_bit(plugin, FLAG_LOCALIZED, on)
}

pub fn is_light(plugin: &Plugin) -> EspResult<bool> {
    Ok(get_flags(plugin)? & FLAG_LIGHT != 0)
}

pub fn is_medium(plugin: &Plugin) -> EspResult<bool> {
    Ok(get_flags(plugin)? & FLAG_MEDIUM != 0)
}

pub fn is_master(plugin: &Plugin) -> EspResult<bool> {
    Ok(get_flags(plugin)? & FLAG_MASTER != 0)
}

pub fn is_localized(plugin: &Plugin) -> EspResult<bool> {
    Ok(get_flags(plugin)? & FLAG_LOCALIZED != 0)
}
