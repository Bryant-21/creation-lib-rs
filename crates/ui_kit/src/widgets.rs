use std::f32::consts::{FRAC_PI_2, PI};

use dear_app::imgui::{
    ButtonFlags, ChildFlags, StyleColor as C, StyleStackToken, StyleVar, TableColumnFlags, TableFlags, TableOptions,
    TableSizingPolicy, TreeNodeFlags, Ui,
};

use crate::theme::{self, Rgba};

const SEGMENTS: std::num::NonZeroUsize = std::num::NonZeroUsize::new(64).unwrap();

pub fn scaled(ui: &Ui, value: f32) -> f32 {
    value * ui.current_font_size() / 16.0
}

#[must_use]
pub fn dense(ui: &Ui) -> [StyleStackToken<'_>; 2] {
    let pad = [scaled(ui, 4.0), scaled(ui, 2.0)];
    let spacing = ui.push_style_var(StyleVar::ItemSpacing(pad));
    // Arrays drop front to back and ImGui pops in reverse push order, so the last push goes first.
    [ui.push_style_var(StyleVar::FramePadding(pad)), spacing]
}

/// Cell padding for dense row tables: rows keep the pitch their row height sets.
#[must_use]
pub fn dense_cells(ui: &Ui) -> StyleStackToken<'_> {
    ui.push_style_var(StyleVar::CellPadding([scaled(ui, 4.0), 0.0]))
}

pub fn semantic_color(ui: &Ui, role: &str) -> Rgba {
    let slot = match role {
        "accent_text" => return theme::readable(ui.style_color(C::SliderGrab), ui.style_color(C::FrameBg), ui.style_color(C::Text)),
        "accent" => C::SliderGrab,
        "background" => C::WindowBg,
        "surface" => C::ChildBg,
        "input" => C::FrameBg,
        "border" => C::Border,
        "text" => C::Text,
        "muted" => C::TextDisabled,
        _ => {
            let t = theme::tokens();
            return match role {
                "success" => t.success,
                "warning" => t.warning,
                _ => t.error,
            };
        }
    };
    ui.style_color(slot)
}

/// Applies the style's alpha so disabled widgets dim.
fn u32_color(ui: &Ui, rgba: Rgba) -> u32 {
    ui.get_color_u32_from_rgba(rgba)
}

fn blend(a: Rgba, b: Rgba, amount: f32) -> Rgba {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * amount)
}

fn wrapped_size(ui: &Ui, text: &str, wrap: f32) -> [f32; 2] {
    ui.calc_text_size_with_opts(text, false, wrap)
}

/// ImGui multiplies `push_font_with_size`'s base size by the font scales that `scaled` already includes, so divide them out.
fn heading_base_size(size: f32, current_font_size: f32, font_scales: f32) -> f32 {
    size * current_font_size / 16.0 / font_scales
}

pub fn heading(ui: &Ui, text: &str, size: f32) {
    let style = ui.clone_style();
    let base = heading_base_size(size, ui.current_font_size(), style.font_scale_main() * style.font_scale_dpi());
    let _font = ui.push_font_with_size(None, base);
    ui.text_wrapped(text);
}

pub fn status_indicator(ui: &Ui, label: &str, role: &str) {
    let _color = ui.push_style_color(C::Text, semantic_color(ui, role));
    ui.text_wrapped(label);
}

pub fn section(ui: &Ui, id: &str, title: &str, body: impl FnOnce()) {
    ui.child_window(id)
        .child_flags(ChildFlags::BORDERS | ChildFlags::AUTO_RESIZE_Y)
        .build(ui, || {
            heading(ui, title, 17.0);
            ui.spacing();
            body();
        });
}

