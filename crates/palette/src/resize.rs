//! Port of Pillow's 8-bit `Image.resize(..., BILINEAR)` (two-pass fixed-point convolution with
//! a support that widens when downscaling). RGBA goes through Pillow's premultiplied `RGBa`.

use ndarray::Array3;

const PRECISION_BITS: u32 = 32 - 8 - 2;

struct Coeffs {
    bounds: Vec<(usize, usize)>,
    kernels: Vec<Vec<i32>>,
}

fn bilinear(x: f64) -> f64 {
    let x = x.abs();
    if x < 1.0 { 1.0 - x } else { 0.0 }
}

fn coeffs(in_size: usize, out_size: usize) -> Coeffs {
    let scale = in_size as f64 / out_size as f64;
    let filterscale = scale.max(1.0);
    let support = filterscale;
    let mut bounds = Vec::with_capacity(out_size);
    let mut kernels = Vec::with_capacity(out_size);
    for xx in 0..out_size {
        let center = (xx as f64 + 0.5) * scale;
        let xmin = ((center - support + 0.5) as i64).max(0) as usize;
        let xmax = (((center + support + 0.5) as i64).min(in_size as i64) as usize).saturating_sub(xmin);
        let mut k: Vec<f64> =
            (0..xmax).map(|x| bilinear((x as f64 + xmin as f64 - center + 0.5) / filterscale)).collect();
        let ww: f64 = k.iter().sum();
        if ww != 0.0 {
            k.iter_mut().for_each(|w| *w /= ww);
        }
        let fixed = k
            .iter()
            .map(|&w| if w < 0.0 { (-0.5 + w * (1 << PRECISION_BITS) as f64) as i32 } else { (0.5 + w * (1 << PRECISION_BITS) as f64) as i32 })
            .collect();
        bounds.push((xmin, xmax));
        kernels.push(fixed);
    }
    Coeffs { bounds, kernels }
}

fn clip8(v: i32) -> u8 {
    (v >> PRECISION_BITS).clamp(0, 255) as u8
}

fn pass(src: &Array3<u8>, out_len: usize, horizontal: bool) -> Array3<u8> {
    let (h, w, c) = src.dim();
    let k = coeffs(if horizontal { w } else { h }, out_len);
    let mut out = if horizontal { Array3::zeros((h, out_len, c)) } else { Array3::zeros((out_len, w, c)) };
    for o in 0..out_len {
        let (xmin, n) = k.bounds[o];
        let kern = &k.kernels[o];
        for a in 0..if horizontal { h } else { w } {
            let (i, j) = if horizontal { (a, o) } else { (o, a) };
            for ch in 0..c {
                let mut ss = 1i32 << (PRECISION_BITS - 1);
                for x in 0..n {
                    let px = if horizontal { src[[i, xmin + x, ch]] } else { src[[xmin + x, j, ch]] };
                    ss += px as i32 * kern[x];
                }
                out[[i, j, ch]] = clip8(ss);
            }
        }
    }
    out
}

fn muldiv255(a: u32, b: u32) -> u8 {
    let tmp = a * b + 128;
    (((tmp >> 8) + tmp) >> 8) as u8
}

/// Resize an `(H, W, C)` 8-bit image; `C == 4` is treated as non-premultiplied RGBA.
pub fn resize_bilinear(src: &Array3<u8>, width: usize, height: usize) -> Array3<u8> {
    let (h, w, c) = src.dim();
    if (h, w) == (height, width) {
        return src.clone();
    }
    let mut img = src.clone();
    if c == 4 {
        for mut px in img.lanes_mut(ndarray::Axis(2)) {
            let a = px[3] as u32;
            for ch in 0..3 {
                px[ch] = muldiv255(px[ch] as u32, a);
            }
        }
    }
    if w != width {
        img = pass(&img, width, true);
    }
    if h != height {
        img = pass(&img, height, false);
    }
    if c == 4 {
        for mut px in img.lanes_mut(ndarray::Axis(2)) {
            let a = px[3] as u32;
            if a != 0 && a != 255 {
                for ch in 0..3 {
                    px[ch] = ((255 * px[ch] as u32) / a).min(255) as u8;
                }
            }
        }
    }
    img
}
