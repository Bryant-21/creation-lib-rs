use std::cell::Cell;
use std::collections::HashMap;

use dear_app::imgui::{Style, StyleColor as C};

pub type Rgba = [f32; 4];

#[derive(Clone, Copy)]
pub struct Tokens {
    pub background: Rgba,
    pub surface: Rgba,
    pub input: Rgba,
    pub border: Rgba,
    pub text: Rgba,
    pub muted: Rgba,
    pub success: Rgba,
    pub warning: Rgba,
    pub error: Rgba,
    pub padding: f32,
    pub gap: f32,
    pub rounding: f32,
    pub body_size: f32,
    pub heading_size: f32,
    pub small_size: f32,
}

pub const PADDING: f32 = 8.0;
pub const GAP: f32 = 8.0;
pub const ROUNDING: f32 = 8.0;

pub fn hex(value: &str) -> Rgba {
    let value = value.trim_start_matches('#');
    let channel = |i: usize| u8::from_str_radix(&value[i..i + 2], 16).unwrap() as f32 / 255.0;
    [channel(0), channel(2), channel(4), 1.0]
}

fn darken(c: Rgba, factor: f32) -> Rgba {
    [c[0] * factor, c[1] * factor, c[2] * factor, 1.0]
}

fn brighten(c: Rgba, amount: f32) -> Rgba {
    [(c[0] + amount).min(1.0), (c[1] + amount).min(1.0), (c[2] + amount).min(1.0), 1.0]
}

fn blend(a: Rgba, b: Rgba, weight: f32) -> Rgba {
    std::array::from_fn(|i| if i < 3 { a[i] * (1.0 - weight) + b[i] * weight } else { 1.0 })
}