pub fn navigation_item(ui: &Ui, id: &str, label: &str, selected: bool, icon: &str) -> bool {
    let _id = ui.push_id(id);
    // A window shrunk below its padding has negative room, which Selectable rejects with a panic.
    let width = ui.content_region_avail()[0].max(0.0);
    let (pad_x, pad_y) = (scaled(ui, 12.0), scaled(ui, 8.0));
    let icon_width = if icon.is_empty() { 0.0 } else { scaled(ui, 24.0) };
    let wrap = (width - 2.0 * pad_x - icon_width).max(scaled(ui, 40.0));
    let text = wrapped_size(ui, label, wrap);
    let height = (text[1] + 2.0 * pad_y).max(scaled(ui, 36.0));
    let text_y = (height - text[1]) / 2.0;
    let pos = ui.cursor_screen_pos();
    let clicked = {
        let input = semantic_color(ui, "input");
        let colors = [(C::Header, input), (C::HeaderHovered, blend(input, semantic_color(ui, "surface"), 0.5)), (C::HeaderActive, input)]
            .map(|(slot, color)| ui.push_style_color(slot, color));
        let clicked = ui
            .selectable_config("##select")
            .selected(selected)
            .size([width, height])
            .build();
        pop_in_reverse(colors);
        clicked
    };
    // shortcut: alphas are static targets, not eased over 100 ms; add easing if the snap looks abrupt.
    let alpha = if selected { 1.0 } else if ui.is_item_hovered() { 0.4 } else { 0.0 };
    let draw = ui.get_window_draw_list();
    let mut accent = semantic_color(ui, "accent");
    accent[3] *= alpha;
    draw.add_rect([pos[0], pos[1] + scaled(ui, 8.0)], [pos[0] + scaled(ui, 3.0), pos[1] + height - scaled(ui, 8.0)], u32_color(ui, accent))
        .filled(true)
        .rounding(scaled(ui, 2.0))
        .build();
    let color = ui.get_color_u32(C::Text);
    draw.add_text([pos[0] + pad_x, pos[1] + text_y], color, icon);
    draw.add_text_with_font(ui.current_font(), ui.current_font_size(),
        [pos[0] + pad_x + icon_width, pos[1] + text_y], color, label, wrap, None);
    clicked
}

pub fn toggle(ui: &Ui, label: &str, value: &mut bool) -> bool {
    let pos = ui.cursor_screen_pos();
    let width = ui.content_region_avail()[0];
    let (track_w, track_h, gap) = (scaled(ui, 36.0), scaled(ui, 20.0), scaled(ui, 8.0));
    let text = label.split("##").next().unwrap_or("");
    let wrap = (width - track_w - gap).max(scaled(ui, 20.0));
    let text_h = if text.is_empty() { 0.0 } else { wrapped_size(ui, text, wrap)[1] };
    // As tall as a frame so a toggle lines up with combo and input rows beside it.
    let height = ui.frame_height().max(text_h);
    let pressed = ui.invisible_button_flags(label, [width, height], ButtonFlags::ENABLE_NAV);
    if pressed {
        *value = !*value;
    }
    let draw = ui.get_window_draw_list();
    let top = pos[1] + (height - track_h) / 2.0;
    let track = ui.get_color_u32(if *value { C::SliderGrab } else { C::FrameBg });
    draw.add_rect([pos[0], top], [pos[0] + track_w, top + track_h], track)
        .filled(true)
        .rounding(track_h / 2.0)
        .build();
    let knob_x = pos[0] + if *value { track_w - track_h / 2.0 } else { track_h / 2.0 };
    draw.add_circle([knob_x, top + track_h / 2.0], track_h / 2.0 - scaled(ui, 3.0), ui.get_color_u32(C::Text))
        .filled(true)
        .build();
    if !text.is_empty() {
        draw.add_text_with_font(ui.current_font(), ui.current_font_size(),
            [pos[0] + track_w + gap, pos[1] + (height - text_h) / 2.0], ui.get_color_u32(C::Text), text, wrap, None);
    }
    pressed
}

pub fn ring_stat(ui: &Ui, id: &str, label: &str, fraction: Option<f32>, detail: &str, role: &str) {
    let _id = ui.push_id(id);
    ui.group(|| {
        let diameter = scaled(ui, 72.0);
        let thickness = scaled(ui, 7.0);
        let pos = ui.cursor_screen_pos();
        let center = [pos[0] + diameter / 2.0, pos[1] + diameter / 2.0];
        let radius = (diameter - thickness) / 2.0;
        let draw = ui.get_window_draw_list();
        draw.add_circle(center, radius, ui.get_color_u32(C::FrameBg))
            .num_segments(SEGMENTS)
            .thickness(thickness)
            .build();
        let value = match fraction {
            Some(f) => format!("{:.0}%", f * 100.0),
            None => "—".to_owned(),
        };
        if let Some(f) = fraction.filter(|f| *f > 0.0) {
            draw.path_arc_to(center, radius, -FRAC_PI_2, -FRAC_PI_2 + 2.0 * PI * f.min(1.0), SEGMENTS);
            draw.path_stroke(u32_color(ui, semantic_color(ui, role)), thickness, Default::default());
        }
        let size = ui.calc_text_size(&value);
        draw.add_text([center[0] - size[0] / 2.0, center[1] - size[1] / 2.0], ui.get_color_u32(C::Text), &value);
        ui.dummy([diameter, diameter]);
        if ui.content_region_avail()[0] >= diameter + scaled(ui, 120.0) {
            ui.same_line();
        }
        ui.group(|| {
            ui.text_wrapped(label);
            if !detail.is_empty() {
                status_indicator(ui, detail, "muted");
            }
        });
    });
}

