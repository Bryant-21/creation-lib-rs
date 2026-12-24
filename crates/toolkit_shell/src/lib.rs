pub mod addons;
pub mod dock;
pub mod exit_prompt;
pub mod frame;
pub mod host;
pub mod launch;
pub mod logging;
pub mod menus;
pub mod platform;
pub mod registry;
pub mod settings_window;
pub mod tool_workspace;
pub mod user_guide;
pub mod variants;
pub mod view_menu;
pub mod workspace;

/// Dear ImGui allows one live context per process; unit tests that create one hold this.
#[cfg(test)]
pub(crate) static IMGUI_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
