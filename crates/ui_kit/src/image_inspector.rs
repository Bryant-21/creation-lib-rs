use dear_app::imgui::{
    Context, DrawListMut, ManagedTextureId, MouseButton, StyleColor as C, TextureFormat, Ui,
    texture::{OwnedTextureData, TextureDataError},
};

use crate::widgets::scaled;

const MIN_ZOOM: f32 = 0.02;
const MAX_ZOOM: f32 = 128.0;
/// Below this zoom the GPU texture is drawn (smooth); above it each pixel is a crisp rectangle.
const PIXEL_RECT_ZOOM: f32 = 6.0;
const PIXEL_VALUE_ZOOM: f32 = 44.0;

/// Implemented by a bare `Context` (screenshots, tests) and dear-app's `PrepareFrameContext`, which never
/// hands out `&mut Context`.
pub trait TextureRegistry {
    fn register_texture(&mut self, texture: OwnedTextureData) -> ManagedTextureId;
    fn remove_texture(&mut self, id: ManagedTextureId);
}

impl TextureRegistry for Context {
    fn register_texture(&mut self, texture: OwnedTextureData) -> ManagedTextureId {
        Context::register_texture(self, texture)
    }
    fn remove_texture(&mut self, id: ManagedTextureId) {
        let _ = Context::remove_texture(self, id);
    }
}

impl TextureRegistry for dear_app::PrepareFrameContext<'_> {
    fn register_texture(&mut self, texture: OwnedTextureData) -> ManagedTextureId {
        dear_app::PrepareFrameContext::register_texture(self, texture)
    }
    fn remove_texture(&mut self, id: ManagedTextureId) {
        let _ = dear_app::PrepareFrameContext::remove_texture(self, id);
    }
}

pub struct ImageInspector {
    texture: ManagedTextureId,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    zoom: f32,
    /// Image-space point shown at the viewport center.
    center: [f32; 2],
    fit_pending: bool,
}