fn contrast(a: Rgba, b: Rgba) -> f32 {
    let luminance = |c: Rgba| {
        let linear = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
        0.2126 * linear(c[0]) + 0.7152 * linear(c[1]) + 0.0722 * linear(c[2])
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `color` moved towards `text` until it reads on `background` (4.5:1): theme accents are picked as
/// fills, and several are too dark to be text.
pub fn readable(color: Rgba, background: Rgba, text: Rgba) -> Rgba {
    (0..=10).map(|step| blend(color, text, step as f32 / 10.0)).find(|c| contrast(*c, background) >= 4.5).unwrap_or(text)
}

fn with_alpha(c: Rgba, alpha: f32) -> Rgba {
    [c[0], c[1], c[2], alpha]
}

pub fn appearance_tokens(light: bool) -> Tokens {
    let [background, surface, input, border, text, muted, success, warning, error] = if light {
        ["f3f4f6", "ffffff", "e9ecf0", "cbd0d8", "20242b", "555e6b", "23703c", "855b09", "b42a38"]
    } else {
        ["101114", "222429", "2b2e34", "3a3e46", "eceef2", "a6aeba", "79cd92", "edc575", "f28a91"]
    }
    .map(hex);
    Tokens {
        background, surface, input, border, text, muted, success, warning, error,
        padding: PADDING, gap: GAP, rounding: ROUNDING, body_size: 16.0, heading_size: 21.0, small_size: 14.0,
    }
}

thread_local! {
    static ACTIVE_TOKENS: Cell<Tokens> = Cell::new(appearance_tokens(false));
}

/// Tokens of the theme last passed to [`apply`], including status color overrides.
pub fn tokens() -> Tokens {
    ACTIVE_TOKENS.get()
}

#[derive(Clone, Copy)]
pub struct GameTheme {
    pub id: &'static str,
    pub name: &'static str,
    pub light: bool,
    pub accent: Rgba,
    pub accent_hover: Rgba,
    pub accent_active: Rgba,
    pub inactive: Rgba,
    pub button: Rgba,
    pub button_hover: Rgba,
    pub button_active: Rgba,
    pub tab_overline: Rgba,
    pub tab_selected: Rgba,
    pub header: Rgba,
    pub header_hover: Rgba,
    pub header_active: Rgba,
    pub checkmark: Rgba,
    pub slider_grab: Rgba,
    pub slider_grab_active: Rgba,
    pub resize_grip: Rgba,
    pub resize_grip_hover: Rgba,
    pub resize_grip_active: Rgba,
}

fn make_theme(
    id: &'static str,
    name: &'static str,
    main: &str,
    inactive: &str,
    highlight: &str,
    light: bool,
    checkmark: Option<&str>,
) -> GameTheme {
    let (main, inactive, highlight) = (hex(main), hex(inactive), hex(highlight));
    GameTheme {
        id,
        name,
        light,
        accent: main,
        accent_hover: highlight,
        accent_active: brighten(highlight, 0.10),
        inactive,
        button: darken(main, 0.40),
        button_hover: darken(main, 0.60),
        button_active: main,
        tab_overline: highlight,
        tab_selected: darken(main, 0.50),
        header: darken(main, 0.35),
        header_hover: darken(main, 0.50),
        header_active: darken(highlight, 0.60),
        checkmark: checkmark.map_or(main, hex),
        slider_grab: main,
        slider_grab_active: highlight,
        resize_grip: darken(inactive, 0.50),
        resize_grip_hover: inactive,
        resize_grip_active: main,
    }
}

pub const DEFAULT_THEME_ID: &str = "falloutnv";

pub fn all_themes() -> [GameTheme; 7] {
    [
        make_theme("dracula", "Dracula Dark", "#bd93f9", "#6272a4", "#ff79c6", false, None),
        make_theme("fallout76", "Fallout 76", "#C9A227", "#d8b252", "#f9e390", false, Some("#FFF0BE")),
        make_theme("fallout4", "Fallout 4", "#0b89d5", "#504455", "#34a4d4", false, None),
        make_theme("fallout3", "Fallout 3", "#146c11", "#073605", "#199515", false, None),
        make_theme("falloutnv", "Fallout: New Vegas", "#8F6D17", "#767455", "#b8b37a", false, Some("#FFB642")),
        make_theme("skyrimse", "Skyrim SE", "#806653", "#34221b", "#552a24", false, None),
        make_theme("starfield", "Starfield", "#c72138", "#304c7a", "#e06236", true, None),
    ]
}

pub fn get_theme(id: &str) -> GameTheme {
    let themes = all_themes();
    let fallback = themes.iter().copied().find(|t| t.id == DEFAULT_THEME_ID).unwrap();
    themes.iter().copied().find(|t| t.id == id).unwrap_or(fallback)
}

struct Surfaces {
    window: Rgba,
    child: Rgba,
    popup: Rgba,
    border: Rgba,
    menubar: Rgba,
    scroll: Rgba,
    text: Rgba,
    text_disabled: Rgba,
    separator: Rgba,
    frame: Rgba,
    frame_hovered: Rgba,
    frame_active: Rgba,
    title: Rgba,
    title_active: Rgba,
    title_collapsed: Rgba,
    table_border: Rgba,
    table_border_light: Rgba,
    table_row_alt: Rgba,
    tree_lines: Rgba,
    dock_empty: Rgba,
}

fn surfaces(light: bool, inactive_dark: Rgba) -> Surfaces {
    if light {
        Surfaces {
            window: hex("f4f5f7"),
            child: [0.92, 0.92, 0.94, 1.0],
            popup: [0.98, 0.98, 0.99, 1.0],
            border: [0.75, 0.75, 0.78, 1.0],
            menubar: [0.90, 0.90, 0.92, 1.0],
            scroll: [0.92, 0.92, 0.94, 1.0],
            text: [0.12, 0.12, 0.14, 1.0],
            text_disabled: [0.50, 0.50, 0.52, 1.0],
            separator: [0.78, 0.78, 0.80, 1.0],
            frame: [0.88, 0.88, 0.90, 1.0],
            frame_hovered: [0.84, 0.84, 0.86, 1.0],
            frame_active: [0.80, 0.80, 0.83, 1.0],
            title: [0.90, 0.90, 0.92, 1.0],
            title_active: [0.85, 0.85, 0.88, 1.0],
            title_collapsed: [0.92, 0.92, 0.94, 0.75],
            table_border: [0.75, 0.75, 0.78, 1.0],
            table_border_light: [0.82, 0.82, 0.84, 1.0],
            table_row_alt: [0.0, 0.0, 0.0, 0.03],
            tree_lines: [0.70, 0.70, 0.72, 1.0],
            dock_empty: [0.88, 0.88, 0.90, 1.0],
        }
    } else {
        Surfaces {
            window: [0.12, 0.12, 0.14, 1.0],
            child: [0.10, 0.10, 0.12, 1.0],
            popup: [0.14, 0.14, 0.16, 1.0],
            border: [0.28, 0.28, 0.30, 1.0],
            menubar: [0.14, 0.14, 0.16, 1.0],
            scroll: [0.10, 0.10, 0.12, 1.0],
            text: [0.85, 0.85, 0.85, 1.0],
            text_disabled: [0.50, 0.50, 0.50, 1.0],
            separator: [0.28, 0.28, 0.30, 1.0],
            frame: [0.18, 0.18, 0.20, 1.0],
            frame_hovered: [0.22, 0.22, 0.25, 1.0],
            frame_active: [0.25, 0.25, 0.28, 1.0],
            title: [0.10, 0.10, 0.12, 1.0],
            title_active: inactive_dark,
            title_collapsed: [0.10, 0.10, 0.12, 0.75],
            table_border: [0.28, 0.28, 0.30, 1.0],
            table_border_light: [0.22, 0.22, 0.24, 1.0],
            table_row_alt: [1.0, 1.0, 1.0, 0.045],
            tree_lines: [0.28, 0.28, 0.30, 1.0],
            dock_empty: [0.08, 0.08, 0.10, 1.0],
        }
    }
}

pub fn theme_colors(theme: &GameTheme) -> Vec<(C, Rgba)> {
    let (a, hi, ina) = (theme.accent, theme.accent_hover, theme.inactive);
    let ina_dark = darken(ina, 0.40);
    let ina_mid = darken(ina, 0.60);
    let accent_t = with_alpha(a, 0.40);
    let s = surfaces(theme.light, ina_dark);
    let base = [
        (C::WindowBg, s.window),
        (C::ChildBg, s.child),
        (C::PopupBg, s.popup),
        (C::Border, s.border),
        (C::BorderShadow, [0.0; 4]),
        (C::MenuBarBg, s.menubar),
        (C::ScrollbarBg, s.scroll),
        (C::Text, s.text),
        (C::TextDisabled, s.text_disabled),
        (C::Separator, s.separator),
        (C::ModalWindowDimBg, [0.0, 0.0, 0.0, 0.55]),
        (C::FrameBg, s.frame),
        (C::FrameBgHovered, s.frame_hovered),
        (C::FrameBgActive, s.frame_active),
        (C::TitleBg, s.title),
        (C::TitleBgActive, s.title_active),
        (C::TitleBgCollapsed, s.title_collapsed),
        (C::Button, theme.button),
        (C::ButtonHovered, theme.button_hover),
        (C::ButtonActive, theme.button_active),
        (C::Header, theme.header),
        (C::HeaderHovered, theme.header_hover),
        (C::HeaderActive, theme.header_active),
        (C::Tab, ina_dark),
        (C::TabHovered, darken(a, 0.50)),
        (C::TabSelected, theme.tab_selected),
        (C::TabSelectedOverline, theme.tab_overline),
        (C::TabDimmed, ina_dark),
        (C::TabDimmedSelected, ina_mid),
        (C::TabDimmedSelectedOverline, darken(theme.tab_overline, 0.50)),
        (C::CheckMark, theme.checkmark),
        (C::SliderGrab, theme.slider_grab),
        (C::SliderGrabActive, theme.slider_grab_active),
        (C::ScrollbarGrab, ina_mid),
        (C::ScrollbarGrabHovered, ina),
        (C::ScrollbarGrabActive, a),
        (C::ResizeGrip, theme.resize_grip),
        (C::ResizeGripHovered, theme.resize_grip_hover),
        (C::ResizeGripActive, theme.resize_grip_active),
        (C::SeparatorHovered, ina),
        (C::SeparatorActive, a),
        (C::TextSelectedBg, accent_t),
        (C::NavCursor, a),
        (C::NavWindowingHighlight, [1.0, 1.0, 1.0, 0.70]),
        (C::NavWindowingDimBg, [0.0, 0.0, 0.0, 0.20]),
        (C::DockingPreview, with_alpha(a, 0.70)),
        (C::DockingEmptyBg, s.dock_empty),
        (C::DragDropTarget, hi),
        (C::TableHeaderBg, ina_dark),
        (C::TableBorderStrong, s.table_border),
        (C::TableBorderLight, s.table_border_light),
        (C::TableRowBg, [0.0; 4]),
        (C::TableRowBgAlt, s.table_row_alt),
        (C::PlotLines, a),
        (C::PlotLinesHovered, hi),
        (C::PlotHistogram, a),
        (C::PlotHistogramHovered, hi),
        (C::TextLink, a),
        (C::InputTextCursor, a),
        (C::TreeLines, s.tree_lines),
        (C::UnsavedMarker, a),
        (C::DragDropTargetBg, accent_t),
    ];

    let t = appearance_tokens(theme.light);
    let (muted_accent, hover) = match theme.id {
        "falloutnv" => (hex("795C14"), a),
        "fallout76" => (hex("9B7A1B"), a),
        _ => (blend(t.surface, a, 0.16), blend(t.input, a, 0.20)),
    };
    let nv = theme.id == "falloutnv";
    let control_hover = if nv { hex("604B14") } else { hover };
    let checkbox_background = if nv { hex("514015") } else { muted_accent };
    let modern = [
        (C::WindowBg, t.background),
        (C::ChildBg, t.surface),
        (C::PopupBg, t.surface),
        (C::Text, t.text),
        (C::TextDisabled, t.muted),
        (C::Border, t.border),
        (C::Separator, t.border),
        (C::FrameBg, t.input),
        (C::FrameBgHovered, control_hover),
        (C::FrameBgActive, control_hover),
        (C::CheckboxSelectedBg, checkbox_background),
        (C::Button, t.input),
        (C::ButtonHovered, hover),
        (C::ButtonActive, muted_accent),
        (C::Header, muted_accent),
        (C::HeaderHovered, hover),
        (C::HeaderActive, muted_accent),
        (C::TitleBg, t.background),
        (C::TitleBgActive, t.surface),
        (C::MenuBarBg, t.background),
        (C::Tab, t.surface),
        (C::TabSelected, muted_accent),
        (C::TabHovered, control_hover),
        (C::TabDimmed, t.surface),
        (C::TabDimmedSelected, muted_accent),
        (C::TabSelectedOverline, a),
        (C::TabDimmedSelectedOverline, a),
        (C::TableHeaderBg, t.input),
        (C::TableBorderStrong, t.border),
        (C::TableBorderLight, t.border),
        (C::ScrollbarBg, t.background),
        (C::ScrollbarGrab, t.border),
        (C::ScrollbarGrabHovered, t.muted),
        (C::ScrollbarGrabActive, a),
        (C::DockingEmptyBg, t.background),
    ];
    // Later entries win.
    let mut merged: Vec<(C, Rgba)> = Vec::with_capacity(base.len() + 1);
    for (slot, value) in base.into_iter().chain(modern) {
        match merged.iter_mut().find(|(existing, _)| *existing == slot) {
            Some(entry) => entry.1 = value,
            None => merged.push((slot, value)),
        }
    }
    merged
}

macro_rules! style_color_names {
    ($($name:literal => $slot:ident),* $(,)?) => {
        /// imgui_bundle's snake_case `Col_` names, the keys of the saved color overrides.
        pub const STYLE_COLOR_NAMES: &[(&str, C)] = &[$(($name, C::$slot)),*];
    };
}

style_color_names! {
    "text" => Text, "text_disabled" => TextDisabled, "window_bg" => WindowBg, "child_bg" => ChildBg,
    "popup_bg" => PopupBg, "border" => Border, "border_shadow" => BorderShadow, "frame_bg" => FrameBg,
    "frame_bg_hovered" => FrameBgHovered, "frame_bg_active" => FrameBgActive, "title_bg" => TitleBg,
    "title_bg_active" => TitleBgActive, "title_bg_collapsed" => TitleBgCollapsed, "menu_bar_bg" => MenuBarBg,
    "scrollbar_bg" => ScrollbarBg, "scrollbar_grab" => ScrollbarGrab, "scrollbar_grab_hovered" => ScrollbarGrabHovered,
    "scrollbar_grab_active" => ScrollbarGrabActive, "check_mark" => CheckMark, "checkbox_selected_bg" => CheckboxSelectedBg,
    "slider_grab" => SliderGrab, "slider_grab_active" => SliderGrabActive, "button" => Button,
    "button_hovered" => ButtonHovered, "button_active" => ButtonActive, "header" => Header,
    "header_hovered" => HeaderHovered, "header_active" => HeaderActive, "separator" => Separator,
    "separator_hovered" => SeparatorHovered, "separator_active" => SeparatorActive, "resize_grip" => ResizeGrip,
    "resize_grip_hovered" => ResizeGripHovered, "resize_grip_active" => ResizeGripActive, "tab" => Tab,
    "tab_hovered" => TabHovered, "tab_selected" => TabSelected, "tab_selected_overline" => TabSelectedOverline,
    "tab_dimmed" => TabDimmed, "tab_dimmed_selected" => TabDimmedSelected,
    "tab_dimmed_selected_overline" => TabDimmedSelectedOverline, "docking_preview" => DockingPreview,
    "docking_empty_bg" => DockingEmptyBg, "plot_lines" => PlotLines, "plot_lines_hovered" => PlotLinesHovered,
    "plot_histogram" => PlotHistogram, "plot_histogram_hovered" => PlotHistogramHovered,
    "table_header_bg" => TableHeaderBg, "table_border_strong" => TableBorderStrong,
    "table_border_light" => TableBorderLight, "table_row_bg" => TableRowBg, "table_row_bg_alt" => TableRowBgAlt,
    "text_selected_bg" => TextSelectedBg, "text_link" => TextLink, "tree_lines" => TreeLines,
    "input_text_cursor" => InputTextCursor, "drag_drop_target" => DragDropTarget,
    "drag_drop_target_bg" => DragDropTargetBg, "unsaved_marker" => UnsavedMarker, "nav_cursor" => NavCursor,
    "nav_windowing_highlight" => NavWindowingHighlight, "nav_windowing_dim_bg" => NavWindowingDimBg,
    "modal_window_dim_bg" => ModalWindowDimBg,
}

pub const STATUS_COLOR_NAMES: [&str; 3] = ["status_success", "status_warning", "status_error"];

/// User color overrides for one theme, keyed by `STYLE_COLOR_NAMES` or `STATUS_COLOR_NAMES`.
pub type ColorOverrides = HashMap<String, Rgba>;

/// Drops unknown names, wrong lengths and values outside 0..=1.
pub fn normalize_color_overrides(raw: &HashMap<String, Vec<f64>>) -> ColorOverrides {
    raw.iter()
        .filter(|(name, rgba)| {
            let known = STYLE_COLOR_NAMES.iter().any(|(n, _)| n == name) || STATUS_COLOR_NAMES.contains(&name.as_str());
            known && rgba.len() == 4 && rgba.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v))
        })
        .map(|(name, rgba)| (name.clone(), std::array::from_fn(|i| rgba[i] as f32)))
        .collect()
}

