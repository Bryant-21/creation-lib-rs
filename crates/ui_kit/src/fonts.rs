use std::cell::Cell;

use dear_app::imgui::{Context, FontId, FontSource, Ui};

use crate::theme;

const ROBOTO: &[u8] = include_bytes!("../assets/fonts/Roboto-Regular.ttf");
const ROBOTO_BOLD: &[u8] = include_bytes!("../assets/fonts/Roboto-Bold.ttf");
const ROBOTO_ITALIC: &[u8] = include_bytes!("../assets/fonts/Roboto-RegularItalic.ttf");
const ROBOTO_BOLD_ITALIC: &[u8] = include_bytes!("../assets/fonts/Roboto-BoldItalic.ttf");
const INCONSOLATA: &[u8] = include_bytes!("../assets/fonts/Inconsolata-Medium.ttf");
const FONT_AWESOME: &[u8] = include_bytes!("../assets/fonts/Font_Awesome_7_Free-Solid-900.otf");

/// The small (14 px) role is a size, not a font: see [`push_small`].
#[derive(Clone, Copy)]
pub struct UiFonts {
    pub body: FontId,
    pub bold: FontId,
    pub italic: FontId,
    pub bold_italic: FontId,
    pub mono: FontId,
}

thread_local! {
    static INSTALLED: Cell<Option<UiFonts>> = const { Cell::new(None) };
}

pub fn ui_fonts() -> Option<UiFonts> {
    INSTALLED.get()
}

/// Rasterized by FreeType (the `freetype` feature).
pub fn install(ctx: &mut Context) -> UiFonts {
    let size = theme::appearance_tokens(false).body_size;
    let atlas = ctx.font_atlas();
    // SAFETY: the font bytes are 'static, so they outlive the atlas.
    let (body, bold, italic, bold_italic, mono) = unsafe {
        (
            atlas.add_font(&[FontSource::ttf_data_with_size(ROBOTO, size), FontSource::ttf_data_with_size(FONT_AWESOME, size)]),
            atlas.add_font(&[FontSource::ttf_data_with_size(ROBOTO_BOLD, size)]),
            atlas.add_font(&[FontSource::ttf_data_with_size(ROBOTO_ITALIC, size)]),
            atlas.add_font(&[FontSource::ttf_data_with_size(ROBOTO_BOLD_ITALIC, size)]),
            atlas.add_font(&[FontSource::ttf_data_with_size(INCONSOLATA, size)]),
        )
    };
    let fonts = UiFonts { body, bold, italic, bold_italic, mono };
    INSTALLED.set(Some(fonts));
    fonts
}

/// Scales `tokens.small_size` (14 px) with the current font like `widgets::scaled`.
pub fn push_small(ui: &Ui) -> dear_app::imgui::FontStackToken<'_> {
    ui.push_font_with_size(None, theme::tokens().small_size * ui.current_font_size() / theme::tokens().body_size)
}

/// Falls back to the current font if [`install`] has not run.
pub fn push_mono(ui: &Ui) -> dear_app::imgui::FontStackToken<'_> {
    ui.push_font_with_size(ui_fonts().map(|f| f.mono), ui.current_font_size())
}
