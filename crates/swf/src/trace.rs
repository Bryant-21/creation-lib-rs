//! Raster-to-vector tracing: image -> threshold B&W -> vtracer -> SVG paths -> `ShapeDef`s.

use crate::shapes::ShapeDef;
use crate::svg_io::svg_to_shapes;

type Res<T> = Result<T, String>;

#[derive(Debug, Clone, PartialEq)]
pub struct TraceSettings {
    pub threshold: u8,
    pub min_area: usize,
}

impl Default for TraceSettings {
    fn default() -> Self {
        Self { threshold: 128, min_area: 25 }
    }
}

/// Trace an RGBA8 `width * height` image. Alpha is ignored.
pub fn trace_image(rgba: &[u8], width: usize, height: usize, settings: &TraceSettings) -> Res<Vec<ShapeDef>> {
    if rgba.len() != width * height * 4 {
        return Err(format!("expected {} RGBA bytes, got {}", width * height * 4, rgba.len()));
    }
    let mut pixels = Vec::with_capacity(rgba.len());
    let mut any_black = false;
    for px in rgba.chunks_exact(4) {
        let gray = (px[0] as u32 + px[1] as u32 + px[2] as u32) as f64 / 3.0;
        let v = if gray >= settings.threshold as f64 { 255 } else { 0 };
        any_black |= v == 0;
        pixels.extend_from_slice(&[v, v, v, 255]);
    }
    if !any_black {
        return Ok(Vec::new());
    }
    let config = vtracer::Config {
        color_mode: vtracer::ColorMode::Binary,
        filter_speckle: settings.min_area,
        path_precision: Some(8),
        ..Default::default()
    };
    let svg = vtracer::convert(vtracer::ColorImage { pixels, width, height }, config)?.to_string();
    if !svg.contains("<path") {
        return Ok(Vec::new());
    }
    svg_to_shapes(&svg)
}

pub fn trace_image_file(path: &std::path::Path, settings: &TraceSettings) -> Res<Vec<ShapeDef>> {
    let img = image::open(path).map_err(|e| format!("{}: {e}", path.display()))?.to_rgba8();
    trace_image(img.as_raw(), img.width() as usize, img.height() as usize, settings)
}
