//! Palette rows: LUT building, smoothing, guard bands, semi-transparent handling and palette reconstruction
//! (`creation_lib.palette`). cv2's `GaussianBlur` and `bilateralFilter` are replaced by ports specialised to 1-row images.

use std::collections::HashMap;

use ndarray::{Array2, Array3, Axis};
use scientific_native::{cubic_interpolate, distance_transform_indices_2d, median_filter1d};

use crate::quantize::quantize_rgb;

pub const SEMI_TRANSPARENT_ALPHA_THRESHOLD: u8 = 254;

/// `(name, gray_start, gray_end)`.
pub type Island = (String, i64, i64);

fn err(e: impl ToString) -> String {
    e.to_string()
}

pub fn get_palette_row(palette_img: &Array3<u8>, y: usize) -> Array2<u8> {
    let (h, w, _) = palette_img.dim();
    let y = y.min(h - 1);
    Array2::from_shape_fn((w, 3), |(x, c)| palette_img[[y, x, c]])
}

pub fn apply_semi_transparent_mode(rgba: &Array3<u8>, mode: &str, threshold: u8) -> Result<Array3<u8>, String> {
    if rgba.dim().2 < 4 {
        return Ok(rgba.clone());
    }
    let mut out = rgba.clone();
    let (h, w, _) = out.dim();
    let solid = Array2::from_shape_fn((h, w), |p| out[[p.0, p.1, 3]] >= threshold);
    let set_alpha = |out: &mut Array3<u8>| {
        for ((y, x), &s) in solid.indexed_iter() {
            out[[y, x, 3]] = if s { 255 } else { 0 };
        }
    };
    let clear_rgb = |out: &mut Array3<u8>| {
        for ((y, x), &s) in solid.indexed_iter() {
            if !s {
                (0..3).for_each(|c| out[[y, x, c]] = 0);
            }
        }
    };
    match mode.trim().to_lowercase().as_str() {
        "mask" | "" => {
            set_alpha(&mut out);
            clear_rgb(&mut out);
        }
        "nearest_fill" => {
            set_alpha(&mut out);
            if solid.iter().any(|&s| s) {
                let transparent = solid.mapv(|s| !s);
                if transparent.iter().any(|&t| t) {
                    let idx = nearest_indices(&transparent)?;
                    let src = out.clone();
                    for ((y, x), &t) in transparent.indexed_iter() {
                        if t {
                            let (ny, nx) = (idx[[0, y, x]] as usize, idx[[1, y, x]] as usize);
                            (0..3).for_each(|c| out[[y, x, c]] = src[[ny, nx, c]]);
                        }
                    }
                }
            } else {
                out.index_axis_mut(Axis(2), 0).fill(0);
                out.index_axis_mut(Axis(2), 1).fill(0);
                out.index_axis_mut(Axis(2), 2).fill(0);
            }
        }
        "premultiply_snap" => {
            for ((y, x), &s) in solid.indexed_iter() {
                let a = rgba[[y, x, 3]] as f32 / 255.0;
                for c in 0..3 {
                    out[[y, x, c]] = if s { (rgba[[y, x, c]] as f32 * a).clamp(0.0, 255.0) as u8 } else { 0 };
                }
                out[[y, x, 3]] = if s { 255 } else { 0 };
            }
        }
        _ => {}
    }
    Ok(out)
}

fn linspace(start: f64, stop: f64, num: usize, endpoint: bool) -> Vec<f64> {
    match num {
        0 => vec![],
        1 => vec![start],
        _ => {
            let div = if endpoint { num - 1 } else { num } as f64;
            let step = (stop - start) / div;
            let mut v: Vec<f64> = (0..num).map(|i| i as f64 * step + start).collect();
            if endpoint {
                v[num - 1] = stop;
            }
            v
        }
    }
}

fn np_interp(x: f64, xp: &[f64], fp: &[f64]) -> f64 {
    let last = xp.len() - 1;
    if x <= xp[0] {
        return fp[0];
    }
    if x >= xp[last] {
        return fp[last];
    }
    let j = xp.partition_point(|&p| p <= x) - 1;
    (fp[j + 1] - fp[j]) / (xp[j + 1] - xp[j]) * (x - xp[j]) + fp[j]
}

