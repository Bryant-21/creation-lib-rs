use bitflags::bitflags;

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Addons: u32 {
        const IMPLOT = 1 << 0;
        const NODE_EDITOR = 1 << 1;
        const TEXT_EDITOR = 1 << 2;
    }
}

use std::path::{Path, PathBuf};

use dear_app::imgui::{Context, MouseButton};
use dear_implot::PlotContext;
use dear_node_editor::{EditorConfig, EditorContext};

/// Add-on state owned by the shell so the screenshot path and the real window share it.
pub struct ShellAddons {
    pub plot: PlotContext,
}

impl ShellAddons {
    pub fn new(imgui: &Context) -> anyhow::Result<Self> {
        Ok(Self { plot: PlotContext::try_create(imgui)? })
    }
}

pub fn node_editor_settings_path(ini_dir: &Path, editor: &str) -> PathBuf {
    ini_dir.join(format!("NodeEditor_{editor}.json"))
}

fn node_editor_config(ini_dir: Option<&Path>, editor: &str) -> anyhow::Result<EditorConfig> {
    let config = match ini_dir {
        Some(dir) => {
            let path = node_editor_settings_path(dir, editor);
            EditorConfig::new().settings_file(path.to_string_lossy())?
        }
        None => EditorConfig::new().no_settings_file(),
    };
    Ok(config.navigate_button(MouseButton::Middle).context_menu_button(MouseButton::Right))
}

pub fn node_editor_context(imgui: &Context, ini_dir: Option<&Path>, editor: &str) -> anyhow::Result<EditorContext> {
    Ok(EditorContext::try_create_with_config(imgui, node_editor_config(ini_dir, editor)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contexts_create_from_a_bare_imgui_context() {
        let _serial = crate::IMGUI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let imgui = Context::create();
        let addons = ShellAddons::new(&imgui).expect("plot context");
        let dir = std::env::temp_dir();
        let a = node_editor_context(&imgui, Some(&dir), "a").expect("editor a");
        let b = node_editor_context(&imgui, None, "b").expect("editor b");
        assert_ne!(a.as_raw(), b.as_raw());
        drop((a, b, addons));
    }
}
