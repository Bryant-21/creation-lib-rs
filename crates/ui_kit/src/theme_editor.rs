use std::collections::HashMap;

use dear_app::imgui::{
    ChildFlags, Condition, TableColumnFlags, TableFlags, TableOptions, TableSizingPolicy, Ui, WindowFlags,
    ColorDisplayMode, Key,
};

use crate::theme::{self, ColorOverrides, Rgba};
use crate::widgets::{action_button, heading, scaled, status_indicator};

const TAB_LABELS: [(&str, &str); 5] = [
    ("tab", "Tab \u{b7} unselected"),
    ("tab_selected", "Tab \u{b7} selected, focused"),
    ("tab_dimmed", "Tab \u{b7} unselected, unfocused"),
    ("tab_dimmed_selected", "Tab \u{b7} selected, unfocused"),
    ("tab_hovered", "Tab \u{b7} hovered"),
];
const GROUPS: [&str; 8] = ["All colors", "Tabs", "Surfaces", "Text", "Controls", "Tables", "Status", "Other"];

pub fn color_group(name: &str) -> &'static str {
    if name == "tab" || name.starts_with("tab_") {
        "Tabs"
    } else if name.starts_with("table_") {
        "Tables"
    } else if name.starts_with("status_") {
        "Status"
    } else if name.starts_with("text") || name.starts_with("nav_") {
        "Text"
    } else if ["window_", "child_", "popup_", "title_", "menu_", "border", "docking_"].iter().any(|p| name.starts_with(p)) {
        "Surfaces"
    } else if ["frame_", "button", "header", "check", "slider_", "scrollbar_", "separator", "resize_"]
        .iter()
        .any(|p| name.starts_with(p))
    {
        "Controls"
    } else {
        "Other"
    }
}