fn reflect101(p: isize, n: usize) -> usize {
    if n == 1 {
        return 0;
    }
    let m = 2 * (n as isize - 1);
    let p = p.rem_euclid(m);
    (if p >= n as isize { m - p } else { p }) as usize
}

/// `cv2.GaussianBlur(row (1 x N, float32), (0, 0), sigmaX=sigma)`.
fn gaussian_blur_row(src: &[f32], sigma: f64) -> Vec<f32> {
    let ksize = ((sigma * 8.0 + 1.0).round_ties_even() as usize) | 1;
    let r = ksize / 2;
    let scale2x = -0.5 / (sigma * sigma);
    let raw: Vec<f64> = (0..ksize).map(|i| (scale2x * (i as f64 - r as f64).powi(2)).exp()).collect();
    let inv = 1.0 / raw.iter().sum::<f64>();
    let k: Vec<f32> = raw.iter().map(|&v| (v * inv) as f32).collect();
    let apply = |line: &[f32]| -> Vec<f32> {
        let n = line.len();
        (0..n)
            .map(|i| {
                let at = |d: isize| line[reflect101(i as isize + d, n)];
                let mut s = 0f32;
                for (t, kv) in k.iter().enumerate() {
                    s += kv * at(t as isize - r as isize);
                }
                s
            })
            .collect()
    };
    // The vertical pass sees one row reflected onto itself: every tap reads the same value.
    apply(src).into_iter().map(|v| apply(&[v])[0]).collect()
}

/// `cv2.bilateralFilter(row (1 x N x 3, uint8), d=-1, sigmaColor, sigmaSpace)`.
fn bilateral_row(row: &Array2<u8>, sigma_color: f64, sigma_space: f64) -> Array2<u8> {
    let sigma_color = if sigma_color <= 0.0 { 1.0 } else { sigma_color };
    let sigma_space = if sigma_space <= 0.0 { 1.0 } else { sigma_space };
    let radius = ((sigma_space * 1.5).round_ties_even() as isize).max(1);
    let color_coeff = -0.5 / (sigma_color * sigma_color);
    let space_coeff = -0.5 / (sigma_space * sigma_space);
    let color_weight: Vec<f32> = (0..256 * 3).map(|i| ((i * i) as f64 * color_coeff).exp() as f32).collect();
    let mut taps: Vec<(isize, f32)> = Vec::new();
    for i in -radius..=radius {
        for j in -radius..=radius {
            let r = ((i * i + j * j) as f64).sqrt();
            if r > radius as f64 {
                continue;
            }
            taps.push((j, (r * r * space_coeff).exp() as f32));
        }
    }
    let n = row.nrows();
    Array2::from_shape_fn((n, 3), |(x, c)| {
        let p0 = [row[[x, 0]] as i32, row[[x, 1]] as i32, row[[x, 2]] as i32];
        let (mut sum, mut wsum) = (0f32, 0f32);
        for &(dx, sw) in &taps {
            let xx = reflect101(x as isize + dx, n);
            let p = [row[[xx, 0]] as i32, row[[xx, 1]] as i32, row[[xx, 2]] as i32];
            let dist = (p[0] - p0[0]).abs() + (p[1] - p0[1]).abs() + (p[2] - p0[2]).abs();
            let w = sw * color_weight[dist as usize];
            sum += p[c] as f32 * w;
            wsum += w;
        }
        (sum / wsum).round_ties_even().clamp(0.0, 255.0) as u8
    })
}

fn trunc_u8(v: f64) -> u8 {
    (v as i64) as u8
}

fn channel(row: &Array2<u8>, c: usize) -> Vec<f64> {
    row.column(c).iter().map(|&v| v as f64).collect()
}

