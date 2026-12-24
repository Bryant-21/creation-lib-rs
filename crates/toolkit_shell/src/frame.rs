//! Per-frame shell chrome: menu bar, toolbar strip, dockspace, docked windows, guides, About and the quit transaction.

use dear_app::GpuApi;
use dear_app::imgui::{
    Condition, ConfigFlags, DockLayoutApply, FontId, Io, Style, StyleVar, Ui, WindowFlags, sys,
};
use mk_core::settings::ToolkitSettings;
use ui_kit::theme::{self, ColorOverrides};
use ui_kit::theme_editor::{EditorResult, ThemeEditor, overrides_from_settings, overrides_to_settings};
use ui_kit::widgets::{scaled, semantic_color};

use crate::dock::{DockEntry, DockSlot, ShellDock};
use crate::host::{QuitStatus, ToolkitHost};
use crate::logging;
use crate::menus::{MenuAction, draw_menu_bar};
use crate::settings_window::SettingsWindow;
use crate::user_guide::{draw_docked_body, draw_generic_window, f1_pressed, help_window_label, toolbar_help_button};
use crate::variants::AppVariant;
use crate::view_menu;

const TOOLBAR_EM: f32 = 2.5;
const TOOLBAR_HIDDEN_EM: f32 = 0.01;
/// The first frame creates the tabs; the second can select one.
const FRONT_TAB_FRAMES: u8 = 2;
const WORKSPACE_ERROR_TEXT: &str = "Workspace error \u{2014} see Log panel";

