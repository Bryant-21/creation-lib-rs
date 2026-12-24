//! Docking layout, applied when the ini has none. Shared panels sit hidden in Bottom; a guide's `Help##<id>` in Right.

use dear_app::imgui::{DockLayout, DockNodeFlags, DockSplit, WindowKey};

use crate::host::ToolkitHost;
use crate::user_guide::help_window_label;
use crate::view_menu;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockSlot {
    Main,
    Left,
    LeftBottom,
    Right,
    Bottom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockWindow {
    pub label: String,
    pub slot: DockSlot,
    pub visible_by_default: bool,
}

#[derive(Debug, Clone)]
pub struct DockEntry {
    /// Owning workspace id; `None` for the shared panels.
    pub workspace: Option<String>,
    pub window: DockWindow,
    /// Stable docking identity = the full label; the displayed title is the part before `##`.
    pub key: WindowKey,
    /// The shell-added `Help##<id>` guide window.
    pub is_help: bool,
}

pub struct ShellDock {
    pub entries: Vec<DockEntry>,
    pub layout: DockLayout,
    pub flags: DockNodeFlags,
}

impl ShellDock {
    pub fn new(host: &ToolkitHost, auto_hide_tab_bar: bool) -> Self {
        let mut windows: Vec<(Option<String>, DockWindow, bool)> = host
            .shared_panel_labels()
            .into_iter()
            .map(|label| (None, DockWindow { label: label.to_owned(), slot: DockSlot::Bottom, visible_by_default: false }, false))
            .collect();
        for workspace in host.workspaces() {
            let own = workspace.dock_windows();
            let has_help = own.iter().any(|w| w.label.starts_with("Help##"));
            windows.extend(own.into_iter().map(|w| (Some(workspace.id().to_owned()), w, false)));
            if workspace.user_guide().is_some() && !has_help {
                let help = DockWindow { label: help_window_label(workspace.id()), slot: DockSlot::Right, visible_by_default: false };
                windows.push((Some(workspace.id().to_owned()), help, true));
            }
        }
        let mut entries = Vec::new();
        for (workspace, window, is_help) in windows {
            match WindowKey::new(window.label.clone(), view_menu::display_name(&window.label)) {
                Ok(key) => {
                    view_menu::register(&window.label, window.visible_by_default);
                    entries.push(DockEntry { workspace, window, key, is_help });
                }
                Err(error) => log::warn!("Dock window {:?} skipped: {error}", window.label),
            }
        }
        view_menu::set_shared_labels(&host.shared_panel_labels());
        let layout = layout(&entries);
        let flags = if auto_hide_tab_bar { DockNodeFlags::AUTO_HIDE_TAB_BAR } else { DockNodeFlags::NONE };
        Self { entries, layout, flags }
    }

    /// True when the ini has a layout but no entry for one of these windows (a release added or renamed one), so the
    /// layout is rebuilt once. A window the user undocked still has an entry and does not count.
    pub fn layout_lacks_a_window(&self) -> bool {
        self.entries.iter().any(|entry| {
            let Ok(label) = std::ffi::CString::new(entry.window.label.as_str()) else { return false };
            // SAFETY: called inside a frame on the UI thread; ImGui only reads the label and its settings list.
            unsafe { dear_app::imgui::sys::igFindWindowSettingsByID(dear_app::imgui::sys::igImHashStr(label.as_ptr(), 0, 0)).is_null() }
        })
    }

    pub fn slot_labels(&self, slot: DockSlot) -> Vec<&str> {
        self.entries.iter().filter(|e| e.window.slot == slot).map(|e| e.window.label.as_str()).collect()
    }
}

pub fn layout(entries: &[DockEntry]) -> DockLayout {
    let tabs = |slot: DockSlot| DockLayout::tabs(entries.iter().filter(|e| e.window.slot == slot).map(|e| &e.key));
    DockLayout::split(
        DockSplit::Left,
        0.20,
        DockLayout::split(DockSplit::Down, 0.50, tabs(DockSlot::LeftBottom), tabs(DockSlot::Left)),
        DockLayout::split(
            DockSplit::Right,
            0.22,
            tabs(DockSlot::Right),
            DockLayout::split(DockSplit::Down, 0.25, tabs(DockSlot::Bottom), tabs(DockSlot::Main)),
        ),
    )
}

#[cfg(test)]
mod tests {
    use dear_app::imgui::{ConfigFlags, Context, DockLayoutApply};

    use super::*;

    fn dock(labels: &[(&str, DockSlot)]) -> ShellDock {
        let entries: Vec<DockEntry> = labels
            .iter()
            .map(|(label, slot)| DockEntry {
                workspace: Some("ws".into()),
                window: DockWindow { label: (*label).into(), slot: *slot, visible_by_default: false },
                key: WindowKey::new((*label).to_owned(), view_menu::display_name(label)).unwrap(),
                is_help: false,
            })
            .collect();
        let layout = layout(&entries);
        ShellDock { entries, layout, flags: DockNodeFlags::NONE }
    }

    /// Building the layout records every window, so a later launch rebuilds only when the ini predates a window.
    #[test]
    fn layout_records_every_window_so_rebuild_happens_once() {
        let _serial = crate::IMGUI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut ctx = Context::create();
        ctx.set_ini_filename(None::<std::path::PathBuf>).unwrap();
        ctx.font_atlas().try_claim_legacy_renderer().expect("legacy font atlas").build();
        ctx.io_mut().set_display_size([800.0, 600.0]);
        ctx.io_mut().set_delta_time(1.0 / 60.0);
        let flags = ctx.io().config_flags() | ConfigFlags::DOCKING_ENABLE;
        ctx.io_mut().set_config_flags(flags);
        let old = dock(&[("Setup##t", DockSlot::Left), ("Output##t", DockSlot::Right)]);
        let new = dock(&[("Main##t", DockSlot::Main)]);
        for (shell, expect_missing_first) in [(&old, true), (&new, true)] {
            let ui = ctx.frame();
            assert_eq!(shell.layout_lacks_a_window(), expect_missing_first);
            ui.window("host").build(|| {
                let apply = if shell.layout_lacks_a_window() { DockLayoutApply::Replace } else { DockLayoutApply::IfMissing };
                ui.dockspace().root_id(ui.get_id("Root")).layout(&shell.layout, apply).build().unwrap();
            });
            let _ = ctx.render_legacy();
            let _ui = ctx.frame();
            assert!(!shell.layout_lacks_a_window(), "a built layout records every window");
            let _ = ctx.render_legacy();
        }
    }
}