fn build_lut(row: &Array2<u8>, filter: &str) -> Result<Array2<u8>, String> {
    let pw = row.nrows();
    let x = linspace(0.0, pw as f64 - 1.0, pw, true);
    let xi = linspace(0.0, pw as f64 - 1.0, 256, true);
    let mut lut = Array2::<u8>::zeros((256, 3));
    match filter {
        "nearest" => {
            for (i, v) in xi.iter().enumerate() {
                let src = v.round_ties_even() as usize;
                (0..3).for_each(|c| lut[[i, c]] = row[[src, c]]);
            }
        }
        "cubic" => {
            for c in 0..3 {
                let out = cubic_interpolate(&x, &channel(row, c), &xi)?;
                for (i, v) in out.iter().enumerate() {
                    lut[[i, c]] = trunc_u8((*v as f32).clamp(0.0, 255.0) as f64);
                }
            }
        }
        "anchored_linear" => {
            let gk: Vec<usize> = linspace(0.0, 255.0, pw, true).iter().map(|v| v.round_ties_even() as usize).collect();
            for (k, &g) in gk.iter().enumerate() {
                (0..3).for_each(|c| lut[[g, c]] = row[[k, c]]);
            }
            for k in 0..pw.saturating_sub(1) {
                let (s, e) = (gk[k], gk[k + 1]);
                if e <= s {
                    continue;
                }
                for c in 0..3 {
                    let (sv, ev) = (row[[k, c]] as f64, row[[k + 1, c]] as f64);
                    let step = (ev - sv) / (e - s) as f64;
                    for i in 0..e - s {
                        lut[[s + i, c]] = trunc_u8(i as f64 * step + sv);
                    }
                }
            }
            for g in 0..gk[0] {
                (0..3).for_each(|c| lut[[g, c]] = row[[0, c]]);
            }
            for g in gk[pw - 1] + 1..256 {
                (0..3).for_each(|c| lut[[g, c]] = row[[pw - 1, c]]);
            }
        }
        "gaussian" | "cubic_gaussian" => {
            let cubic = filter == "cubic_gaussian";
            let sigma = if cubic { 0.5f64.max(pw as f64 / 128.0) } else { 1.0f64.max(pw as f64 / 64.0) };
            for c in 0..3 {
                let src: Vec<f32> = row.column(c).iter().map(|&v| v as f32).collect();
                let smoothed: Vec<f64> = gaussian_blur_row(&src, sigma).into_iter().map(f64::from).collect();
                if cubic {
                    let out = cubic_interpolate(&x, &smoothed, &xi)?;
                    for (i, v) in out.iter().enumerate() {
                        lut[[i, c]] = trunc_u8((*v as f32).clamp(0.0, 255.0) as f64);
                    }
                } else {
                    for (i, &v) in xi.iter().enumerate() {
                        lut[[i, c]] = trunc_u8(np_interp(v, &x, &smoothed));
                    }
                }
            }
        }
        _ => {
            for c in 0..3 {
                let ch = channel(row, c);
                for (i, &v) in xi.iter().enumerate() {
                    lut[[i, c]] = trunc_u8(np_interp(v, &x, &ch));
                }
            }
        }
    }
    Ok(lut)
}

/// Apply a palette row to a greyscale image `(H, W, C)` with `C` of 1 (L), 2 (LA), 3 (RGB) or
/// 4 (RGBA). Returns RGB, or RGBA when the input had alpha.
pub fn apply_palette_to_greyscale(palette_row: &Array2<u8>, grey: &Array3<u8>, filter: &str) -> Result<Array3<u8>, String> {
    if palette_row.nrows() == 0 {
        return Err("empty palette row".into());
    }
    let lut = if palette_row.nrows() == 256 { palette_row.clone() } else { build_lut(palette_row, filter)? };
    let (h, w, c) = grey.dim();
    let alpha_ch = match c {
        2 => Some(1),
        4 => Some(3),
        _ => None,
    };
    let out_c = if alpha_ch.is_some() { 4 } else { 3 };
    let mut out = Array3::<u8>::zeros((h, w, out_c));
    for y in 0..h {
        for x in 0..w {
            let g = grey[[y, x, 0]] as usize;
            (0..3).for_each(|k| out[[y, x, k]] = lut[[g, k]]);
            if let Some(a) = alpha_ch {
                out[[y, x, 3]] = grey[[y, x, a]];
            }
        }
    }
    Ok(out)
}

