use dear_app::imgui::Ui;
use mk_core::settings::ToolkitSettings;
use serde_json::{Map, Value};
use tool_window::ToolWindow;

use crate::dock::{DockSlot, DockWindow};
use crate::user_guide::UserGuide;
use crate::workspace::{InitCx, Workspace};

pub struct ToolWorkspace<T: ToolWindow> {
    id: String,
    name: String,
    icon: String,
    tool: T,
}

impl<T: ToolWindow> ToolWorkspace<T> {
    pub fn new(id: &str, name: &str, icon: &str, tool: T) -> Self {
        Self { id: id.into(), name: name.into(), icon: icon.into(), tool }
    }

    pub fn tool(&self) -> &T {
        &self.tool
    }

    pub fn tool_mut(&mut self) -> &mut T {
        &mut self.tool
    }

    fn label(&self) -> String {
        format!("{}##{}", self.name, self.id)
    }
}

pub fn guide_body(name: &str, description: &str) -> String {
    let description = description.trim();
    let intro = if description.is_empty() { format!("Use {name} from this workspace.") } else { description.to_owned() };
    [
        &format!("# {name}"),
        "",
        &intro,
        "",
        "## Quick Start",
        "",
        "1. Fill in the required fields in the tool panel.",
        "2. Choose the input and output paths requested by the tool.",
        "3. Run the tool and watch the status area for progress, errors, and results.",
        "",
        "## Output",
        "",
        "Results, warnings, and errors appear below the tool controls.",
    ]
    .join("\n")
}

impl<T: ToolWindow + 'static> Workspace for ToolWorkspace<T> {
    fn id(&self) -> &str {
        &self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn icon(&self) -> &str {
        &self.icon
    }
    fn dock_windows(&self) -> Vec<DockWindow> {
        vec![DockWindow { label: self.label(), slot: DockSlot::Main, visible_by_default: true }]
    }

    fn draw_window(&mut self, ui: &Ui, _label: &str) -> anyhow::Result<()> {
        self.tool.draw_content(ui);
        self.tool.draw_footer(ui);
        Ok(())
    }

    fn sync_settings(&mut self, settings: &mut ToolkitSettings) -> bool {
        self.tool.sync_settings(settings)
    }

    fn initialize(&mut self, cx: &mut InitCx<'_, '_>) -> anyhow::Result<()> {
        let saved = cx.settings.get_workspace_settings(&self.id);
        self.apply_settings(&saved);
        Ok(())
    }

    fn cleanup(&mut self) {
        self.tool.cleanup();
    }

    fn user_guide(&self) -> Option<UserGuide> {
        Some(UserGuide {
            title: format!("{} User Guide", self.name),
            body: guide_body(&self.name, self.tool.description()),
            window_id: format!("user_guide_{}", self.id),
        })
    }

    fn settings_defaults(&self) -> Map<String, Value> {
        Map::from_iter([(self.tool.id().to_owned(), self.tool.default_settings())])
    }

    fn apply_settings(&mut self, settings: &Map<String, Value>) {
        if let Some(saved) = settings.get(self.tool.id()).filter(|v| v.as_object().is_none_or(|o| !o.is_empty())) {
            self.tool.apply_settings(saved);
        }
    }

    fn collect_settings(&self) -> Map<String, Value> {
        Map::from_iter([(self.tool.id().to_owned(), self.tool.settings())])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fake {
        value: i64,
    }
    impl ToolWindow for Fake {
        fn id(&self) -> &'static str {
            "fake_tool"
        }
        fn title(&self) -> &str {
            "Fake"
        }
        fn default_size(&self) -> [f32; 2] {
            [1.0, 1.0]
        }
        fn draw_content(&mut self, _: &Ui) {}
        fn settings(&self) -> Value {
            json!({"value": self.value})
        }
        fn cleanup(&mut self) {}
        fn default_settings(&self) -> Value {
            json!({"value": 7})
        }
        fn apply_settings(&mut self, saved: &Value) {
            self.value = saved["value"].as_i64().unwrap_or_default();
        }
    }

    #[test]
    fn settings_round_trip_keyed_by_tool_id() {
        let mut ws = ToolWorkspace::new("fake", "Fake", "F", Fake { value: 1 });
        assert_eq!(ws.settings_defaults()["fake_tool"], json!({"value": 7}));
        ws.apply_settings(&json!({"fake_tool": {"value": 42}}).as_object().unwrap().clone());
        assert_eq!(ws.collect_settings()["fake_tool"], json!({"value": 42}));
        ws.apply_settings(&Map::new());
        ws.apply_settings(&json!({"fake_tool": {}}).as_object().unwrap().clone());
        assert_eq!(ws.tool().value, 42);
    }
}