pub fn color_label(name: &str) -> String {
    if let Some((_, label)) = TAB_LABELS.iter().find(|(key, _)| *key == name) {
        return (*label).to_owned();
    }
    let spaced = name.replace("_bg", "_background").replace('_', " ");
    let mut chars = spaced.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// Returns the new theme id when the user picked a different theme.
pub fn draw_theme_selector(ui: &Ui, current_id: &str) -> Option<&'static str> {
    let mut picked = None;
    for theme in theme::all_themes() {
        let swatch = ui.text_line_height();
        let pos = ui.cursor_screen_pos();
        ui.get_window_draw_list()
            .add_rect([pos[0], pos[1] + 2.0], [pos[0] + swatch, pos[1] + 2.0 + swatch], ui.get_color_u32_from_rgba(theme.accent))
            .filled(true)
            .rounding(2.0)
            .build();
        ui.set_cursor_pos_x(ui.cursor_pos_x() + swatch + 8.0);
        let selected = theme.id == current_id;
        if ui.selectable_config(theme.name).selected(selected).build() && !selected {
            picked = Some(theme.id);
        }
    }
    picked
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorResult {
    Save,
    Cancel,
}

pub struct ThemeEditor {
    pub is_open: bool,
    pending_open: bool,
    theme_id: &'static str,
    overrides: HashMap<String, ColorOverrides>,
    search: String,
    group: usize,
    preview_checked: bool,
    preview_value: f32,
}

impl Default for ThemeEditor {
    fn default() -> Self {
        Self {
            is_open: false,
            pending_open: false,
            theme_id: theme::DEFAULT_THEME_ID,
            overrides: HashMap::new(),
            search: String::new(),
            group: 0,
            preview_checked: true,
            preview_value: 0.65,
        }
    }
}

impl ThemeEditor {
    pub fn open(&mut self, theme_id: &str, overrides: HashMap<String, ColorOverrides>) {
        self.theme_id = theme::get_theme(theme_id).id;
        self.overrides = overrides;
        self.search.clear();
        self.group = 0;
        self.is_open = true;
        self.pending_open = true;
    }

    pub fn theme_id(&self) -> &'static str {
        self.theme_id
    }

    /// The host applies them each frame for the live preview and persists them on Save.
    pub fn overrides(&self) -> &HashMap<String, ColorOverrides> {
        &self.overrides
    }

    pub fn current_overrides(&self) -> ColorOverrides {
        self.overrides.get(self.theme_id).cloned().unwrap_or_default()
    }

    pub fn set_color(&mut self, name: &str, rgba: Rgba) {
        self.overrides.entry(self.theme_id.to_owned()).or_default().insert(name.to_owned(), rgba);
    }

    pub fn reset_color(&mut self, name: &str) {
        if let Some(map) = self.overrides.get_mut(self.theme_id) {
            map.remove(name);
        }
    }

    pub fn reset_theme(&mut self) {
        self.overrides.remove(self.theme_id);
    }

    pub fn visible_colors(&self) -> Vec<(&'static str, Rgba)> {
        let query = self.search.trim().to_lowercase();
        let group = GROUPS[self.group];
        theme::theme_color_map(&theme::get_theme(self.theme_id), &self.current_overrides())
            .into_iter()
            .filter(|(name, _)| {
                (group == "All colors" || color_group(name) == group)
                    && format!("{name} {}", color_label(name)).to_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn draw(&mut self, ui: &Ui) -> Option<EditorResult> {
        if !self.is_open {
            return None;
        }
        if self.pending_open {
            ui.open_popup("Theme##theme_modal");
            self.pending_open = false;
        }
        let work = ui.main_viewport().work_size();
        // SAFETY: plain ImGui call during a frame; applies to the next Begin (the modal below).
        unsafe {
            dear_app::imgui::sys::igSetNextWindowSize(
                [(scaled(ui, 1100.0)).min(work[0] - scaled(ui, 32.0)), (scaled(ui, 730.0)).min(work[1] - scaled(ui, 32.0))].into(),
                Condition::Appearing as i32,
            );
        }
        let _popup = ui
            .begin_modal_popup_config("Theme##theme_modal")
            .flags(WindowFlags::NO_SCROLLBAR | WindowFlags::NO_SCROLL_WITH_MOUSE)
            .begin()?;

        let mut result = None;
        heading(ui, "Theme colors", 21.0);
        ui.text_wrapped("Preview changes live. Save keeps your colors for each theme; Cancel restores them.");
        ui.set_next_item_width(scaled(ui, 280.0));
        let themes = theme::all_themes();
        let names: Vec<&str> = themes.iter().map(|t| t.name).collect();
        let mut index = themes.iter().position(|t| t.id == self.theme_id).unwrap_or(0);
        if ui.combo_simple_string("##theme_preset", &mut index, &names) {
            self.theme_id = themes[index].id;
        }
        ui.same_line();
        ui.text_disabled(format!("{} customized colors", self.current_overrides().len()));
        ui.spacing();

        let style = ui.clone_style();
        let footer = ui.frame_height() + 3.0 * style.item_spacing()[1] + 2.0 * style.cell_padding()[1] + 1.0;
        let height = (ui.content_region_avail()[1] - footer).max(1.0);
        if let Some(_table) = ui.begin_table_with_flags(
            "##theme_layout",
            2,
            TableOptions::new().flags(TableFlags::RESIZABLE).sizing_policy(TableSizingPolicy::StretchProp),
        ) {
            ui.table_setup_column_stretch_weight("Colors", TableColumnFlags::NONE, 0.64);
            ui.table_setup_column_stretch_weight("Preview", TableColumnFlags::NONE, 0.36);
            ui.table_next_column();
            ui.child_window("##theme_color_panel")
                .size([0.0, height])
                .flags(WindowFlags::NO_BACKGROUND | WindowFlags::NO_SCROLLBAR | WindowFlags::NO_SCROLL_WITH_MOUSE)
                .build(ui, || self.draw_colors(ui));
            ui.table_next_column();
            ui.child_window("##theme_preview")
                .size([0.0, height])
                .child_flags(ChildFlags::BORDERS)
                .build(ui, || self.draw_preview(ui));
        }

        ui.separator();
        if action_button(ui, "Reset theme colors", false, 0.0, 0.0, "", true) {
            self.reset_theme();
        }
        ui.same_line();
        let right = ui.cursor_pos_x() + ui.content_region_avail()[0];
        ui.set_cursor_pos_x(ui.cursor_pos_x().max(right - scaled(ui, 224.0) - style.item_spacing()[0]));
        if action_button(ui, "Cancel", false, scaled(ui, 104.0), 0.0, "", true) {
            result = Some(EditorResult::Cancel);
        }
        ui.same_line();
        if action_button(ui, "Save", true, scaled(ui, 120.0), 0.0, "", true) {
            result = Some(EditorResult::Save);
        }
        if ui.is_key_pressed(Key::Escape) {
            result = Some(EditorResult::Cancel);
        }
        if result.is_some() {
            self.is_open = false;
            ui.close_current_popup();
        }
        result
    }

    fn draw_colors(&mut self, ui: &Ui) {
        ui.set_next_item_width(-1.0);
        ui.input_text("##color_search", &mut self.search).hint("Find a color, e.g. tab_selected or background").build();
        ui.set_next_item_width(-1.0);
        ui.combo_simple_string("##color_group", &mut self.group, &GROUPS);
        let colors = self.visible_colors();
        ui.text_disabled(format!("{} colors \u{b7} hex / RGBA \u{b7} click a swatch to open its picker", colors.len()));
        let options = TableOptions::new()
            .flags(TableFlags::SCROLL_Y | TableFlags::ROW_BG)
            .sizing_policy(TableSizingPolicy::StretchProp);
        let Some(_table) = ui.begin_table_with_flags("##theme_colors", 3, options) else { return };
        ui.table_setup_column_stretch_weight("Color", TableColumnFlags::NONE, 1.0);
        ui.table_setup_column_fixed_width("Value", TableColumnFlags::NONE, scaled(ui, 154.0));
        ui.table_setup_column_fixed_width("", TableColumnFlags::NONE, scaled(ui, 58.0));
        ui.table_setup_scroll_freeze(0, 1);
        ui.table_headers_row();
        let customized = self.current_overrides();
        let mut edits = Vec::new();
        let mut resets = Vec::new();
        for (name, mut rgba) in colors {
            let _id = ui.push_id(name);
            ui.table_next_row();
            ui.table_set_column_index(0);
            ui.align_text_to_frame_padding();
            ui.text_wrapped(color_label(name));
            ui.set_item_tooltip(if name.contains("overline") { format!("{name}\nTab overlines are disabled.") } else { name.to_owned() });
            ui.table_set_column_index(1);
            ui.set_next_item_width(-1.0);
            if ui.color_edit4_config("##value", &mut rgba).display_mode(ColorDisplayMode::Hex).build() {
                edits.push((name, rgba));
            }
            ui.table_set_column_index(2);
            let _disabled = ui.begin_disabled_with_cond(!customized.contains_key(name));
            if ui.button("Reset") {
                resets.push(name);
            }
        }
        for (name, rgba) in edits {
            self.set_color(name, rgba);
        }
        for name in resets {
            self.reset_color(name);
        }
    }

    fn draw_preview(&mut self, ui: &Ui) {
        heading(ui, "Tab backgrounds", 17.0);
        ui.text_wrapped("Selected and hovered tabs have separate background colors. Click a sample to find its color.");
        let colors = theme::theme_color_map(&theme::get_theme(self.theme_id), &self.current_overrides());
        for (name, label) in TAB_LABELS {
            let color = colors.iter().find(|(n, _)| *n == name).map_or([0.0; 4], |(_, c)| *c);
            if ui.color_button_config(format!("{label}##{name}"), color).size([scaled(ui, 52.0), scaled(ui, 26.0)]).build() {
                self.search = name.to_owned();
                self.group = 1;
            }
            ui.same_line();
            ui.text_wrapped(label.trim_start_matches("Tab \u{b7} "));
        }
        ui.spacing();
        ui.separator();
        heading(ui, "Controls", 17.0);
        action_button(ui, "Button", false, 0.0, 0.0, "", true);
        ui.same_line();
        action_button(ui, "Primary", true, 0.0, 0.0, "", true);
        ui.checkbox("Checkbox", &mut self.preview_checked);
        ui.set_next_item_width(-1.0);
        ui.slider_f32("##preview_slider", &mut self.preview_value, 0.0, 1.0);
        ui.progress_bar(self.preview_value).size([-1.0, 0.0]).overlay_text("Progress").build();
        for (role, label) in [("success", "Success"), ("warning", "Warning"), ("error", "Error")] {
            status_indicator(ui, label, role);
        }
        ui.spacing();
        ui.text_wrapped("Check mark sets the tick color. Slider grab controls the shared accent. Text, surfaces and status colors can also be customized here.");
    }
}

/// Settings JSON (`theme_colors`: theme id -> name -> `[r, g, b, a]`) to the editor's typed overrides.
pub fn overrides_from_settings(raw: &serde_json::Map<String, serde_json::Value>) -> HashMap<String, ColorOverrides> {
    raw.iter()
        .filter_map(|(theme_id, colors)| {
            let colors: HashMap<String, Vec<f64>> = colors
                .as_object()?
                .iter()
                .filter_map(|(name, rgba)| {
                    Some((name.clone(), rgba.as_array()?.iter().map(|v| v.as_f64()).collect::<Option<Vec<_>>>()?))
                })
                .collect();
            Some((theme_id.clone(), theme::normalize_color_overrides(&colors)))
        })
        .collect()
}

pub fn overrides_to_settings(overrides: &HashMap<String, ColorOverrides>) -> serde_json::Map<String, serde_json::Value> {
    overrides
        .iter()
        .filter(|(_, colors)| !colors.is_empty())
        .map(|(theme_id, colors)| {
            let colors = colors.iter().map(|(name, rgba)| (name.clone(), serde_json::json!(rgba))).collect();
            (theme_id.clone(), serde_json::Value::Object(colors))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_override_and_reset_per_theme() {
        let mut editor = ThemeEditor::default();
        editor.open("dracula", HashMap::new());
        editor.set_color("button", [1.0, 0.0, 0.0, 1.0]);
        let colors = editor.visible_colors();
        assert_eq!(colors.iter().find(|(n, _)| *n == "button").unwrap().1, [1.0, 0.0, 0.0, 1.0]);
        editor.reset_color("button");
        assert!(editor.current_overrides().is_empty());
        editor.set_color("button", [0.0; 4]);
        editor.reset_theme();
        assert!(editor.overrides().is_empty());
    }

    #[test]
    fn settings_round_trip() {
        let mut editor = ThemeEditor::default();
        editor.open("fallout4", HashMap::new());
        editor.set_color("window_bg", [0.25, 0.5, 0.75, 1.0]);
        let json = overrides_to_settings(editor.overrides());
        assert_eq!(overrides_from_settings(&json), *editor.overrides());
    }

}
