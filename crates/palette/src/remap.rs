//! Fallout 4 palette remap texture generator (`creation_lib.palette.remap`): K-means zone
//! clustering, 2G-R-B sort, a gradient strip plus a quantized greyscale remap texture.

use std::collections::BTreeMap;

use ndarray::{Array1, Array2, Array3};

use crate::clustering::cluster_rgb;
use crate::resize::resize_bilinear;

pub const NEUTRAL_GREY: [u8; 3] = [115, 111, 107];

pub fn valid_remap_values(width: usize) -> Vec<u8> {
    (0..width).map(|col| (col as f64 / (width - 1) as f64 * 255.0).round_ties_even() as u8).collect()
}

#[derive(Clone, Debug)]
pub struct PaletteZone {
    pub index: usize,
    pub avg_color: [f32; 3],
    pub pixel_mask: Array2<bool>,
    pub remap_value: u8,
    pub gradient_column: usize,
}

pub struct PaletteResult {
    pub remap: Array2<u8>,
    pub gradient: Array3<u8>,
    pub zones: Vec<PaletteZone>,
}

fn round_u8(v: f32) -> u8 {
    v.clamp(0.0, 255.0).round_ties_even() as u8
}

fn col_to_color(zones: &[PaletteZone], max_col: usize) -> BTreeMap<usize, [f32; 3]> {
    zones.iter().filter(|z| (1..=max_col).contains(&z.gradient_column)).map(|z| (z.gradient_column, z.avg_color)).collect()
}

/// Copy each unassigned column (1..width) from the nearest assigned one (lower column wins ties).
fn fill_unassigned(grad: &mut Array3<u8>, assigned: &[usize], rows: std::ops::Range<usize>, width: usize) {
    if assigned.is_empty() {
        return;
    }
    for col in 1..width {
        if !assigned.contains(&col) {
            let nearest = *assigned.iter().min_by_key(|&&c| (c.abs_diff(col), c)).unwrap();
            for r in rows.clone() {
                for ch in 0..4 {
                    grad[[r, col, ch]] = grad[[r, nearest, ch]];
                }
            }
        }
    }
}

fn blank(rows: usize, width: usize) -> Array3<u8> {
    let mut grad = Array3::<u8>::zeros((rows, width, 4));
    for r in 0..rows {
        grad[[r, 0, 3]] = 0;
        for c in 0..width {
            grad[[r, c, 3]] = 255;
        }
        (0..3).for_each(|ch| grad[[r, 0, ch]] = NEUTRAL_GREY[ch]);
    }
    grad
}

/// A 32 x `width` RGBA gradient: rows blend neutral grey towards the zone colour.
pub fn build_gradient(zones: &[PaletteZone], width: usize, banded: bool) -> Array3<u8> {
    let mut grad = blank(32, width);
    let colors = col_to_color(zones, width - 1);
    let grey = NEUTRAL_GREY.map(f32::from);
    for (&col, color) in &colors {
        let color = color.map(|v| v.clamp(0.0, 255.0));
        let blend = |t: f32| -> [u8; 3] { [0, 1, 2].map(|c| round_u8(grey[c] + t * (color[c] - grey[c]))) };
        if banded {
            for band in 0..8 {
                let px = blend((band as f64 / 7.0) as f32);
                for r in band * 4..band * 4 + 4 {
                    (0..3).for_each(|c| grad[[r, col, c]] = px[c]);
                }
            }
        } else {
            for r in 0..32 {
                let px = blend((r as f64 / 31.0) as f32);
                (0..3).for_each(|c| grad[[r, col, c]] = px[c]);
            }
        }
    }
    let assigned: Vec<usize> = colors.keys().copied().collect();
    fill_unassigned(&mut grad, &assigned, 0..32, width);
    grad
}