pub fn smooth_palette_gradient(row: &Array2<u8>, method: &str, strength: f64) -> Result<Array2<u8>, String> {
    let n = row.nrows();
    if strength <= 0.0 || n < 3 {
        return Ok(row.clone());
    }
    let mut smoothed = row.mapv(|v| v as f32);
    match method {
        "gaussian" => {
            let sigma = 0.5f64.max(strength * n as f64 / 32.0);
            for c in 0..3 {
                let blurred = gaussian_blur_row(&smoothed.column(c).to_vec(), sigma);
                for (i, v) in blurred.into_iter().enumerate() {
                    smoothed[[i, c]] = v;
                }
            }
        }
        "median" => {
            let mut size = 3.max((strength * 9.0) as usize);
            if size % 2 == 0 {
                size += 1;
            }
            for c in 0..3 {
                let col: Vec<f64> = smoothed.column(c).iter().map(|&v| v as f64).collect();
                for (i, v) in median_filter1d(&col, size).map_err(err)?.into_iter().enumerate() {
                    smoothed[[i, c]] = v as f32;
                }
            }
        }
        "bilateral" => {
            let sigma_color = 25.0 * (1.0 - strength * 0.5);
            let sigma_space = 1.0f64.max(strength * n as f64 / 16.0);
            smoothed = bilateral_row(row, sigma_color, sigma_space).mapv(|v| v as f32);
        }
        _ => {}
    }
    Ok(smoothed.mapv(|v| v.clamp(0.0, 255.0) as u8))
}

fn fill_guard_bands(row: &mut Array2<u8>, islands: &[Island], guard: i64) {
    if guard <= 0 {
        return;
    }
    let len = row.nrows() as i64;
    for pair in islands.windows(2) {
        let (&(_, cs, ce), &(_, ns, ne)) = (&pair[0], &pair[1]);
        if ce + 1 != ns {
            continue;
        }
        let (curr_safe, next_safe) = (ce - guard, ns + guard);
        if curr_safe >= cs && next_safe <= ne && curr_safe >= 0 && next_safe < len {
            let get = |r: &Array2<u8>, i: i64, c: usize| r[[i as usize, c]] as f32;
            let blend = |r: &Array2<u8>, wc: f32, wn: f32, c: usize| {
                (wc * get(r, curr_safe, c) + wn * get(r, next_safe, c)) as u8
            };
            if ce < len {
                let v: Vec<u8> = (0..3).map(|c| blend(row, 0.67, 0.33, c)).collect();
                (0..3).for_each(|c| row[[ce as usize, c]] = v[c]);
            }
            if ns < len {
                let v: Vec<u8> = (0..3).map(|c| blend(row, 0.33, 0.67, c)).collect();
                (0..3).for_each(|c| row[[ns as usize, c]] = v[c]);
            }
        }
    }
}

pub fn postprocess_palette_row(
    row: &Array2<u8>,
    islands: &[Island],
    guard_band_width: i64,
    smoothing: &str,
    strength: f64,
) -> Result<Array2<u8>, String> {
    if row.is_empty() {
        return Ok(row.clone());
    }
    let mut out = row.clone();
    if guard_band_width > 0 && !islands.is_empty() {
        fill_guard_bands(&mut out, islands, guard_band_width);
    }
    let method = smoothing.to_lowercase();
    if !method.is_empty() && method != "none" && strength > 0.0 {
        out = smooth_palette_gradient(&out, &method, strength)?;
    }
    Ok(out)
}

pub fn fill_nearest_neighbor_guard_bands(row: &mut Array2<u8>, islands: &[Island], anchor: Option<&[bool]>) {
    let len = row.nrows() as i64;
    let anchored = |i: i64| anchor.is_some_and(|a| a[i as usize]);
    for &(_, gs, ge) in islands {
        if ge - gs + 1 > 2 {
            if gs + 1 < len && gs >= 0 && !anchored(gs) {
                (0..3).for_each(|c| row[[gs as usize, c]] = row[[(gs + 1) as usize, c]]);
            }
            if ge < len && ge > 0 && !anchored(ge) {
                (0..3).for_each(|c| row[[ge as usize, c]] = row[[(ge - 1) as usize, c]]);
            }
        }
    }
}

pub fn fill_transparent_with_nearest<T: Copy>(img: &Array2<T>, mask: &Array2<bool>) -> Result<Array2<T>, String> {
    if img.dim() != mask.dim() || !mask.iter().any(|&m| m) || mask.iter().all(|&m| m) {
        return Ok(img.clone());
    }
    let idx = nearest_indices(&mask.mapv(|m| !m))?;
    Ok(Array2::from_shape_fn(img.dim(), |(y, x)| {
        if mask[[y, x]] { img[[y, x]] } else { img[[idx[[0, y, x]] as usize, idx[[1, y, x]] as usize]] }
    }))
}

