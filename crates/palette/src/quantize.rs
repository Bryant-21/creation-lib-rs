//! `quantize_image`: reduce an image to at most N palette colours with the `imagequant` crate.
//!
//! Pillow's quantizers have no Rust equivalent, so every method runs libimagequant and only picks the dither strength and
//! quality floor. Results are not byte comparable with Pillow's; the contract is "at most N colours, every pixel maps to a
//! palette entry".

use imagequant::{Attributes, Error, RGBA};
use ndarray::{Array2, Array3};

pub struct Quantized {
    pub indices: Array2<u8>,
    pub palette: Vec<[u8; 4]>,
}

impl Quantized {
    pub fn used_palette(&self) -> &[[u8; 4]] {
        let used = self.indices.iter().copied().max().map_or(0, |m| m as usize + 1);
        &self.palette[..used.min(self.palette.len())]
    }

    pub fn to_rgba(&self) -> Array3<u8> {
        let (h, w) = self.indices.dim();
        Array3::from_shape_fn((h, w, 4), |(y, x, c)| self.palette[self.indices[[y, x]] as usize][c])
    }
}

fn settings(method: &str) -> (f32, u8) {
    // (dithering level, minimum quality)
    if method.eq_ignore_ascii_case("libimagequant") { (0.5, 90) } else { (1.0, 0) }
}

/// `img` is `(H, W, 3)` or `(H, W, 4)`; RGB input is treated as opaque.
pub fn quantize_image(img: &Array3<u8>, method: &str, final_colors: u32) -> Result<Quantized, String> {
    let (h, w, c) = img.dim();
    if c != 3 && c != 4 {
        return Err(format!("expected 3 or 4 channels, got {c}"));
    }
    let pixels: Vec<RGBA> = (0..h * w)
        .map(|i| {
            let (y, x) = (i / w, i % w);
            RGBA::new(img[[y, x, 0]], img[[y, x, 1]], img[[y, x, 2]], if c == 4 { img[[y, x, 3]] } else { 255 })
        })
        .collect();
    let (dither, min_quality) = settings(method);
    let run = |min_quality: u8| -> Result<(Vec<RGBA>, Vec<u8>), Error> {
        let mut attr = Attributes::new();
        attr.set_max_colors(final_colors.max(2))?;
        attr.set_quality(min_quality, 100)?;
        let mut image = attr.new_image(&pixels[..], w, h, 0.0)?;
        let mut result = attr.quantize(&mut image)?;
        result.set_dithering_level(dither)?;
        result.remapped(&mut image)
    };
    let (palette, indices) = run(min_quality).or_else(|e| if min_quality > 0 { run(0) } else { Err(e) }).map_err(|e| e.to_string())?;
    Ok(Quantized {
        indices: Array2::from_shape_vec((h, w), indices).map_err(|e| e.to_string())?,
        palette: palette.iter().map(|p| [p.r, p.g, p.b, p.a]).collect(),
    })
}

pub fn quantize_rgb(rgb: &Array3<u8>, method: &str, final_colors: u32) -> Result<Array3<u8>, String> {
    let q = quantize_image(rgb, method, final_colors)?;
    Ok(q.to_rgba().slice(ndarray::s![.., .., ..3]).to_owned())
}
