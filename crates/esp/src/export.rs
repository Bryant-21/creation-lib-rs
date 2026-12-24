//! Plugin -> authoring YAML/JSON. Serde values in, text out.

use std::path::Path;

use crate::error::{EspError, EspResult};
use crate::plugin_runtime::{
    self, LocalizedStringsState, ParsedItem, ParsedRecord, parse_plugin_file,
};

const TES4_FLAG_LOCALIZED: u32 = 0x80;

pub use crate::plugin_runtime::{export_plugin_text, serialize_record_payload_to_json};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextFormat {
    #[default]
    Yaml,
    Json,
}

impl TextFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yaml => "yaml",
            Self::Json => "json",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExportOptions {
    pub game: Option<String>,
    pub format: TextFormat,
    /// `None` = all available cores (capped), `Some(1)` = serial.
    pub jobs: Option<usize>,
    pub skip_signatures: Vec<String>,
}

/// Writes the authoring directory (`plugin.yaml`, `records/<SIG>/*.yaml`, strings) for a plugin.
pub fn export_plugin_to_dir(
    plugin_path: &Path,
    out_dir: &Path,
    options: &ExportOptions,
) -> EspResult<()> {
    plugin_runtime::export_authoring_dir(
        &plugin_path.to_string_lossy(),
        &out_dir.to_string_lossy(),
        options.game.as_deref(),
        options.format.as_str(),
        options.jobs,
        Some(options.skip_signatures.clone()),
    )
}

/// Serializes one record, addressed by its file-order FormID, to the same
/// serde value that becomes `records/<SIG>/<name>.yaml`.
pub fn export_record(
    plugin_path: &Path,
    game: Option<&str>,
    form_id: u32,
) -> EspResult<serde_json::Value> {
    let path = plugin_path.to_string_lossy();
    let plugin = parse_plugin_file(&path, game.map(str::to_string), true)?;
    let strings = if plugin.header.flags & TES4_FLAG_LOCALIZED != 0 {
        plugin_runtime::strings::hydrate_strings_state(&path, &plugin.plugin_name, None, None)
    } else {
        LocalizedStringsState::default()
    };
    let record = find_record(&plugin.root_items, form_id)
        .ok_or_else(|| EspError::value(format!("record {form_id:08X} not found")))?;
    Ok(serialize_record_payload_to_json(record, &plugin, &strings))
}

fn find_record(items: &[ParsedItem], form_id: u32) -> Option<&ParsedRecord> {
    items.iter().find_map(|item| match item {
        ParsedItem::Record(record) if record.form_id == form_id => Some(record),
        ParsedItem::Record(_) => None,
        ParsedItem::Group(group) => find_record(&group.children, form_id),
    })
}

/// Renders a serde value exactly as the authoring files are written.
pub fn value_to_text(value: &serde_json::Value, format: TextFormat) -> EspResult<String> {
    plugin_runtime::dump_text_payload_value(value.clone(), format.as_str())
}