/// A 4 x `width` strip holding the full zone colours (the compact output FO4 reads).
pub fn build_final_strip(zones: &[PaletteZone], width: usize) -> Array3<u8> {
    let mut strip = blank(4, width);
    let colors = col_to_color(zones, width - 1);
    for (&col, color) in &colors {
        for r in 0..4 {
            (0..3).for_each(|c| strip[[r, col, c]] = round_u8(color[c]));
        }
    }
    let assigned: Vec<usize> = colors.keys().copied().collect();
    fill_unassigned(&mut strip, &assigned, 0..4, width);
    strip
}

pub fn assign_columns(sorted_avg_colors: &[[f32; 3]], width: usize) -> Vec<PaletteZone> {
    let max_col = width - 1;
    let n = sorted_avg_colors.len();
    let vals = valid_remap_values(width);
    sorted_avg_colors
        .iter()
        .enumerate()
        .map(|(i, &avg_color)| {
            let col = if n == 1 { max_col } else { (i as f64 / (n - 1) as f64 * (max_col - 1) as f64).round_ties_even() as usize + 1 };
            PaletteZone {
                index: i,
                avg_color,
                pixel_mask: Array2::from_elem((0, 0), false),
                remap_value: vals[col],
                gradient_column: col,
            }
        })
        .collect()
}

/// `label_map` holds cluster labels per pixel; -1 (and any label without a zone) stays 0.
pub fn build_remap_texture(label_map: &Array2<i32>, zones: &[PaletteZone]) -> Array2<u8> {
    let mut remap = Array2::<u8>::zeros(label_map.dim());
    for zone in zones {
        for (p, &l) in label_map.indexed_iter() {
            if l == zone.index as i32 {
                remap[p] = zone.remap_value;
            }
        }
    }
    remap
}

pub fn zones_from_remap(remap: &Array2<u8>, width: usize) -> Vec<PaletteZone> {
    let max_col = width - 1;
    let mut values: Vec<u8> = remap.iter().copied().filter(|&v| v != 0).collect();
    values.sort_unstable();
    values.dedup();
    let mut zones: Vec<PaletteZone> = values
        .iter()
        .enumerate()
        .map(|(i, &val)| PaletteZone {
            index: i,
            avg_color: [0.0; 3],
            pixel_mask: remap.mapv(|v| v == val),
            remap_value: val,
            gradient_column: ((val as f64 / 255.0 * max_col as f64).round_ties_even() as usize).clamp(1, max_col),
        })
        .collect();
    zones.sort_by_key(|z| z.gradient_column);
    zones.iter_mut().enumerate().for_each(|(i, z)| z.index = i);
    zones
}

/// Average colour of each zone's pixels in `variant` (`(H, W, 3|4)`; resized to the remap).
pub fn sample_variant_colors(variant: &Array3<u8>, remap: &Array2<u8>, zones: &[PaletteZone]) -> Vec<[f32; 3]> {
    let (h, w) = remap.dim();
    let (vh, vw, vc) = variant.dim();
    let rgba = if vc == 4 {
        variant.clone()
    } else {
        Array3::from_shape_fn((vh, vw, 4), |(y, x, c)| if c == 3 { 255 } else { variant[[y, x, c]] })
    };
    let rgba = resize_bilinear(&rgba, w, h);
    zones
        .iter()
        .map(|zone| {
            let (mut sum, mut n) = ([0f64; 3], 0usize);
            for ((y, x), &v) in remap.indexed_iter() {
                if v == zone.remap_value {
                    (0..3).for_each(|c| sum[c] += rgba[[y, x, c]] as f64);
                    n += 1;
                }
            }
            if n == 0 { NEUTRAL_GREY.map(|v| v as f32) } else { sum.map(|s| (s / n as f64) as f32) }
        })
        .collect()
}

