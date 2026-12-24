pub mod audio_player;
pub mod audio_recorder;
pub mod browser;
pub mod code_view;
pub mod crash;
pub mod dialogs;
pub mod dpi;
pub mod fonts;
pub mod gizmo;
pub mod image_inspector;
pub mod log_panel;
pub mod markdown;
pub mod screenshot;
pub mod settings;
pub mod theme;
pub mod theme_editor;
pub mod widgets;

pub use dear_app;

/// Dear ImGui allows one live context at a time; unit tests that create one hold this.
#[cfg(test)]
pub(crate) static IMGUI_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
