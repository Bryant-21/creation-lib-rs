//! Authoring YAML/JSON -> plugin. Consumes the files `export` writes.

use std::path::Path;

use crate::error::EspResult;
use crate::export::TextFormat;
use crate::plugin_runtime;

pub use crate::plugin_runtime::import_plugin_text;

#[derive(Clone, Debug, Default)]
pub struct ImportOptions {
    /// Overrides the game recorded in the manifest.
    pub game: Option<String>,
    pub jobs: Option<usize>,
    /// Master ESMs used (when present) to derive the canonical top-level GRUP order.
    pub master_esm_paths: Vec<String>,
}

/// Builds a plugin from an authoring directory, streaming records to `output_path`.
pub fn import_dir_to_plugin(
    authoring_dir: &Path,
    output_path: &Path,
    options: &ImportOptions,
) -> EspResult<()> {
    plugin_runtime::build_authoring_dir_streaming_native(
        &authoring_dir.to_string_lossy(),
        &output_path.to_string_lossy(),
        options.game.as_deref(),
        options.jobs,
        (!options.master_esm_paths.is_empty()).then_some(options.master_esm_paths.as_slice()),
    )
}

/// Parses authoring text (YAML or JSON) into a serde value.
pub fn text_to_value(text: &str, format: TextFormat) -> EspResult<serde_json::Value> {
    plugin_runtime::parse_text_payload_value_native(text, format.as_str())
}
