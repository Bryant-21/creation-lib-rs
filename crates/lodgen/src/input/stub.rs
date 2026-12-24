use std::path::{Path, PathBuf};

use super::WorldspaceInput;
use crate::settings::LodSettings;

const UNAVAILABLE: &str = "lodgen_native built without the `real-esp` feature: real ESP enumeration unavailable";

#[derive(Default)]
pub struct EspHandle {}

impl EspHandle {
    pub fn new() -> Self {
        Self {}
    }

    pub fn load(plugin_path: &Path, game: &str) -> anyhow::Result<Self> {
        Self::load_with_overlay(plugin_path, game, None, &[])
    }

    pub fn load_with_overlay(_plugin_path: &Path, _game: &str, _overlay_path: Option<&Path>, _master_dirs: &[PathBuf]) -> anyhow::Result<Self> {
        anyhow::bail!(UNAVAILABLE)
    }
}

pub fn enumerate_worldspace(_handle: &EspHandle, _world_editor_id: &str, _settings: &LodSettings) -> anyhow::Result<WorldspaceInput> {
    anyhow::bail!(UNAVAILABLE)
}

pub fn discover_worldspaces(_plugin_path: &Path, _game: &str) -> anyhow::Result<Vec<String>> {
    anyhow::bail!(UNAVAILABLE)
}
