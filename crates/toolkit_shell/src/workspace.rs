use std::path::{Path, PathBuf};
use std::rc::Rc;

use dear_app::GpuApi;
use dear_app::imgui::{Context, FontId, Ui, WindowFlags};
use dear_implot::PlotContext;
use dear_node_editor::EditorContext;
use mk_core::settings::ToolkitSettings;
use serde_json::{Map, Value};
use ui_kit::fonts::UiFonts;
use ui_kit::image_inspector::TextureRegistry;

use crate::addons::Addons;
use crate::dock::{DockSlot, DockWindow};
use crate::user_guide::UserGuide;

/// Creates editors bound to the app's imgui context at any time (e.g. one per opened tab).
pub type TextEditorFactory = Rc<dyn Fn() -> anyhow::Result<dear_imgui_cte::TextEditor>>;

/// A factory over `imgui`'s binding; it keeps working after the context moves and errors once it is gone.
pub fn text_editor_factory(imgui: &Context) -> TextEditorFactory {
    let binding = imgui.binding();
    Rc::new(move || Ok(dear_imgui_cte::TextEditor::try_create_with_binding(binding.clone())?))
}

pub struct InitCx<'a, 'g> {
    pub settings: &'a ToolkitSettings,
    pub fonts: Option<&'a UiFonts>,
    pub gpu: Option<&'a mut GpuApi<'g>>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Background {
    /// Switch to this workspace (not remembered as the saved one).
    pub switch_to: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitVote {
    Ready,
    Cancel,
    Waiting,
}

pub trait Workspace: 'static {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn icon(&self) -> &str;
    fn dock_windows(&self) -> Vec<DockWindow>;
    fn draw_window(&mut self, ui: &Ui, label: &str) -> anyhow::Result<()>;

    /// Override when a panel draws GPU content; screenshot paths without a GPU call `draw_window`.
    fn draw_window_gpu(&mut self, ui: &Ui, label: &str, _gpu: &mut GpuApi<'_>) -> anyhow::Result<()> {
        self.draw_window(ui, label)
    }

    fn window_flags(&self, _label: &str) -> WindowFlags {
        WindowFlags::empty()
    }

    /// Window padding while the dock window `label` begins (e.g. `[0, 0]` for an edge-to-edge viewport).
    fn window_padding(&self, _label: &str) -> Option<[f32; 2]> {
        None
    }

    fn required_addons(&self) -> Addons {
        Addons::empty()
    }
    /// Called once when [`Self::required_addons`] has `NODE_EDITOR`; keep the context for the workspace's lifetime.
    fn attach_node_editor(&mut self, _editor: EditorContext) {}
    /// Called once when [`Self::required_addons`] has `IMPLOT`; draw with `plot.get_plot_ui(ui)`.
    fn attach_plot_context(&mut self, _plot: PlotContext) {}
    /// Called once when [`Self::required_addons`] has `TEXT_EDITOR`; keep `make` to create editors whenever needed.
    fn attach_text_editors(&mut self, _make: TextEditorFactory) {}
    fn initialize(&mut self, _cx: &mut InitCx<'_, '_>) -> anyhow::Result<()> {
        Ok(())
    }
    fn draw(&mut self, _ui: &Ui) -> anyhow::Result<()> {
        Ok(())
    }
    fn draw_menu(&mut self, _ui: &Ui) {}
    fn on_activate(&mut self) {}
    fn on_deactivate(&mut self) {}
    fn cleanup(&mut self) {}
    fn settings_defaults(&self) -> Map<String, Value> {
        Map::new()
    }
    fn apply_settings(&mut self, _settings: &Map<String, Value>) {}
    fn collect_settings(&self) -> Map<String, Value> {
        Map::new()
    }
    /// True when it drew a page, not when something changed: report edits through `collect_settings` or `sync_settings`.
    fn draw_settings(&mut self, _ui: &Ui) -> bool {
        false
    }
    fn toolbar(&mut self, _ui: &Ui, _icon_font: FontId) -> bool {
        false
    }
    fn user_guide(&self) -> Option<UserGuide> {
        None
    }
    /// `Ok(false)` means the workspace does not open files of that kind.
    fn open_file(&mut self, _path: &Path) -> anyhow::Result<bool> {
        Ok(false)
    }
    fn handle_file_drop(&mut self, _paths: &[PathBuf], _pos: [f32; 2]) -> bool {
        false
    }
    /// `None` means the workspace has no unsaved-changes guard.
    fn exit_state(&self) -> Option<u64> {
        None
    }
    fn confirm_exit(&mut self, _ui: &Ui) -> ExitVote {
        ExitVote::Ready
    }
    fn reset_exit_confirmation(&mut self) {}
    /// True once when the active workspace's own Quit was chosen; the shell then runs its quit transaction.
    fn take_quit_request(&mut self) -> bool {
        false
    }
    /// Every frame while this workspace is constructed but not active (e.g. mod_manager polling its nxm inbox).
    fn background(&mut self, _bg: &mut Background) {}
    /// Write pending changes into the shell's one settings object and return true; the host saves them right away.
    /// Never open and save `ToolkitSettings` separately, or the shell's next save overwrites it.
    fn sync_settings(&mut self, _settings: &mut ToolkitSettings) -> bool {
        false
    }
    /// Active workspace only, once per frame before the UI frame starts, e.g. to upload textures.
    fn pre_frame(&mut self, _textures: &mut dyn TextureRegistry) {}
}

pub struct Placeholder;

impl Workspace for Placeholder {
    fn id(&self) -> &str {
        "placeholder"
    }
    fn name(&self) -> &str {
        "Not yet ported"
    }
    fn icon(&self) -> &str {
        ""
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        vec![DockWindow {
            label: "Not yet ported".into(),
            slot: DockSlot::Main,
            visible_by_default: true,
        }]
    }
    fn draw_window(&mut self, ui: &Ui, _label: &str) -> anyhow::Result<()> {
        ui.text("Not yet ported");
        Ok(())
    }
}
