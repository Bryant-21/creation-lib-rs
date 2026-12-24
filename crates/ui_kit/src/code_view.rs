use std::sync::LazyLock;

use dear_app::imgui::{ChildFlags, ListClipper, Ui};
use regex::{Regex, RegexBuilder};

pub type Rgba = [f32; 4];

pub const COL_YAML_KEY: Rgba = [0.475, 0.753, 1.0, 1.0];
pub const COL_YAML_FORMKEY: Rgba = [0.910, 0.784, 0.471, 1.0];
pub const COL_YAML_STRING: Rgba = [0.659, 0.847, 0.659, 1.0];
pub const COL_YAML_BOOL: Rgba = [1.0, 0.482, 0.447, 1.0];
pub const COL_YAML_NUMBER: Rgba = [0.941, 0.659, 0.408, 1.0];
pub const COL_YAML_LIST: Rgba = [0.784, 0.659, 0.910, 1.0];
pub const COL_YAML_COMMENT: Rgba = [0.545, 0.580, 0.624, 1.0];
pub const COL_DEFAULT: Rgba = [0.85, 0.85, 0.85, 1.0];

pub const COL_PAP_KEYWORD: Rgba = [1.0, 0.482, 0.447, 1.0];
pub const COL_PAP_TYPE: Rgba = [0.475, 0.753, 1.0, 1.0];
pub const COL_PAP_LITERAL: Rgba = [0.941, 0.659, 0.408, 1.0];
pub const COL_PAP_STRING: Rgba = [0.659, 0.847, 0.659, 1.0];
pub const COL_PAP_COMMENT: Rgba = [0.545, 0.580, 0.624, 1.0];
pub const COL_PAP_FUNC: Rgba = [0.824, 0.659, 1.0, 1.0];

pub fn source_color(source: &str) -> Option<Rgba> {
    Some(match source {
        "records" => [0.314, 0.549, 0.863, 1.0],
        "papyrus" | "wiki" | "function" => [0.314, 0.745, 0.471, 1.0],
        "ck" => [0.863, 0.627, 0.235, 1.0],
        "scripts" => [0.784, 0.471, 0.784, 1.0],
        "havok" => [0.835, 0.424, 0.235, 1.0],
        "nifs" => [0.471, 0.784, 0.784, 1.0],
        "ext_records" => [0.471, 0.549, 0.863, 1.0],
        "ext_scripts" => [0.620, 0.471, 0.784, 1.0],
        "browse" => [0.7, 0.7, 0.7, 1.0],
        _ => return None,
    })
}

type Rules = Vec<(Regex, Rgba)>;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static highlighter pattern")
}