pub fn action_button(ui: &Ui, label: &str, primary: bool, width: f32, height: f32, icon: &str, enabled: bool) -> bool {
    let _disabled = ui.begin_disabled_with_cond(!enabled);
    let mut colors = Vec::new();
    if primary {
        let accent = semantic_color(ui, "accent");
        let luminance = 0.2126 * accent[0] + 0.7152 * accent[1] + 0.0722 * accent[2];
        let text = if luminance > 0.45 { [0.08, 0.08, 0.09, 1.0] } else { [1.0; 4] };
        let lifted = [(accent[0] + 0.08).min(1.0), (accent[1] + 0.08).min(1.0), (accent[2] + 0.08).min(1.0), 1.0];
        colors.push(ui.push_style_color(C::Button, accent));
        colors.push(ui.push_style_color(C::ButtonHovered, lifted));
        colors.push(ui.push_style_color(C::ButtonActive, accent));
        colors.push(ui.push_style_color(C::Text, text));
    }
    let clicked = {
        let _rounding = ui.push_style_var(StyleVar::FrameRounding(scaled(ui, 6.0)));
        let title = label.split("##").next().unwrap_or("");
        let caption = if icon.is_empty() { title.to_owned() } else { format!("{icon}   {title}") };
        let text_size = ui.calc_text_size(&caption);
        let width = if width == 0.0 { text_size[0] + 2.0 * ui.clone_style().frame_padding()[0] } else { width };
        // Keep the native button's ID, focus handling and disabled behavior; draw the icon caption over it.
        let clicked = {
            let _hidden = ui.push_style_color(C::Text, [0.0; 4]);
            ui.button_with_size(label, [width, height])
        };
        let (lo, hi) = (ui.item_rect_min(), ui.item_rect_max());
        let draw = ui.get_window_draw_list();
        let _clip = draw.push_clip_rect(lo, hi, true);
        draw.add_text([(lo[0] + hi[0] - text_size[0]) / 2.0, (lo[1] + hi[1] - text_size[1]) / 2.0],
            ui.get_color_u32(C::Text), &caption);
        clicked
    };
    pop_in_reverse(colors);
    clicked && enabled
}

pub fn set_clipboard(text: &str) {
    let Ok(text) = std::ffi::CString::new(text.replace('\0', "?")) else { return };
    // SAFETY: called during a frame, so an ImGui context is current; ImGui copies the string.
    unsafe { dear_app::imgui::sys::igSetClipboardText(text.as_ptr()) }
}

/// dear-imgui-rs panics unless style tokens are popped last-pushed-first; Vec/array/tuple drops run first-to-last.
fn pop_in_reverse<T>(tokens: impl IntoIterator<Item = T, IntoIter: DoubleEndedIterator>) {
    tokens.into_iter().rev().for_each(drop);
}

pub fn begin_form(ui: &Ui, id: &str, label_width: f32, rows: impl FnOnce()) {
    let width = ui.content_region_avail()[0];
    if let Some(_table) = ui.begin_table_with_flags(id, 2, TableOptions::new().sizing_policy(TableSizingPolicy::FixedFit)) {
        ui.table_setup_column_fixed_width("Label", TableColumnFlags::NONE, scaled(ui, label_width).min(width * 0.36));
        ui.table_setup_column_stretch_weight("Value", TableColumnFlags::NONE, 1.0);
        rows();
    }
}

pub fn form_row_label(ui: &Ui, label: &str) {
    ui.table_next_row();
    ui.table_set_column_index(0);
    ui.align_text_to_frame_padding();
    ui.text_wrapped(label);
    ui.table_set_column_index(1);
}

pub fn combo_field(ui: &Ui, label: &str, items: &[&str], index: &mut usize) -> bool {
    form_row_label(ui, label);
    ui.set_next_item_width(-1.0);
    ui.combo_simple_string(format!("##{label}"), index, items)
}

pub fn path_row(ui: &Ui, label: &str, path: &mut String) -> bool {
    form_row_label(ui, label);
    let button = "Browse…";
    let available = ui.content_region_avail()[0];
    let style = ui.clone_style();
    let button_width = ui.calc_text_size(button)[0] + style.frame_padding()[0] * 2.0;
    let gap = style.item_spacing()[0];
    let inline = available > button_width + gap + scaled(ui, 90.0);
    ui.set_next_item_width(if inline { available - button_width - gap } else { -1.0 });
    ui.input_text(format!("##{label}_path"), path).build();
    if ui.is_item_hovered() {
        ui.set_tooltip(path.as_str());
    }
    if inline {
        ui.same_line();
    }
    ui.button(format!("{button}##{label}_browse"))
}

