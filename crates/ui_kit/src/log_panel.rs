use dear_app::imgui::{ChildFlags, Ui};

use crate::widgets::{scaled, semantic_color, set_clipboard};

const MAX_ENTRIES: usize = 5000;
const SCROLL_BOTTOM_TOLERANCE: f32 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    const ALL: [Level; 4] = [Level::Debug, Level::Info, Level::Warn, Level::Error];

    pub fn label(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }

    fn role(self) -> &'static str {
        match self {
            Level::Debug => "muted",
            Level::Info => "text",
            Level::Warn => "warning",
            Level::Error => "error",
        }
    }

    pub fn parse(label: &str) -> Level {
        match label {
            "DEBUG" => Level::Debug,
            "WARN" | "WARNING" => Level::Warn,
            "ERROR" | "CRITICAL" => Level::Error,
            _ => Level::Info,
        }
    }
}

pub struct LogPanel {
    entries: Vec<(Level, String)>,
    shown: [bool; 4],
    pub search: String,
    pub autoscroll: bool,
    id: String,
}

impl LogPanel {
    /// `id` namespaces the widget ids so several panels can share a window.
    pub fn new(id: &str) -> Self {
        Self { entries: Vec::new(), shown: [false, true, true, true], search: String::new(), autoscroll: true, id: id.to_owned() }
    }

    pub fn push(&mut self, level: Level, message: impl Into<String>) {
        self.entries.push((level, message.into()));
        if self.entries.len() > MAX_ENTRIES {
            self.entries.drain(..self.entries.len() - MAX_ENTRIES);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Loads a prior log whose lines look like `[INFO] message`; other lines are skipped.
    pub fn load_lines(&mut self, text: &str) {
        for line in text.lines() {
            let Some((label, message)) = line.strip_prefix('[').and_then(|rest| rest.split_once("] ")) else { continue };
            if matches!(label, "DEBUG" | "INFO" | "WARN" | "ERROR") {
                self.push(Level::parse(label), message);
            }
        }
    }

    pub fn set_level_shown(&mut self, level: Level, shown: bool) {
        self.shown[level as usize] = shown;
    }

    pub fn visible(&self) -> impl Iterator<Item = &(Level, String)> {
        let needle = self.search.trim().to_lowercase();
        self.entries.iter().filter(move |(level, message)| {
            self.shown[*level as usize] && (needle.is_empty() || message.to_lowercase().contains(&needle))
        })
    }

    pub fn text(&self) -> String {
        self.visible().map(|(level, message)| format!("[{}] {message}", level.label())).collect::<Vec<_>>().join("\n")
    }

    pub fn draw(&mut self, ui: &Ui) {
        let _id = ui.push_id(self.id.as_str());
        let available = ui.content_region_avail()[0];
        let mut used = 0.0;
        for level in Level::ALL {
            let width = ui.calc_text_size(level.label())[0] + ui.frame_height() + scaled(ui, 16.0);
            if used > 0.0 && used + width <= available {
                ui.same_line();
            } else {
                used = 0.0;
            }
            ui.checkbox(level.label(), &mut self.shown[level as usize]);
            used += width;
        }
        let spacing = ui.clone_style().item_spacing()[0];
        let button_width = |label: &str| ui.calc_text_size(label)[0] + 2.0 * ui.clone_style().frame_padding()[0];
        let autoscroll_width = ui.calc_text_size("Autoscroll")[0] + ui.frame_height() + ui.clone_style().item_inner_spacing()[0];
        let tail = button_width("Clear") + button_width("Copy") + autoscroll_width + 3.0 * spacing;
        let search_min = scaled(ui, 120.0);
        let inline_tail = available - tail >= search_min;
        ui.set_next_item_width(if inline_tail { available - tail } else { -1.0 });
        ui.input_text("##search", &mut self.search).hint("Search the log").build();
        let mut used = button_width("Clear");
        let mut place = |ui: &Ui, width: f32| {
            if inline_tail || used + spacing + width <= available {
                ui.same_line();
                used += spacing + width;
            } else {
                used = width;
            }
        };
        if inline_tail {
            ui.same_line();
        }
        if ui.button("Clear") {
            self.clear();
        }
        place(ui, button_width("Copy"));
        if ui.button("Copy") {
            set_clipboard(&self.text());
        }
        place(ui, autoscroll_width);
        ui.checkbox("Autoscroll", &mut self.autoscroll);
        ui.separator();

        let height = ui.content_region_avail()[1].max(ui.text_line_height_with_spacing() * 4.0);
        let autoscroll = self.autoscroll;
        let entries: Vec<&(Level, String)> = self.visible().collect();
        ui.child_window("##log_scroll").size([0.0, height]).child_flags(ChildFlags::NONE).build(ui, || {
            let follow = autoscroll && ui.scroll_y() >= ui.scroll_max_y() - SCROLL_BOTTOM_TOLERANCE;
            for (level, message) in entries {
                let _color = ui.push_style_color(dear_app::imgui::StyleColor::Text, semantic_color(ui, level.role()));
                ui.text_wrapped(format!("[{}] {message}", level.label()));
            }
            if follow {
                ui.set_scroll_here_y(1.0);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_by_level_and_search() {
        let mut log = LogPanel::new("t");
        log.push(Level::Info, "Extracting archive A");
        log.push(Level::Warn, "missing texture");
        log.push(Level::Error, "failed archive B");
        log.push(Level::Debug, "noise");
        assert_eq!(log.visible().count(), 3);
        log.set_level_shown(Level::Info, false);
        assert_eq!(log.visible().count(), 2);
        log.search = "ARCHIVE".into();
        assert_eq!(log.text(), "[ERROR] failed archive B");
    }

    #[test]
    fn loads_prefixed_lines_and_caps_entries() {
        let mut log = LogPanel::new("t");
        log.load_lines("[INFO] one\nnoise\n[WARN] two\n[ERROR] three");
        assert_eq!(log.len(), 3);
        for i in 0..MAX_ENTRIES + 10 {
            log.push(Level::Info, i.to_string());
        }
        assert_eq!(log.len(), MAX_ENTRIES);
    }
}
