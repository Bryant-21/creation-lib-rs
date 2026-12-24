pub mod chrome;
pub mod job;

use mk_core::settings::ToolkitSettings;
use serde_json::{Map, Value};
use ui_kit::dear_app::imgui::Ui;

pub trait ToolWindow {
    fn id(&self) -> &'static str;
    fn title(&self) -> &str;
    fn default_size(&self) -> [f32; 2];
    fn draw_content(&mut self, ui: &Ui);
    fn settings(&self) -> Value;
    fn cleanup(&mut self);
    fn draw_footer(&mut self, _ui: &Ui) {}
    /// One-paragraph summary for a workspace's generated user guide.
    fn description(&self) -> &str {
        ""
    }
    fn default_settings(&self) -> Value {
        Value::Object(Map::new())
    }
    fn apply_settings(&mut self, _saved: &Value) {}
    /// Writes pending changes into the shell's settings object; true makes the host save it.
    fn sync_settings(&mut self, _settings: &mut ToolkitSettings) -> bool {
        false
    }
}

struct Entry {
    tool: Box<dyn ToolWindow>,
    visible: bool,
}

#[derive(Default)]
pub struct ToolHost {
    entries: Vec<Entry>,
}

impl ToolHost {
    pub fn add(&mut self, tool: Box<dyn ToolWindow>) {
        self.entries.push(Entry { tool, visible: false });
    }

    pub fn set_visible(&mut self, id: &str, visible: bool) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.tool.id() == id) {
            e.visible = visible;
        }
    }

    pub fn is_visible(&self, id: &str) -> bool {
        self.entries.iter().any(|e| e.tool.id() == id && e.visible)
    }

    pub fn draw(&mut self, ui: &Ui) {
        for e in &mut self.entries {
            let (title, id, size) = (e.tool.title().to_owned(), e.tool.id(), e.tool.default_size());
            let tool = &mut e.tool;
            chrome::draw_window(ui, &title, id, size, &mut e.visible, || {
                tool.draw_content(ui);
                tool.draw_footer(ui);
            });
        }
    }

    pub fn collect_settings(&self) -> Value {
        Value::Object(self.entries.iter().map(|e| (e.tool.id().to_owned(), e.tool.settings())).collect::<Map<_, _>>())
    }

    pub fn cleanup(&mut self) {
        self.entries.iter_mut().for_each(|e| e.tool.cleanup());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    struct Fake(&'static str, Rc<Cell<bool>>);
    impl ToolWindow for Fake {
        fn id(&self) -> &'static str {
            self.0
        }
        fn title(&self) -> &str {
            "Fake"
        }
        fn default_size(&self) -> [f32; 2] {
            [1.0, 2.0]
        }
        fn draw_content(&mut self, _: &Ui) {}
        fn settings(&self) -> Value {
            serde_json::json!({"k": self.0})
        }
        fn cleanup(&mut self) {
            self.1.set(true);
        }
    }

    #[test]
    fn host_visibility_settings_cleanup() {
        let flag = Rc::new(Cell::new(false));
        let mut host = ToolHost::default();
        host.add(Box::new(Fake("a", flag.clone())));
        assert!(!host.is_visible("a"));
        host.set_visible("a", true);
        assert!(host.is_visible("a"));
        assert_eq!(host.collect_settings(), serde_json::json!({"a": {"k": "a"}}));
        host.cleanup();
        assert!(flag.get());
        assert_eq!(chrome::window_label("Texture Upgrader", "texture_upgrader"), "Texture Upgrader###tool_texture_upgrader");
    }
}