static YAML_RULES: LazyLock<Rules> = LazyLock::new(|| {
    vec![
        (re(r"\b[0-9A-Fa-f]{6}:[A-Za-z0-9_.]+"), COL_YAML_FORMKEY),
        (re(r"^\s*[\w ./<>|-]+\s*:"), COL_YAML_KEY),
        (re(r#""[^"]*""#), COL_YAML_STRING),
        (re(r"'[^']*'"), COL_YAML_STRING),
        (re(r"\b(true|false|null|True|False|Null|NULL)\b"), COL_YAML_BOOL),
        (re(r"\b-?\d+(\.\d+)?\b"), COL_YAML_NUMBER),
        (re(r"^\s*- "), COL_YAML_LIST),
        (re(r"#.*$"), COL_YAML_COMMENT),
    ]
});

const PAP_KEYWORDS: &[&str] = &[
    "scriptname", "extends", "import", "function", "endfunction", "event", "endevent", "state", "endstate", "property",
    "endproperty", "if", "elseif", "else", "endif", "while", "endwhile", "return", "new", "as", "is", "self", "parent",
    "length", "auto", "autoreadonly", "native", "global", "conditional", "hidden", "mandatory", "const", "betaonly",
    "debugonly",
];
const PAP_TYPES: &[&str] = &["int", "float", "bool", "string", "var"];
const PAP_LITERALS: &[&str] = &["true", "false", "none"];

static PAP_RULES: LazyLock<Rules> = LazyLock::new(|| {
    let word = |w: &str| RegexBuilder::new(&format!(r"\b{w}\b")).case_insensitive(true).build().expect("papyrus word");
    let mut rules: Rules = Vec::new();
    rules.extend(PAP_KEYWORDS.iter().map(|w| (word(w), COL_PAP_KEYWORD)));
    rules.extend(PAP_TYPES.iter().map(|w| (word(w), COL_PAP_TYPE)));
    rules.extend(PAP_LITERALS.iter().map(|w| (word(w), COL_PAP_LITERAL)));
    rules.push((re(r#""[^"]*""#), COL_PAP_STRING));
    rules.push((re(r"\b-?\d+(\.\d+)?\b"), COL_PAP_LITERAL));
    rules.push((re(r";.*$"), COL_PAP_COMMENT));
    rules
});

/// Coloured spans per line; later rules win where matches overlap.
pub fn syntax_highlight_yaml(text: &str) -> Vec<Vec<(Rgba, &str)>> {
    text.split('\n').map(|line| highlight_line(line, &YAML_RULES)).collect()
}

pub fn syntax_highlight_papyrus(text: &str) -> Vec<Vec<(Rgba, &str)>> {
    text.split('\n').map(|line| highlight_line(line, &PAP_RULES)).collect()
}

fn highlight_line<'a>(line: &'a str, rules: &[(Regex, Rgba)]) -> Vec<(Rgba, &'a str)> {
    if line.is_empty() {
        return vec![(COL_DEFAULT, "")];
    }
    let mut colors = vec![COL_DEFAULT; line.len()];
    for (pattern, color) in rules {
        for m in pattern.find_iter(line) {
            colors[m.range()].fill(*color);
        }
    }
    let mut spans = Vec::new();
    let mut start = 0;
    for (i, _) in line.char_indices().skip(1) {
        if colors[i] != colors[start] {
            spans.push((colors[start], &line[start..i]));
            start = i;
        }
    }
    spans.push((colors[start], &line[start..]));
    spans
}

/// An empty line still advances the cursor.
pub fn draw_highlighted_text(ui: &Ui, spans: &[(Rgba, &str)]) {
    let mut first = true;
    for (color, text) in spans.iter().filter(|(_, t)| !t.is_empty()) {
        if !first {
            ui.same_line_with_spacing(0.0, 0.0);
        }
        first = false;
        ui.text_colored(*color, text);
    }
    if first {
        ui.text("");
    }
}

pub fn draw_output_log(ui: &Ui, lines: &mut Vec<String>, max_lines: usize, label: &str) {
    if lines.len() > max_lines {
        lines.drain(..lines.len() - max_lines);
    }
    ui.child_window(label).child_flags(ChildFlags::BORDERS).build(ui, || {
        let mut clipper = ListClipper::new(lines.len()).begin(ui);
        while clipper.step() {
            for i in clipper.display_range() {
                ui.text(&lines[i]);
            }
        }
        if ui.scroll_y() >= ui.scroll_max_y() - ui.text_line_height() * 2.0 {
            ui.set_scroll_here_y(1.0);
        }
    });
}

pub fn draw_status_bar(ui: &Ui, left: &str, right: &[(&str, Rgba)]) {
    ui.separator();
    ui.text(left);
    for (text, color) in right.iter().rev() {
        ui.same_line_with_pos(ui.window_width() - (ui.calc_text_size(text)[0] + 16.0));
        ui.text_colored(*color, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn colored<'a>(spans: &[(Rgba, &'a str)], color: Rgba) -> Vec<&'a str> {
        spans.iter().filter(|(c, _)| *c == color).map(|(_, t)| *t).collect()
    }

    #[test]
    fn yaml_key_formkey_string_bool_number_comment() {
        let lines = syntax_highlight_yaml("EditorID: \"Gun\"\nRace: 01A7F2:Fallout4.esm 013746:Fallout4.esm\nFlag: true  # note\n- 12.5");
        assert_eq!(colored(&lines[0], COL_YAML_KEY), ["EditorID:"]);
        assert_eq!(colored(&lines[0], COL_YAML_STRING), ["\"Gun\""]);
        // The later number rule recolours an all-digit object id.
        assert_eq!(colored(&lines[1], COL_YAML_FORMKEY), ["01A7F2:Fallout4.esm", ":Fallout4.esm"]);
        assert_eq!(colored(&lines[1], COL_YAML_NUMBER), ["013746"]);
        assert_eq!(colored(&lines[2], COL_YAML_BOOL), ["true"]);
        assert_eq!(colored(&lines[2], COL_YAML_COMMENT), ["# note"]);
        assert_eq!(colored(&lines[3], COL_YAML_LIST), ["- "]);
        assert_eq!(colored(&lines[3], COL_YAML_NUMBER), ["12.5"]);
        assert_eq!(lines[0].iter().map(|(_, t)| *t).collect::<String>(), "EditorID: \"Gun\"");
    }

    #[test]
    fn papyrus_keywords_are_case_insensitive_and_comments_win() {
        let lines = syntax_highlight_papyrus("ScriptName Foo extends Quest\nInt x = 5 ; if None");
        assert_eq!(colored(&lines[0], COL_PAP_KEYWORD), ["ScriptName", "extends"]);
        assert_eq!(colored(&lines[1], COL_PAP_TYPE), ["Int"]);
        assert_eq!(colored(&lines[1], COL_PAP_LITERAL), ["5"]);
        assert_eq!(colored(&lines[1], COL_PAP_COMMENT), ["; if None"]);
    }

    #[test]
    fn multibyte_text_splits_on_char_boundaries() {
        let lines = syntax_highlight_yaml("Name: \"Café\" ü");
        assert_eq!(lines[0].iter().map(|(_, t)| *t).collect::<String>(), "Name: \"Café\" ü");
    }

}