/// One gradient band per colour variant; `variants[v][zone]` pairs with `zone_columns[zone]`.
pub fn build_variant_gradient(variants: &[Vec<[f32; 3]>], zone_columns: &[usize], band_height: usize, width: usize) -> Array3<u8> {
    let max_col = width - 1;
    let n_variants = variants.len().min(128 / band_height);
    let mut grad = blank(n_variants * band_height, width);
    for (vi, variant) in variants.iter().take(n_variants).enumerate() {
        let rows = vi * band_height..(vi + 1) * band_height;
        let mut assigned: BTreeMap<usize, [f32; 3]> = BTreeMap::new();
        for (ci, &col) in zone_columns.iter().enumerate() {
            if (1..=max_col).contains(&col) && ci < variant.len() {
                assigned.insert(col, variant[ci]);
            }
        }
        for (&col, color) in &assigned {
            for r in rows.clone() {
                (0..3).for_each(|c| grad[[r, col, c]] = round_u8(color[c]));
            }
        }
        let cols: Vec<usize> = assigned.keys().copied().collect();
        fill_unassigned(&mut grad, &cols, rows, width);
    }
    grad
}

pub fn auto_convert(rgba: &Array3<u8>, n_zones: usize, width: usize) -> PaletteResult {
    let (h, w, _) = rgba.dim();
    let opaque: Vec<(usize, usize)> =
        (0..h).flat_map(|y| (0..w).map(move |x| (y, x))).filter(|&(y, x)| rgba[[y, x, 3]] >= 128).collect();
    if opaque.is_empty() {
        return PaletteResult { remap: Array2::zeros((h, w)), gradient: build_final_strip(&[], width), zones: vec![] };
    }

    let rgb = rgba.slice(ndarray::s![.., .., ..3]).to_owned();
    let small = resize_bilinear(&rgb, 256, 256);
    let pixels_small = Array2::from_shape_fn((256 * 256, 3), |(i, c)| small[[i / 256, i % 256, c]] as f32);
    let opaque_pixels = Array2::from_shape_fn((opaque.len(), 3), |(i, c)| rgba[[opaque[i].0, opaque[i].1, c]] as f32);
    let n = n_zones.min(opaque.len()).max(1);

    let (km_centers, labels): (Array2<f32>, Array1<i32>) = cluster_rgb(pixels_small.view(), opaque_pixels.view(), n, 42, 3);
    let mut label_map = Array2::<i32>::from_elem((h, w), -1);
    for (&p, &l) in opaque.iter().zip(labels.iter()) {
        label_map[p] = l;
    }

    let centers: Vec<[f32; 3]> = (0..n)
        .map(|i| {
            let (mut sum, mut count) = ([0f64; 3], 0usize);
            for (p, &l) in label_map.indexed_iter() {
                if l == i as i32 {
                    (0..3).for_each(|c| sum[c] += rgba[[p.0, p.1, c]] as f64);
                    count += 1;
                }
            }
            if count > 0 { sum.map(|s| (s / count as f64) as f32) } else { [km_centers[[i, 0]], km_centers[[i, 1]], km_centers[[i, 2]]] }
        })
        .collect();

    // shortcut: stable sort; numpy's argsort is unstable on exact 2G-R-B ties, which only
    // identical zone colours produce.
    let metric = |c: &[f32; 3]| 2.0 * c[1] - c[0] - c[2];
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| metric(&centers[a]).total_cmp(&metric(&centers[b])));

    let sorted_colors: Vec<[f32; 3]> = order.iter().map(|&i| centers[i]).collect();
    let mut zones = assign_columns(&sorted_colors, width);

    let mut sorted_to_orig = vec![0usize; n];
    for (sorted_i, &orig) in order.iter().enumerate() {
        sorted_to_orig[orig] = sorted_i;
    }
    let sorted_labels = label_map.mapv(|l| if l < 0 { -1 } else { sorted_to_orig[l as usize] as i32 });
    for zone in &mut zones {
        zone.pixel_mask = sorted_labels.mapv(|l| l == zone.index as i32);
    }
    let remap = build_remap_texture(&sorted_labels, &zones);
    let gradient = build_final_strip(&zones, width);
    PaletteResult { remap, gradient, zones }
}
