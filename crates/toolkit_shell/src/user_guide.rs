use dear_app::imgui::{FontId, Key, StyleVar, Ui};
use ui_kit::markdown::Markdown;

const ICON_CIRCLE_QUESTION: &str = "\u{f059}";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserGuide {
    pub title: String,
    pub body: String,
    pub window_id: String,
}

impl UserGuide {
    /// `None` when the dedented body is blank.
    pub fn from_body(name: &str, id: &str, body: &str) -> Option<Self> {
        let body = dedent(body);
        let body = body.trim();
        (!body.is_empty()).then(|| Self {
            title: format!("{name} User Guide"),
            body: body.to_owned(),
            window_id: format!("user_guide_{id}"),
        })
    }
}

pub fn help_window_label(workspace_id: &str) -> String {
    format!("Help##{workspace_id}")
}

pub fn f1_pressed(ui: &Ui) -> bool {
    ui.is_key_pressed(Key::F1) && !ui.io().want_text_input()
}

pub fn draw_user_guide_menu_item(ui: &Ui, has_guide: bool) -> bool {
    ui.menu_item_enabled_selected("User Guide", Some("F1"), false, has_guide) && has_guide
}

/// True when the guide should toggle.
pub fn draw_help_menu(ui: &Ui, has_guide: bool) -> bool {
    ui.begin_menu("Help").is_some_and(|_menu| draw_user_guide_menu_item(ui, has_guide))
}

pub fn toolbar_help_button(ui: &Ui, icon_font: Option<FontId>, same_line: bool, align_right: bool) -> bool {
    if same_line {
        ui.same_line();
    }
    let width = {
        let _font = icon_font.map(|f| ui.push_font(f));
        square_width(ui, ICON_CIRCLE_QUESTION)
    };
    align_right_by(ui, align_right, width);
    let clicked = {
        let _font = icon_font.map(|f| ui.push_font(f));
        ui.button_with_size(format!("{ICON_CIRCLE_QUESTION}##user_guide"), [width, 0.0])
    };
    ui.set_item_tooltip("User Guide (F1)");
    clicked
}

/// Floating guide window for workspaces without a docked one; clears `open` on close.
pub fn draw_generic_window(ui: &Ui, open: &mut bool, guide: &UserGuide) {
    if !*open {
        return;
    }
    let window_id = if guide.window_id.is_empty() { "user_guide" } else { &guide.window_id };
    let padding = ui.current_font_size() * 0.5;
    // shortcut: the token must pop in the scope it was pushed, so child windows in the body inherit the padding
    // too (popping right after begin would also work); fine while guide markdown has no nested children that care.
    let _padding = ui.push_style_var(StyleVar::WindowPadding([padding, padding]));
    ui.window(format!("{}##{window_id}", guide.title)).opened(open).build(|| {
        Markdown::new(&guide.body).draw(ui);
    });
}

/// With `closable`, a right-aligned "X" button returns true when clicked.
pub fn draw_docked_body(ui: &Ui, guide: &UserGuide, closable: bool) -> bool {
    let mut close = false;
    if closable {
        let width = square_width(ui, "X");
        align_right_by(ui, true, width);
        close = ui.button_with_size("X##close_user_guide", [width, 0.0]);
        ui.set_item_tooltip("Close User Guide");
        ui.separator();
    }
    Markdown::new(&guide.body).draw(ui);
    close
}

fn square_width(ui: &Ui, text: &str) -> f32 {
    ui.frame_height().max(ui.calc_text_size(text)[0] + ui.clone_style().frame_padding()[0] * 2.0)
}

fn align_right_by(ui: &Ui, align_right: bool, width: f32) {
    let avail = ui.content_region_avail_width();
    if align_right && avail > width {
        ui.set_cursor_pos_x(ui.cursor_pos()[0] + avail - width);
    }
}

/// Python `textwrap.dedent`: drops the whitespace prefix shared by every non-blank line.
fn dedent(text: &str) -> String {
    let prefix = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| &l[..l.len() - l.trim_start().len()])
        .reduce(|a, b| &a[..a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()])
        .unwrap_or("");
    text.lines()
        .map(|l| if l.trim().is_empty() { "" } else { &l[prefix.len()..] })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_body_has_no_guide() {
        assert_eq!(UserGuide::from_body("X", "x", "  \n\t\n"), None);
    }

    #[test]
    fn guide_title_and_window_id_follow_base_workspace() {
        let g = UserGuide::from_body("Example", "example", "\n    Example guide body.\n      indented\n").unwrap();
        assert_eq!(g.title, "Example User Guide");
        assert_eq!(g.window_id, "user_guide_example");
        assert_eq!(g.body, "Example guide body.\n  indented");
    }

}