pub fn theme_color_map(theme: &GameTheme, overrides: &ColorOverrides) -> Vec<(&'static str, Rgba)> {
    let defaults = theme_colors(theme);
    let tokens = appearance_tokens(theme.light);
    let status = [tokens.success, tokens.warning, tokens.error];
    STYLE_COLOR_NAMES
        .iter()
        .map(|&(name, slot)| (name, defaults.iter().find(|(s, _)| *s == slot).map_or([0.0; 4], |(_, v)| *v)))
        .chain(STATUS_COLOR_NAMES.into_iter().zip(status))
        .map(|(name, value)| (name, overrides.get(name).copied().unwrap_or(value)))
        .collect()
}

pub fn apply(style: &mut Style, theme: &GameTheme, overrides: &ColorOverrides, scale: f32) {
    let mut active = appearance_tokens(theme.light);
    for (name, value) in theme_color_map(theme, overrides) {
        match name {
            "status_success" => active.success = value,
            "status_warning" => active.warning = value,
            "status_error" => active.error = value,
            _ => {
                if let Some(&(_, slot)) = STYLE_COLOR_NAMES.iter().find(|(n, _)| *n == name) {
                    style.set_color(slot, value);
                }
            }
        }
    }
    ACTIVE_TOKENS.set(active);
    apply_metrics(style, scale);
}