pub fn expandable_section(ui: &Ui, label: &str, description: &str, body: impl FnOnce()) {
    let pos = ui.cursor_screen_pos();
    let width = ui.content_region_avail()[0].max(1.0);
    let (pad, rounding) = (scaled(ui, theme::PADDING), scaled(ui, theme::ROUNDING));
    let text_width = (width - scaled(ui, 56.0)).max(1.0);
    let title = label.split("##").next().unwrap_or("");
    let title_size = wrapped_size(ui, title, text_width);
    let detail_size = wrapped_size(ui, description, text_width);
    let text_height = title_size[1] + if description.is_empty() { 0.0 } else { detail_size[1] + scaled(ui, 4.0) };
    let height = scaled(ui, 48.0).max(text_height + scaled(ui, 24.0));
    // Raw channel split: a held DrawListMut would panic widgets in `body`, which acquire their own.
    let raw_draw_list = unsafe { dear_app::imgui::sys::igGetWindowDrawList() };
    unsafe {
        dear_app::imgui::sys::ImDrawList_ChannelsSplit(raw_draw_list, 2);
        dear_app::imgui::sys::ImDrawList_ChannelsSetCurrent(raw_draw_list, 1);
    }
    {
        ui.group(|| {
            let expanded = {
                let _padding = ui.push_style_var(StyleVar::FramePadding([0.0, (height - ui.current_font_size()) / 2.0]));
                let _border = ui.push_style_var(StyleVar::FrameBorderSize(0.0));
                let colors = [C::Header, C::HeaderHovered, C::HeaderActive, C::Text, C::NavCursor]
                    .map(|slot| ui.push_style_color(slot, [0.0; 4]));
                let open = ui.collapsing_header(label, TreeNodeFlags::NONE);
                pop_in_reverse(colors);
                open
            };
            let hovered = ui.is_item_hovered();
            let header_end = ui.item_rect_max()[1];
            // shortcut: open/hover are not eased like the Python card; add state-storage animation when needed.
            let (opening, hover) = (if expanded { 1.0 } else { 0.0 }, if hovered { 1.0 } else { 0.0 });
            let accent = semantic_color(ui, "accent");
            let title_color = u32_color(ui, blend(semantic_color(ui, "text"), accent, opening));
            {
                let draw = ui.get_window_draw_list();
                let _clip = draw.push_clip_rect(pos, [pos[0] + width, header_end], true);
                let text_y = pos[1] + (height - text_height) / 2.0;
                draw.add_text_with_font(ui.current_font(), ui.current_font_size(),
                    [pos[0] + pad, text_y], title_color, title, text_width, None);
                if !description.is_empty() {
                    draw.add_text_with_font(ui.current_font(), ui.current_font_size(),
                        [pos[0] + pad, text_y + title_size[1] + scaled(ui, 4.0)],
                        ui.get_color_u32(C::TextDisabled), description, text_width, None);
                }
                let center = [pos[0] + width - scaled(ui, 23.0), pos[1] + height / 2.0];
                let angle = opening * FRAC_PI_2;
                let points: Vec<[f32; 2]> = [(-2.0f32, -4.0f32), (2.0, 0.0), (-2.0, 4.0)]
                    .iter()
                    .map(|&(x, y)| [
                        center[0] + scaled(ui, x * angle.cos() - y * angle.sin()),
                        center[1] + scaled(ui, x * angle.sin() + y * angle.cos()),
                    ])
                    .collect();
                draw.add_polyline(points, title_color).thickness(scaled(ui, 1.5)).build();
            }
            let mut body_open = false;
            if expanded {
                let cell = ui.push_style_var(StyleVar::CellPadding([pad, scaled(ui, 8.0)]));
                if let Some(_table) = ui.begin_table_with_flags("##section_body", 1,
                    TableOptions::new().flags(TableFlags::PAD_OUTER_X | TableFlags::NO_SAVED_SETTINGS).sizing_policy(TableSizingPolicy::StretchSame))
                {
                    body_open = true;
                    ui.table_setup_column_stretch_weight("##content", TableColumnFlags::NONE, 1.0);
                    ui.table_next_column();
                    // The card padding is read by BeginTable and the row start; tables inside the body get the normal one.
                    drop(cell);
                    let _wrap = ui.push_text_wrap_pos(0.0);
                    body();
                }
            }
            let bottom = header_end.max(ui.cursor_screen_pos()[1] - ui.clone_style().item_spacing()[1]);
            unsafe { dear_app::imgui::sys::ImDrawList_ChannelsSetCurrent(raw_draw_list, 0) };
            let draw = ui.get_window_draw_list();
            let surface = blend(semantic_color(ui, "surface"), semantic_color(ui, "input"), hover * 0.5);
            draw.add_rect(pos, [pos[0] + width, bottom], u32_color(ui, surface)).filled(true).rounding(rounding).build();
            let border = blend(semantic_color(ui, "border"), accent, opening * 0.22);
            draw.add_rect(pos, [pos[0] + width, bottom], u32_color(ui, border)).rounding(rounding).build();
            if body_open {
                draw.add_line([pos[0] + pad, header_end], [pos[0] + width - pad, header_end], ui.get_color_u32(C::Border)).build();
            }
            let indicator = [accent[0], accent[1], accent[2], accent[3] * opening];
            draw.add_rect([pos[0], pos[1] + scaled(ui, 12.0)], [pos[0] + scaled(ui, 3.0), header_end - scaled(ui, 12.0)], u32_color(ui, indicator))
                .filled(true)
                .rounding(scaled(ui, 2.0))
                .build();
        });
    }
    unsafe { dear_app::imgui::sys::ImDrawList_ChannelsMerge(raw_draw_list) };
}

