//! Floating settings window: the app's sections plus the active workspace's `ws:<id>` page. Close and X save everything.

use dear_app::imgui::{Condition, Ui, WindowFlags};
use mk_core::settings::ToolkitSettings;
use ui_kit::settings::{EnvAction, SettingsPanel, SettingsSection};
use ui_kit::widgets::scaled;

use crate::host::ToolkitHost;

pub struct SettingsWindow {
    panel: SettingsPanel,
    section_ids: Vec<&'static str>,
    after_save: Option<Box<dyn FnMut(&ToolkitSettings)>>,
    is_open: bool,
    pending_focus: bool,
    before_draw: Option<Box<dyn FnMut(&mut ToolkitSettings)>>,
    /// Set when Close/X saved; the shell re-applies settings to the workspaces.
    pub saved_and_closed: bool,
    pub rerun_setup: bool,
}

impl SettingsWindow {
    pub fn new(sections: Vec<Box<dyn SettingsSection>>) -> Self {
        let section_ids = sections.iter().map(|s| s.id()).collect();
        Self {
            panel: SettingsPanel::new(sections),
            section_ids,
            after_save: None,
            is_open: false,
            pending_focus: false,
            before_draw: None,
            saved_and_closed: false,
            rerun_setup: false,
        }
    }

    /// Performs the sections' file sync requests (General's `.env` Import/Export buttons).
    pub fn with_env_handler(mut self, handler: impl FnMut(EnvAction, &mut ToolkitSettings) + 'static) -> Self {
        self.panel.env_handler = Some(Box::new(handler));
        self
    }

    pub fn with_after_save(mut self, after_save: impl FnMut(&ToolkitSettings) + 'static) -> Self {
        self.after_save = Some(Box::new(after_save));
        self
    }

    /// Runs at the start of every `draw`, open or not (e.g. applying finished background work to the settings).
    pub fn with_before_draw(mut self, before_draw: impl FnMut(&mut ToolkitSettings) + 'static) -> Self {
        self.before_draw = Some(Box::new(before_draw));
        self
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    /// Excludes the workspace page.
    pub fn section_ids(&self) -> &[&'static str] {
        &self.section_ids
    }

    /// `section` is a section id or `ws:<id>`; an unknown one falls back to the first.
    pub fn open(&mut self, section: &str, settings: &ToolkitSettings) {
        if !self.is_open {
            self.panel.load_all(settings);
            self.is_open = true;
        }
        self.pending_focus = true;
        if section.starts_with("ws:") {
            self.panel.select_extra_page();
        } else {
            let index = self.section_ids.iter().position(|id| *id == section).unwrap_or(0);
            self.panel.select(index);
        }
    }

    /// Selected section id, or `None` for the workspace page.
    pub fn selected_section(&self) -> Option<&'static str> {
        self.section_ids.get(self.panel.selected()).copied()
    }

    pub fn draw(&mut self, ui: &Ui, host: &mut ToolkitHost) {
        if let Some(before_draw) = &mut self.before_draw {
            before_draw(host.settings_mut());
        }
        if !self.is_open {
            return;
        }
        if std::mem::take(&mut self.pending_focus) {
            // SAFETY: plain ImGui call during a frame; applies to the next Begin.
            unsafe { dear_app::imgui::sys::igSetNextWindowFocus() };
        }
        let size = [scaled(ui, 880.0), scaled(ui, 640.0)];
        let center = ui.main_viewport().work_center();
        let mut open = true;
        let mut close_clicked = false;
        let active = host.active_id().map(str::to_owned);
        let label = host.workspaces().iter().find(|w| Some(w.id()) == active.as_deref()).map(|w| w.name().to_owned());
        let page_id = active.as_ref().map(|id| format!("ws:{id}"));
        let panel = &mut self.panel;
        ui.window("Settings##toolkit_settings")
            .opened(&mut open)
            .size(size, Condition::FirstUseEver)
            .position([center[0] - size[0] / 2.0, center[1] - size[1] / 2.0], Condition::FirstUseEver)
            .flags(WindowFlags::NO_DOCKING)
            .build(|| {
                ui.child_window("##settings_content").size([0.0, -scaled(ui, 50.0)]).build(ui, || {
                    let page = page_id.as_deref().zip(label.as_deref());
                    let (settings, workspace) = host.settings_and_active_mut();
                    panel.draw_with_page(ui, settings, page, |ui| {
                        if !workspace.is_some_and(|ws| ws.draw_settings(ui)) {
                            ui.text("No workspace settings available.");
                        }
                    });
                });
                let width = scaled(ui, 80.0);
                ui.set_cursor_pos_x(ui.cursor_pos()[0] + ui.content_region_avail()[0] - width);
                close_clicked = ui.button_with_size("Close", [width, 0.0]);
            });
        if self.panel.take_rerun_setup() {
            self.is_open = false;
            self.rerun_setup = true;
            return;
        }
        if !open || close_clicked {
            self.save(host.settings_mut());
            self.is_open = false;
            self.saved_and_closed = true;
        }
    }

    pub fn save(&mut self, settings: &mut ToolkitSettings) {
        if let Err(error) = self.panel.save_all(settings).and_then(|()| settings.save()) {
            log::error!("Failed to save settings: {error}");
            return;
        }
        if let Some(after_save) = &mut self.after_save {
            after_save(settings);
        }
    }
}
