use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppVariant {
    pub id: &'static str,
    pub exe_name: &'static str,
    pub window_title: &'static str,
    pub workspace_ids: Option<&'static [&'static str]>,
    pub default_workspace: &'static str,
    pub icon_path: &'static str,
    pub include_ai_panel: bool,
    pub include_index_settings: bool,
    pub minimum_window_size: Option<(u32, u32)>,
    pub start_centered: bool,
    pub auto_hide_single_window_tabs: bool,
    /// The workspace's Main window fills the area below the toolbar: no dockspace, title bar, close or move.
    pub fullscreen_workspace: bool,
}

impl AppVariant {
    pub const DEFAULT: AppVariant = AppVariant {
        id: "",
        exe_name: "",
        window_title: "",
        workspace_ids: None,
        default_workspace: "",
        icon_path: "",
        include_ai_panel: false,
        include_index_settings: true,
        minimum_window_size: None,
        start_centered: false,
        auto_hide_single_window_tabs: false,
        fullscreen_workspace: false,
    };

    pub fn is_standalone(&self) -> bool {
        self.workspace_ids.is_some()
    }
}

/// Variant icon first, then `resource/icon.ico`. `None` when neither exists.
pub fn window_icon_path(resource_dir: &Path, variant: Option<&AppVariant>) -> Option<PathBuf> {
    let variant_icon = variant.map(|variant| resource_dir.join(variant.icon_path.strip_prefix("resource/").unwrap_or(variant.icon_path)));
    variant_icon.into_iter().chain([resource_dir.join("icon.ico")]).find(|candidate| candidate.is_file())
}