fn apply_metrics(style: &mut Style, s: f32) {
    style.set_window_padding([PADDING * s, PADDING * s]);
    style.set_frame_padding([8.0 * s, 4.0 * s]);
    style.set_item_spacing([GAP * s, 4.0 * s]);
    style.set_item_inner_spacing([8.0 * s, 4.0 * s]);
    style.set_cell_padding([8.0 * s, 4.0 * s]);
    style.set_window_rounding(ROUNDING * s);
    style.set_child_rounding(ROUNDING * s);
    style.set_frame_rounding(6.0 * s);
    style.set_popup_rounding(ROUNDING * s);
    style.set_grab_rounding(4.0 * s);
    style.set_tab_rounding(4.0 * s);
    style.set_tab_bar_overline_size(0.0);
    style.set_scrollbar_rounding(6.0 * s);
    style.set_scrollbar_size(12.0 * s);
    style.set_grab_min_size(10.0 * s);
    style.set_frame_border_size(1.0);
    style.set_child_border_size(1.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_theme_sets_every_style_slot() {
        assert_eq!(STYLE_COLOR_NAMES.len(), C::COUNT);
        for theme in all_themes() {
            assert_eq!(theme_colors(&theme).len(), C::COUNT, "{}", theme.id);
        }
    }

    #[test]
    fn accent_text_reads_on_every_theme() {
        for theme in all_themes() {
            let colors = theme_colors(&theme);
            let slot = |slot: C| colors.iter().find(|(s, _)| *s == slot).unwrap().1;
            for background in [slot(C::FrameBg), slot(C::ChildBg)] {
                let shown = contrast(readable(slot(C::SliderGrab), slot(C::FrameBg), slot(C::Text)), background);
                assert!(shown >= 4.5, "{}: {shown}", theme.id);
            }
        }
    }

    #[test]
    fn overrides_are_validated_and_win() {
        let raw = HashMap::from([
            ("button".to_owned(), vec![1.0, 0.0, 0.0, 1.0]),
            ("bogus".to_owned(), vec![1.0, 0.0, 0.0, 1.0]),
            ("text".to_owned(), vec![2.0, 0.0, 0.0, 1.0]),
            ("status_error".to_owned(), vec![0.0, 1.0, 0.0, 1.0]),
        ]);
        let overrides = normalize_color_overrides(&raw);
        assert_eq!(overrides.len(), 2);
        let map = theme_color_map(&get_theme("dracula"), &overrides);
        assert_eq!(map.iter().find(|(n, _)| *n == "button").unwrap().1, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(map.iter().find(|(n, _)| *n == "status_error").unwrap().1, [0.0, 1.0, 0.0, 1.0]);
    }
}
