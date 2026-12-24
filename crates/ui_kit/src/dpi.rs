//! Dear ImGui in physical pixels. dear-app's logical points with a fractional framebuffer scale (125%/150%) land text
//! on half pixels and stretch 3D view textures, so everything renders soft.

use dear_app::imgui::Style;
use dear_app::{EventContext, PrepareFrameContext};
use winit::event::WindowEvent;

/// Call from `Application::prepare_frame`. Fonts (`FontScaleDpi`) rasterize at the final size.
pub fn prepare_frame(context: &mut PrepareFrameContext<'_>) {
    let size = context.window().inner_size();
    let scale = context.window().scale_factor() as f32;
    let io = context.io_mut();
    io.set_display_size([size.width as f32, size.height as f32]);
    io.set_display_framebuffer_scale([1.0, 1.0]);
    apply_scale(context.style_mut(), scale);
}

/// Call from `Application::event`: the platform reported the cursor in points; re-report it in pixels.
pub fn event(context: &mut EventContext<'_>) {
    if let WindowEvent::CursorMoved { position, .. } = *context.event() {
        context.io_mut().add_mouse_pos_event([position.x as f32, position.y as f32]);
    }
}

/// `FontScaleDpi` doubles as the scale the style sizes were last multiplied by.
pub fn apply_scale(style: &mut Style, scale: f32) {
    let current = style.font_scale_dpi();
    if scale > 0.0 && scale != current {
        style.scale_all_sizes(scale / current);
        style.set_font_scale_dpi(scale);
    }
}

#[cfg(test)]
mod tests {
    use dear_app::imgui::Context;

    use super::apply_scale;

    #[test]
    fn scale_multiplies_style_sizes_once_and_tracks_font_dpi() {
        let _imgui = crate::IMGUI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut ctx = Context::create();
        let style = ctx.style_mut();
        style.set_frame_padding([10.0, 6.0]);
        apply_scale(style, 1.5);
        apply_scale(style, 1.5);
        assert_eq!(style.font_scale_dpi(), 1.5);
        assert_eq!(style.frame_padding(), [15.0, 9.0]);
        apply_scale(style, 1.0);
        assert_eq!(style.font_scale_dpi(), 1.0);
        assert_eq!(style.frame_padding(), [10.0, 6.0]);
    }
}