/// `grey` is `(H, W)`, `masks` is `(N, H, W)`.
pub fn build_palette_row_from_recolor(
    grey: &Array2<u8>,
    recolor_rgba: &Array3<u8>,
    islands: &[Island],
    masks: &Array3<bool>,
    palette_size: usize,
    quant_method: Option<&str>,
) -> Result<Array2<u8>, String> {
    let (h, w) = grey.dim();
    if recolor_rgba.dim().0 != h || recolor_rgba.dim().1 != w {
        return Err("Recolored image size does not match greyscale".into());
    }
    if !masks.is_empty() && (masks.dim().1 != h || masks.dim().2 != w) {
        return Err("Mask stack size does not match greyscale".into());
    }
    let mut rgba = recolor_rgba.clone();
    if let Some(method) = quant_method {
        let rgb = recolor_rgba.slice(ndarray::s![.., .., ..3]).to_owned();
        let q = quantize_rgb(&rgb, method, 128)?;
        rgba.slice_mut(ndarray::s![.., .., ..3]).assign(&q);
    }

    let indices = grey_to_palette_indices(grey, palette_size);
    let mut row = Array2::<u8>::zeros((palette_size, 3));
    for (idx, &(_, gs, ge)) in islands.iter().enumerate() {
        if idx >= masks.dim().0 {
            continue;
        }
        let mut color_map: HashMap<i64, Vec<[u8; 3]>> = HashMap::new();
        for y in 0..h {
            for x in 0..w {
                let g = indices[[y, x]] as i64;
                if masks[[idx, y, x]] && rgba[[y, x, 3]] > 0 && gs <= g && g <= ge {
                    color_map.entry(g).or_default().push([rgba[[y, x, 0]], rgba[[y, x, 1]], rgba[[y, x, 2]]]);
                }
            }
        }
        let mean = |g: i64| -> [f64; 3] {
            let e = &color_map[&g];
            let mut s = [0f64; 3];
            e.iter().for_each(|p| (0..3).for_each(|c| s[c] += p[c] as f64));
            s.map(|v| v / e.len() as f64)
        };
        for g in gs.max(0)..(ge + 1).min(palette_size as i64) {
            let prev = (gs..g).rev().find(|k| color_map.contains_key(k));
            let next = (g + 1..=ge).find(|k| color_map.contains_key(k));
            let value: Option<[f64; 3]> = if color_map.contains_key(&g) {
                Some(mean(g))
            } else {
                match (prev, next) {
                    (Some(p), Some(n)) => {
                        let t = (g - p) as f64 / (n - p) as f64;
                        let (a, b) = (mean(p), mean(n));
                        Some([0, 1, 2].map(|c| ((1.0 - t) * a[c] + t * b[c]).clamp(0.0, 255.0)))
                    }
                    (Some(k), None) | (None, Some(k)) => Some(mean(k)),
                    (None, None) => None,
                }
            };
            if let Some(v) = value {
                (0..3).for_each(|c| row[[g as usize, c]] = v[c] as u8);
            }
        }
    }
    Ok(row)
}

fn grey_to_palette_indices(grey: &Array2<u8>, palette_size: usize) -> Array2<i32> {
    if palette_size <= 1 {
        return Array2::zeros(grey.dim());
    }
    let scale = 255.0 / (palette_size - 1) as f64;
    let scale = scale as f32;
    grey.mapv(|g| ((g as f32 / scale).round_ties_even()).clamp(0.0, (palette_size - 1) as f32) as i32)
}

/// `distance_transform_indices_2d` across the ndarray version split between this crate and
/// `scientific_native`: `[0, y, x]` / `[1, y, x]` hold the nearest `false` cell's row / column.
fn nearest_indices(input: &Array2<bool>) -> Result<Array3<i32>, String> {
    let (h, w) = input.dim();
    let foreign = ndarray17::Array2::from_shape_fn((h, w), |(y, x)| input[[y, x]]);
    let idx = distance_transform_indices_2d(&foreign)?;
    Ok(Array3::from_shape_fn((2, h, w), |(a, y, x)| idx[[a, y, x]]))
}