impl ImageInspector {
    pub fn new(ctx: &mut dyn TextureRegistry, width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, TextureDataError> {
        let texture = OwnedTextureData::from_pixels(TextureFormat::RGBA32, width, height, &rgba)?;
        Ok(Self {
            texture: ctx.register_texture(texture),
            width,
            height,
            pixels: rgba,
            zoom: 1.0,
            center: [width as f32 / 2.0, height as f32 / 2.0],
            fit_pending: true,
        })
    }

    /// Retires the texture; call before dropping the inspector or replacing its image.
    pub fn release(self, ctx: &mut dyn TextureRegistry) {
        ctx.remove_texture(self.texture);
    }

    pub fn size(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let at = ((y * self.width + x) * 4) as usize;
        self.pixels.get(at..at + 4)?.try_into().ok()
    }

    pub fn fit(&mut self) {
        self.fit_pending = true;
    }

    pub fn set_view(&mut self, zoom: f32, center: [f32; 2]) {
        self.zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.center = center;
        self.fit_pending = false;
    }

    pub fn actual_size(&mut self) {
        self.zoom = 1.0;
        self.center = [self.width as f32 / 2.0, self.height as f32 / 2.0];
    }

    /// A non-positive axis of `size` fills the rest.
    pub fn draw(&mut self, ui: &Ui, id: &str, size: [f32; 2]) {
        let _id = ui.push_id(id);
        let readout_slot = ui.cursor_screen_pos();
        if ui.button("Fit") {
            self.fit();
        }
        ui.same_line();
        if ui.button("100%") {
            self.actual_size();
        }
        ui.same_line();
        ui.text_disabled(format!("{:.0}%  {}x{}", self.zoom * 100.0, self.width, self.height));
        let readout_x = ui.item_rect_max()[0] + scaled(ui, 16.0);

        let avail = ui.content_region_avail();
        let size = [if size[0] > 0.0 { size[0] } else { avail[0] }, if size[1] > 0.0 { size[1] } else { avail[1] }];
        let origin = ui.cursor_screen_pos();
        let viewport_center = [origin[0] + size[0] / 2.0, origin[1] + size[1] / 2.0];
        ui.invisible_button("##viewport", size);
        let hovered = ui.is_item_hovered();

        if self.fit_pending && size[0] > 1.0 && size[1] > 1.0 {
            self.zoom = (size[0] / self.width as f32).min(size[1] / self.height as f32).clamp(MIN_ZOOM, MAX_ZOOM);
            self.center = [self.width as f32 / 2.0, self.height as f32 / 2.0];
            self.fit_pending = false;
        }
        let mouse = ui.mouse_pos();
        if hovered {
            let wheel = ui.io().mouse_wheel();
            if wheel != 0.0 {
                let under = self.to_image(mouse, viewport_center);
                self.zoom = (self.zoom * 1.15f32.powf(wheel)).clamp(MIN_ZOOM, MAX_ZOOM);
                self.center = [
                    under[0] - (mouse[0] - viewport_center[0]) / self.zoom,
                    under[1] - (mouse[1] - viewport_center[1]) / self.zoom,
                ];
            }
        }
        if ui.is_item_active() && (ui.is_mouse_dragging(MouseButton::Left) || ui.is_mouse_dragging(MouseButton::Middle)) {
            let delta = ui.io().mouse_delta();
            self.center = [self.center[0] - delta[0] / self.zoom, self.center[1] - delta[1] / self.zoom];
        }

        let view_max = [origin[0] + size[0], origin[1] + size[1]];
        let draw = ui.get_window_draw_list();
        draw.add_rect(origin, view_max, ui.get_color_u32(C::FrameBg)).filled(true).build();
        {
            let _clip = draw.push_clip_rect(origin, view_max, true);
            self.draw_pixels(ui, &draw, origin, view_max, viewport_center);
        }
        draw.add_rect(origin, view_max, ui.get_color_u32(C::Border)).build();

        if hovered {
            let at = self.to_image(mouse, viewport_center);
            let (x, y) = (at[0].floor(), at[1].floor());
            if x >= 0.0 && y >= 0.0 && let Some(p) = self.pixel(x as u32, y as u32) {
                let text = format!(
                    "x {}  y {}   R {} G {} B {} A {}   #{:02X}{:02X}{:02X}{:02X}",
                    x as u32, y as u32, p[0], p[1], p[2], p[3], p[0], p[1], p[2], p[3]
                );
                let _ = readout_slot;
                draw.add_text([readout_x, readout_slot[1] + ui.clone_style().frame_padding()[1]], ui.get_color_u32(C::Text), text);
            }
        }
    }

    fn to_image(&self, screen: [f32; 2], viewport_center: [f32; 2]) -> [f32; 2] {
        [
            self.center[0] + (screen[0] - viewport_center[0]) / self.zoom,
            self.center[1] + (screen[1] - viewport_center[1]) / self.zoom,
        ]
    }

    fn to_screen(&self, image: [f32; 2], viewport_center: [f32; 2]) -> [f32; 2] {
        [
            viewport_center[0] + (image[0] - self.center[0]) * self.zoom,
            viewport_center[1] + (image[1] - self.center[1]) * self.zoom,
        ]
    }

    fn draw_pixels(&self, ui: &Ui, draw: &DrawListMut, view_min: [f32; 2], view_max: [f32; 2], viewport_center: [f32; 2]) {
        let (w, h) = (self.width as f32, self.height as f32);
        let top_left = self.to_image(view_min, viewport_center);
        let bottom_right = self.to_image(view_max, viewport_center);
        let (x0, y0) = (top_left[0].max(0.0).floor() as u32, top_left[1].max(0.0).floor() as u32);
        let (x1, y1) = (bottom_right[0].min(w).ceil().max(0.0) as u32, bottom_right[1].min(h).ceil().max(0.0) as u32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        if self.zoom < PIXEL_RECT_ZOOM {
            let min = self.to_screen([0.0, 0.0], viewport_center);
            let max = self.to_screen([w, h], viewport_center);
            // Clamp the quad to the viewport (with matching UVs) so extreme zoom keeps coordinates small.
            let clamp = |v: f32, lo: f32, hi: f32| v.max(lo).min(hi);
            let (cmin, cmax) = (
                [clamp(min[0], view_min[0], view_max[0]), clamp(min[1], view_min[1], view_max[1])],
                [clamp(max[0], view_min[0], view_max[0]), clamp(max[1], view_min[1], view_max[1])],
            );
            let uv = |p: [f32; 2]| [(p[0] - min[0]) / (max[0] - min[0]), (p[1] - min[1]) / (max[1] - min[1])];
            draw.add_image(self.texture, cmin, cmax, uv(cmin), uv(cmax), 0xFFFF_FFFFu32);
            return;
        }
        let value_font = ui.current_font_size() * 0.62;
        for y in y0..y1 {
            for x in x0..x1 {
                let Some(p) = self.pixel(x, y) else { continue };
                let min = self.to_screen([x as f32, y as f32], viewport_center);
                let max = [min[0] + self.zoom, min[1] + self.zoom];
                let color = u32::from_le_bytes(p);
                draw.add_rect(min, max, color).filled(true).build();
                if self.zoom >= PIXEL_VALUE_ZOOM {
                    let luma = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
                    let ink = if luma > 140.0 && p[3] > 100 { 0xFF00_0000u32 } else { 0xFFFF_FFFF };
                    for (row, value) in p.iter().enumerate() {
                        draw.add_text_with_font(
                            ui.current_font(),
                            value_font,
                            [min[0] + 3.0, min[1] + 3.0 + row as f32 * value_font * 1.1],
                            ink,
                            ["R ", "G ", "B ", "A "][row].to_owned() + &value.to_string(),
                            0.0,
                            None,
                        );
                    }
                }
            }
        }
        if self.zoom >= PIXEL_RECT_ZOOM {
            let grid = ui.get_color_u32_from_rgba([0.0, 0.0, 0.0, 0.35]);
            for x in x0..=x1 {
                let sx = self.to_screen([x as f32, 0.0], viewport_center)[0];
                draw.add_line([sx, self.to_screen([0.0, y0 as f32], viewport_center)[1]], [sx, self.to_screen([0.0, y1 as f32], viewport_center)[1]], grid).build();
            }
            for y in y0..=y1 {
                let sy = self.to_screen([0.0, y as f32], viewport_center)[1];
                draw.add_line([self.to_screen([x0 as f32, 0.0], viewport_center)[0], sy], [self.to_screen([x1 as f32, 0.0], viewport_center)[0], sy], grid).build();
            }
        }
    }
}
