// Sections shared by BACUP's preferences and the toolkit settings window; `save` commits, the host decides when to write files.
use std::io;
use std::path::PathBuf;

use dear_app::imgui::{ChildFlags, Ui};
use mk_core::settings::ToolkitSettings;

use crate::dialogs;
use crate::widgets::{navigation_item, scaled};

/// Performed by the panel's [`SettingsPanel::env_handler`].
pub enum EnvAction {
    Import(PathBuf),
    Export(PathBuf),
}

pub type EnvHandler = Box<dyn FnMut(EnvAction, &mut ToolkitSettings)>;

pub trait SettingsSection {
    fn id(&self) -> &'static str;
    fn label(&self) -> &'static str;
    fn load(&mut self, settings: &ToolkitSettings);
    fn draw(&mut self, ui: &Ui, settings: &mut ToolkitSettings);
    fn save(&mut self, settings: &mut ToolkitSettings) -> io::Result<()>;
    /// General's `.env` buttons ask the panel to run the sync, because it needs every section's state.
    fn take_env_action(&mut self) -> Option<EnvAction> {
        None
    }
    fn take_rerun_setup(&mut self) -> bool {
        false
    }
    /// Opens a named page of the section (Paths: the game tab id or `script_sources`).
    fn select_page(&mut self, _page: &str) {}
}

pub struct SettingsPanel {
    sections: Vec<Box<dyn SettingsSection>>,
    selected: usize,
    /// Performs section env requests; `Export` arrives after every section saved, `Import` is followed by a reload.
    pub env_handler: Option<EnvHandler>,
}

impl SettingsPanel {
    pub fn new(sections: Vec<Box<dyn SettingsSection>>) -> Self {
        Self { sections, selected: 0, env_handler: None }
    }

    pub fn select(&mut self, index: usize) {
        self.selected = index.min(self.sections.len().saturating_sub(1));
    }

    pub fn select_page(&mut self, section: usize, page: &str) {
        self.select(section);
        if let Some(section) = self.sections.get_mut(self.selected) {
            section.select_page(page);
        }
    }

    pub fn take_rerun_setup(&mut self) -> bool {
        self.sections.iter_mut().any(|s| s.take_rerun_setup())
    }

    pub fn load_all(&mut self, settings: &ToolkitSettings) {
        self.sections.iter_mut().for_each(|s| s.load(settings));
    }

    pub fn save_all(&mut self, settings: &mut ToolkitSettings) -> io::Result<()> {
        self.sections.iter_mut().try_for_each(|s| s.save(settings))
    }

    pub fn draw(&mut self, ui: &Ui, settings: &mut ToolkitSettings) {
        self.draw_with_page(ui, settings, None, |_| {});
    }

    pub fn select_extra_page(&mut self) {
        self.selected = self.sections.len();
    }

    /// Selected section index; `sections.len()` is the extra page.
    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn extra_page_selected(&self) -> bool {
        self.selected >= self.sections.len()
    }

    pub fn draw_with_page(&mut self, ui: &Ui, settings: &mut ToolkitSettings, page: Option<(&str, &str)>, draw_page: impl FnOnce(&Ui)) {
        if page.is_none() || self.sections.is_empty() {
            self.selected = self.selected.min(self.sections.len().saturating_sub(1));
        }
        let rail = scaled(ui, 190.0);
        ui.child_window("##settings_rail").size([rail, 0.0]).child_flags(ChildFlags::BORDERS).build(ui, || {
            for (index, section) in self.sections.iter().enumerate() {
                if navigation_item(ui, section.id(), section.label(), index == self.selected, "") {
                    self.selected = index;
                }
            }
            if let Some((id, label)) = page
                && navigation_item(ui, id, label, self.extra_page_selected(), "")
            {
                self.selected = self.sections.len();
            }
        });
        ui.same_line();
        let selected = self.selected;
        let mut env_action = None;
        ui.child_window("##settings_body").build(ui, || match self.sections.get_mut(selected) {
            Some(section) => {
                section.draw(ui, settings);
                env_action = section.take_env_action();
            }
            None => draw_page(ui),
        });
        match env_action {
            Some(action @ EnvAction::Import(_)) => {
                if let Some(handler) = &mut self.env_handler {
                    handler(action, settings);
                }
                self.load_all(settings);
            }
            Some(action @ EnvAction::Export(_)) if self.save_all(settings).is_ok() => {
                if let Some(handler) = &mut self.env_handler {
                    handler(action, settings);
                }
            }
            _ => {}
        }
    }
}

pub fn folder_row(ui: &Ui, id: &str, label: &str, value: &mut String, pick: impl FnOnce(&str) -> Option<String>) -> bool {
    ui.spacing();
    ui.text(label);
    let mut changed = false;
    ui.set_next_item_width(-scaled(ui, 100.0));
    changed |= ui.input_text(format!("##{id}"), value).build();
    ui.same_line();
    if ui.button(format!("Browse##{id}"))
        && let Some(path) = pick(value)
    {
        *value = path;
        changed = true;
    }
    changed
}

pub fn pick_folder_string(title: &str, start: &str) -> Option<String> {
    dialogs::pick_folder(title, start).map(|p| p.display().to_string())
}

/// Python's `os.path.normpath` for a picked folder: separators unified, `.` and `..` resolved.
pub fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let unified = path.replace('/', "\\");
    for part in unified.split('\\') {
        match part {
            "." => {}
            ".." if parts.last().is_some_and(|last| *last != ".." && !last.ends_with(':')) => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    while parts.len() > 1 && parts.last() == Some(&"") {
        parts.pop();
    }
    let joined = parts.join("\\");
    if joined.is_empty() { ".".to_owned() } else { joined }
}

pub fn shorten(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let tail: String = text.chars().skip(count - (max - 3)).collect();
    format!("...{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_matches_normpath() {
        assert_eq!(normalize_path("C:/Games/./FO4/../Fallout 4"), "C:\\Games\\Fallout 4");
        assert_eq!(normalize_path("D:\\a\\b\\"), "D:\\a\\b");
    }

    #[test]
    fn shorten_keeps_the_tail() {
        assert_eq!(shorten("short", 10), "short");
        assert_eq!(shorten("0123456789", 8), "...56789");
    }
}