pub fn configure_io(io: &mut Io) {
    io.set_config_flags(io.config_flags() | ConfigFlags::DOCKING_ENABLE | ConfigFlags::NAV_ENABLE_KEYBOARD);
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FrameOutcome {
    /// The quit transaction finished: shut the host down and close the window.
    pub exit: bool,
}

pub struct ShellFrame {
    variant: &'static AppVariant,
    version: String,
    pub dock: ShellDock,
    icon_font: Option<FontId>,
    started: bool,
    toolbar_shown: bool,
    show_about: bool,
    generic_guide: bool,
    theme_editor: ThemeEditor,
    open_menu: Option<String>,
    /// The workspace drawn last frame, and how many more frames its first main tab is brought forward.
    front: (Option<String>, u8),
    pub settings_window: SettingsWindow,
}

impl ShellFrame {
    /// Build after the host has all its workspaces; `icon_font` is the toolbar font (body font when `None`).
    pub fn new(variant: &'static AppVariant, host: &ToolkitHost, icon_font: Option<FontId>) -> Self {
        Self {
            settings_window: SettingsWindow::new(Vec::new()),
            variant,
            version: "unknown".to_owned(),
            dock: ShellDock::new(host, variant.auto_hide_single_window_tabs),
            icon_font,
            started: false,
            toolbar_shown: true,
            show_about: false,
            generic_guide: false,
            theme_editor: ThemeEditor::default(),
            open_menu: None,
            front: (None, 0),
        }
    }

    pub fn with_settings_window(mut self, settings_window: SettingsWindow) -> Self {
        self.settings_window = settings_window;
        self
    }

    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// Opens a menu-bar menu (e.g. `Workspace`) once the first frames have settled, for screenshot fixtures.
    pub fn open_menu(&mut self, label: &str) {
        self.open_menu = Some(label.to_owned());
    }

    pub fn open_about(&mut self) {
        self.show_about = true;
    }

    pub fn open_theme_editor(&mut self, settings: &ToolkitSettings) {
        self.theme_editor.open(&settings.theme, overrides_from_settings(&settings.theme_colors));
    }

    pub fn draw(&mut self, ui: &Ui, host: &mut ToolkitHost, mut gpu: Option<&mut GpuApi<'_>>) -> FrameOutcome {
        let first_frame = !std::mem::replace(&mut self.started, true);
        if first_frame {
            host.first_frame_setup();
        }
        logging::drain_into(host.log_panel());
        if let Some(id) = host.active_id() {
            logging::set_active_workspace(id);
        }
        host.run_background();
        host.sync_settings();

        let mut action = match ui.begin_main_menu_bar() {
            Some(_bar) => {
                // Docked windows taking focus on the first frames would close the popup again.
                if ui.frame_count() > 3
                    && let Some(menu) = self.open_menu.take()
                {
                    ui.open_popup(menu);
                }
                draw_menu_bar(ui, host, self.variant.is_standalone())
            }
            None => None,
        };
        if f1_pressed(ui) {
            action = action.or(Some(MenuAction::ToggleUserGuide));
        }
        let toolbar_height = self.draw_toolbar(ui, host, &mut action);
        if !self.variant.fullscreen_workspace {
            self.draw_dockspace(ui, toolbar_height, first_frame);
        }
        host.draw(ui);
        self.draw_dock_windows(ui, host, &mut gpu, toolbar_height);

        let mut outcome = FrameOutcome::default();
        match action {
            Some(MenuAction::OpenSettings(page)) => self.settings_window.open(&page, host.settings()),
            Some(MenuAction::Theme) => self.open_theme_editor(host.settings()),
            Some(MenuAction::About) => self.show_about = true,
            Some(MenuAction::Quit) => host.request_quit(),
            Some(MenuAction::ToggleUserGuide) => self.toggle_user_guide(host),
            None => {}
        }
        if host.active_workspace_mut().is_some_and(|w| w.take_quit_request()) {
            host.request_quit();
        }
        self.settings_window.draw(ui, host);
        if std::mem::take(&mut self.settings_window.saved_and_closed) {
            // Re-applying the stored sections would otherwise revert whatever the workspaces changed this session.
            host.collect_workspace_settings();
            host.apply_settings_to_workspaces();
        }
        if std::mem::take(&mut self.settings_window.rerun_setup) {
            host.request_quit_and_relaunch_setup();
        }
        self.draw_generic_guide(ui, host);
        self.draw_about(ui);
        self.draw_theme_editor(ui, host.settings_mut());
        outcome.exit = host.is_quit_pending() && host.confirm_quit(ui) == QuitStatus::Exit;
        outcome
    }

    fn toggle_user_guide(&mut self, host: &mut ToolkitHost) {
        let Some(id) = host.active_id() else { return };
        if !view_menu::toggle(&help_window_label(id)) && host.active_workspace_mut().is_some_and(|w| w.user_guide().is_some()) {
            self.generic_guide = !self.generic_guide;
        }
    }

    fn draw_toolbar(&mut self, ui: &Ui, host: &mut ToolkitHost, action: &mut Option<MenuAction>) -> f32 {
        let viewport = ui.main_viewport();
        let (pos, size) = (viewport.work_pos(), viewport.work_size());
        let height = ui.current_font_size() * if self.toolbar_shown { TOOLBAR_EM } else { TOOLBAR_HIDDEN_EM };
        let flags = WindowFlags::NO_DECORATION
            | WindowFlags::NO_MOVE
            | WindowFlags::NO_DOCKING
            | WindowFlags::NO_SAVED_SETTINGS
            | WindowFlags::NO_SCROLL_WITH_MOUSE
            | WindowFlags::NO_FOCUS_ON_APPEARING;
        let icon_font = self.icon_font.unwrap_or_else(|| ui.current_font());
        let _padding = ui.push_style_var(StyleVar::WindowPadding([scaled(ui, 8.0), 0.0]));
        // Without this the hidden strip keeps ImGui's 32px minimum height and covers the top of the dockspace.
        let _min_size = ui.push_style_var(StyleVar::WindowMinSize([0.0, 0.0]));
        // ImGui also clamps a window to at least `WindowRounding - 1` tall, which made the hidden strip cover the tabs.
        let _rounding = ui.push_style_var(StyleVar::WindowRounding(0.0));
        let shown = ui
            .window("##top_toolbar")
            .position(pos, Condition::Always)
            .size([size[0], height], Condition::Always)
            .flags(flags)
            .build(|| {
                let workspace = host.active_workspace_mut()?;
                if self.toolbar_shown {
                    let _font = ui.push_font(icon_font);
                    let offset = ((ui.content_region_avail()[1] - ui.frame_height()) / 2.0).max(0.0);
                    ui.set_cursor_pos_y(ui.cursor_pos()[1] + offset);
                }
                let has = workspace.toolbar(ui, icon_font);
                if !has {
                    // ImGui asserts on a moved cursor with no item after it.
                    ui.dummy([0.0, 0.0]);
                }
                if has && workspace.user_guide().is_some() && toolbar_help_button(ui, Some(icon_font), true, true) {
                    *action = Some(MenuAction::ToggleUserGuide);
                }
                Some(has)
            })
            .flatten();
        self.toolbar_shown = shown.unwrap_or(false);
        height
    }

    fn draw_dockspace(&self, ui: &Ui, toolbar_height: f32, first_frame: bool) {
        let viewport = ui.main_viewport();
        let (pos, size) = (viewport.work_pos(), viewport.work_size());
        let flags = WindowFlags::NO_DECORATION
            | WindowFlags::NO_MOVE
            | WindowFlags::NO_DOCKING
            | WindowFlags::NO_BRING_TO_FRONT_ON_FOCUS
            | WindowFlags::NO_NAV_FOCUS
            | WindowFlags::NO_SAVED_SETTINGS
            | WindowFlags::NO_BACKGROUND;
        let apply = if first_frame && self.dock.layout_lacks_a_window() { DockLayoutApply::Replace } else { DockLayoutApply::IfMissing };
        let _padding = ui.push_style_var(StyleVar::WindowPadding([0.0, 0.0]));
        let _rounding = ui.push_style_var(StyleVar::WindowRounding(0.0));
        let _border = ui.push_style_var(StyleVar::WindowBorderSize(0.0));
        ui.window("MainDockSpace##host")
            .position([pos[0], pos[1] + toolbar_height], Condition::Always)
            .size([size[0], (size[1] - toolbar_height).max(1.0)], Condition::Always)
            .flags(flags)
            .build(|| {
                let built = ui
                    .dockspace()
                    .root_id(ui.get_id("MainDockSpace"))
                    .current_window(ui.content_region_avail())
                    .flags(self.dock.flags)
                    .layout(&self.dock.layout, apply)
                    .build();
                if let Err(error) = built {
                    log::error!("Dock layout failed: {error}");
                }
            });
    }

    fn draw_dock_windows(&mut self, ui: &Ui, host: &mut ToolkitHost, gpu: &mut Option<&mut GpuApi<'_>>, toolbar_height: f32) {
        let active = host.active_id().map(str::to_owned);
        if self.front.0 != active {
            self.front = (active.clone(), FRONT_TAB_FRAMES);
        }
        for entry in &self.dock.entries {
            if entry.workspace.is_some() && entry.workspace != active {
                continue;
            }
            let label = entry.window.label.as_str();
            let fullscreen = self.variant.fullscreen_workspace && entry.workspace.is_some() && !entry.is_help && entry.window.slot == DockSlot::Main;
            // A fullscreen window ignores the View menu toggle: hiding it would leave an empty app.
            if !fullscreen && view_menu::is_visible(label) != Some(true) {
                continue;
            }
            let mut open = true;
            let mut flags = match (&entry.workspace, entry.is_help) {
                (Some(_), false) => host.active_workspace_mut().map_or(WindowFlags::empty(), |w| w.window_flags(label)),
                _ => WindowFlags::empty(),
            };
            let mut window = ui.window(entry.key.label(view_menu::display_name(label)));
            let mut _fullscreen_style = None;
            if fullscreen {
                let viewport = ui.main_viewport();
                let (pos, size) = (viewport.work_pos(), viewport.work_size());
                flags |= WindowFlags::NO_DECORATION
                    | WindowFlags::NO_MOVE
                    | WindowFlags::NO_DOCKING
                    | WindowFlags::NO_SAVED_SETTINGS
                    | WindowFlags::NO_BRING_TO_FRONT_ON_FOCUS;
                window = window
                    .position([pos[0], pos[1] + toolbar_height], Condition::Always)
                    .size([size[0], (size[1] - toolbar_height).max(1.0)], Condition::Always);
                let rounding = ui.push_style_var(StyleVar::WindowRounding(0.0));
                let border = ui.push_style_var(StyleVar::WindowBorderSize(0.0));
                // Tuple fields drop first to last; ImGui pops last-pushed first.
                _fullscreen_style = Some((border, rounding));
            } else {
                window = window.opened(&mut open);
            }
            let padding = match (&entry.workspace, entry.is_help) {
                (Some(_), false) => host.active_workspace_mut().and_then(|w| w.window_padding(label)),
                _ => None,
            };
            let default_padding = ui.clone_style().window_padding();
            let padding = padding.map(|p| ui.push_style_var(StyleVar::WindowPadding(p)));
            window.flags(flags).build(|| {
                // The padding token pushed before Begin cannot be popped inside the window (dear-imgui-rs scope order).
                let _content_padding = padding.as_ref().map(|_| ui.push_style_var(StyleVar::WindowPadding(default_padding)));
                if entry.workspace.is_none() {
                    host.draw_shared_panel(ui, label);
                } else if entry.is_help {
                    let guide = host.active_workspace_mut().and_then(|w| w.user_guide());
                    if let Some(guide) = guide
                        && draw_docked_body(ui, &guide, true)
                    {
                        view_menu::set_visible(label, false);
                    }
                } else if !host.draw_workspace_window(ui, label, gpu.as_deref_mut()) {
                    ui.text_colored(semantic_color(ui, "error"), WORKSPACE_ERROR_TEXT);
                }
            });
            drop(padding);
            if !open {
                view_menu::set_visible(label, false);
            }
        }
        // Every window takes focus as it appears, which would leave a workspace on its last tab.
        if self.front.1 > 0 {
            self.front.1 -= 1;
            let main = |e: &&DockEntry| e.workspace == active && e.window.slot == DockSlot::Main && view_menu::is_visible(&e.window.label) == Some(true);
            if self.dock.entries.iter().filter(main).count() > 1
                && let Some(first) = self.dock.entries.iter().find(main)
                && let Ok(name) = std::ffi::CString::new(format!("###{}", first.window.label))
            {
                // SAFETY: inside a frame of the current context; the name outlives the call.
                unsafe { sys::igSetWindowFocus_Str(name.as_ptr()) }
            }
        }
    }

    fn draw_generic_guide(&mut self, ui: &Ui, host: &mut ToolkitHost) {
        if !self.generic_guide {
            return;
        }
        match host.active_workspace_mut().and_then(|w| w.user_guide()) {
            Some(guide) => draw_generic_window(ui, &mut self.generic_guide, &guide),
            None => self.generic_guide = false,
        }
    }

    fn draw_about(&mut self, ui: &Ui) {
        let title = format!("About {}##about", self.variant.exe_name);
        if std::mem::take(&mut self.show_about) {
            ui.open_popup(&title);
        }
        let viewport = ui.main_viewport();
        let ([x, y], [w, h]) = (viewport.work_pos(), viewport.work_size());
        // SAFETY: plain ImGui call during a frame; applies to the next Begin (the popup below).
        unsafe { sys::igSetNextWindowPos([x + w * 0.5, y + h * 0.5].into(), Condition::Appearing as i32, [0.5, 0.5].into()) };
        let Some(_popup) = ui.begin_modal_popup_config(&title).flags(WindowFlags::ALWAYS_AUTO_RESIZE).begin() else { return };
        {
            let _font = ui.push_font_with_size(None, scaled(ui, 17.0));
            ui.text(self.variant.window_title);
        }
        ui.separator();
        ui.text(format!("Version:  {}", self.version));
        ui.spacing();
        let button = [scaled(ui, 80.0), 0.0];
        ui.set_cursor_pos_x((ui.window_width() - button[0]) * 0.5);
        if ui.button_with_size("OK", button) {
            ui.close_current_popup();
        }
    }

    fn draw_theme_editor(&mut self, ui: &Ui, settings: &mut ToolkitSettings) {
        match self.theme_editor.draw(ui) {
            Some(EditorResult::Save) => {
                settings.theme = self.theme_editor.theme_id().to_owned();
                settings.theme_colors = overrides_to_settings(self.theme_editor.overrides());
                if let Err(error) = settings.save() {
                    log::error!("Failed to save theme: {error}");
                }
                apply_theme(ui, &settings.theme, &self.theme_editor.current_overrides());
            }
            Some(EditorResult::Cancel) => {
                let saved = overrides_from_settings(&settings.theme_colors);
                let id = theme::get_theme(&settings.theme).id;
                apply_theme(ui, id, saved.get(id).unwrap_or(&ColorOverrides::new()));
            }
            None if self.theme_editor.is_open => apply_theme(ui, self.theme_editor.theme_id(), &self.theme_editor.current_overrides()),
            None => {}
        }
    }
}

fn apply_theme(ui: &Ui, theme_id: &str, overrides: &ColorOverrides) {
    // SAFETY: Style is a transparent wrapper over the context's ImGuiStyle; no other reference is live here.
    let style = unsafe { &mut *(sys::igGetStyle() as *mut Style) };
    theme::apply(style, &theme::get_theme(theme_id), overrides, scaled(ui, 1.0));
}