pub fn toolbar_button(ui: &Ui, icon_font: Option<dear_app::imgui::FontId>, label: &str) -> bool {
    icon_button(ui, icon_font, label, "", true)
}

/// Also shows while the item is disabled, where users ask why.
pub fn tooltip(ui: &Ui, text: &str) {
    if !text.is_empty() && ui.is_item_hovered_with_flags(dear_app::imgui::ItemHoveredFlags::ALLOW_WHEN_DISABLED) {
        ui.set_tooltip(text);
    }
}

/// Returns false while disabled.
pub fn icon_button(ui: &Ui, icon_font: Option<dear_app::imgui::FontId>, icon: &str, tip: &str, enabled: bool) -> bool {
    let _disabled = ui.begin_disabled_with_cond(!enabled);
    let clicked = {
        let _font = icon_font.map(|font| ui.push_font(font));
        ui.button(icon)
    };
    tooltip(ui, tip);
    clicked && enabled
}

pub fn toolbar_separator(ui: &Ui) {
    ui.same_line();
    ui.text_disabled("|");
    ui.same_line();
}

pub fn value_column(ui: &Ui) -> f32 {
    ui.cursor_pos()[0] + ui.content_region_avail()[0] * 0.4
}

/// `value_x` comes from [`value_column`] so values line up at any tree depth. A label too long for the column puts the
/// control on the next line. Returns the hidden-label ID for the control.
pub fn field_label(ui: &Ui, label: &str, value_x: f32) -> String {
    let shown = label.split_once("##").map_or(label, |(shown, _)| shown);
    let start = ui.cursor_pos()[0];
    ui.align_text_to_frame_padding();
    ui.text(shown);
    if start + ui.calc_text_size(shown)[0] + ui.clone_style().item_spacing()[0] < value_x {
        ui.same_line_with_pos(value_x);
    }
    ui.set_next_item_width(-f32::MIN_POSITIVE);
    format!("##{label}")
}

pub fn grid(ui: &Ui, id: &str, cells: impl FnOnce()) {
    let options = TableOptions::new().sizing_policy(TableSizingPolicy::StretchSame);
    // Half the card padding per side, so the gap between the columns matches the gap to the card border.
    let half = scaled(ui, theme::PADDING / 2.0);
    let cell = ui.push_style_var(StyleVar::CellPadding([half, ui.clone_style().cell_padding()[1]]));
    if let Some(_table) = ui.begin_table_with_flags(id, 2, options) {
        drop(cell);
        cells();
    }
}

pub fn grid_cell(ui: &Ui, label: &str) {
    ui.table_next_column();
    // A table row shares its text baseline, so a frame in one cell would push the next cell's label down.
    ui.align_text_to_frame_padding();
    ui.text_disabled(label);
    ui.set_next_item_width(-f32::MIN_POSITIVE);
}

#[cfg(test)]
mod heading_tests {
    use super::heading_base_size;

    #[test]
    fn heading_scales_with_the_font_once() {
        for scale in [1.0_f32, 1.5, 2.0] {
            let effective = heading_base_size(17.0, 16.0 * scale, scale) * scale;
            assert!((effective - 17.0 * scale).abs() < 1e-4, "scale {scale}: {effective}");
        }
    }
}
