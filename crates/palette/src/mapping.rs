//! Greyscale-to-palette-index mappings (`creation_lib.palette.map_*`). The arithmetic keeps numpy's precision
//! (f32 for float32 operands, f64 on the linspace path).

use ndarray::{Array2, ArrayView2};
use scientific_native::{gaussian_filter1d, pchip_interpolate};

use crate::color::{hue_u8, lab_l};

/// numpy's float -> uint8 cast: truncate toward zero, wrap modulo 256.
fn cast_u8(v: f64) -> u8 {
    (v as i64) as u8
}

fn rint(v: f32) -> f32 {
    v.round_ties_even()
}

fn min_max(l: &[f32]) -> (f32, f32) {
    l.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &v| (lo.min(v), hi.max(v)))
}

fn normalized(l: &[f32]) -> Vec<f32> {
    let (mn, mut mx) = min_max(l);
    if mx - mn < 1.0 {
        mx = mn + 1.0;
    }
    l.iter().map(|&v| (v - mn) / (mx - mn)).collect()
}

/// `np.linspace(start, stop, num)` (endpoint included).
fn linspace(start: f64, stop: f64, num: usize) -> Vec<f64> {
    match num {
        0 => vec![],
        1 => vec![start],
        _ => {
            let step = (stop - start) / (num - 1) as f64;
            let mut v: Vec<f64> = (0..num).map(|i| i as f64 * step + start).collect();
            v[num - 1] = stop;
            v
        }
    }
}

/// `np.unique(l, return_inverse=True)`: (sorted unique values, index of each input in them).
fn unique_inverse(l: &[f32]) -> (usize, Vec<usize>) {
    let mut order: Vec<usize> = (0..l.len()).collect();
    order.sort_by(|&a, &b| l[a].total_cmp(&l[b]));
    let mut inverse = vec![0; l.len()];
    let mut n = 0usize;
    let mut prev: Option<f32> = None;
    for &i in &order {
        if prev.is_some_and(|p| p != l[i]) {
            n += 1;
        }
        if prev.is_none() {
            n = 0;
        }
        inverse[i] = n;
        prev = Some(l[i]);
    }
    (if l.is_empty() { 0 } else { n + 1 }, inverse)
}

fn linear(l: &[f32], start: i32, range: i32, scale: f64, reverse_from: Option<i32>, round: bool) -> Vec<u8> {
    let scale = scale as f32;
    normalized(l)
        .into_iter()
        .map(|n| {
            let r = match reverse_from {
                None => start as f32 + n * range as f32,
                Some(end) => end as f32 - n * range as f32,
            };
            let v = r * scale;
            cast_u8(if round { rint(v) } else { v } as f64)
        })
        .collect()
}

pub fn map_luminosity_default(l: &[f32], gs: i32, ge: i32, scale: f64) -> Vec<u8> {
    linear(l, gs, ge - gs, scale, None, true)
}

pub fn map_reverse_luminosity(l: &[f32], gs: i32, ge: i32, scale: f64) -> Vec<u8> {
    linear(l, gs, ge - gs, scale, Some(ge), false)
}

pub fn map_alternating_luminosity(l: &[f32], gs: i32, ge: i32, scale: f64, island_index: usize) -> Vec<u8> {
    if island_index.is_multiple_of(2) {
        linear(l, gs, ge - gs, scale, None, false)
    } else {
        linear(l, gs, ge - gs, scale, Some(ge), false)
    }
}

pub fn map_guard_bands(l: &[f32], gs: i32, ge: i32, scale: f64, guard: i32) -> Vec<u8> {
    let (es, ee) = (gs + guard, ge - guard);
    linear(l, es, 1.max(ee - es), scale, None, true)
}

pub fn map_nearest_neighbor_reserve(l: &[f32], gs: i32, ge: i32, scale: f64) -> Vec<u8> {
    let (mut es, mut ee) = (gs + 1, ge - 1);
    if ee < es {
        (es, ee) = (gs, ge);
    }
    linear(l, es, 1.max(ee - es), scale, None, false)
}

fn quantile_core(l: &[f32], start: i32, end: i32, range_floor: i32, scale: f64) -> Vec<u8> {
    let (n, inverse) = unique_inverse(l);
    if n == 0 {
        return vec![0; l.len()];
    }
    let indices: Vec<f64> = if n == 1 {
        vec![(start + range_floor.div_euclid(2)) as f64]
    } else {
        linspace(start as f64, end as f64, n)
    };
    inverse.iter().map(|&i| cast_u8((indices[i] * scale).round_ties_even())).collect()
}

pub fn map_guard_bands_quantile(l: &[f32], gs: i32, ge: i32, scale: f64, guard: i32) -> Vec<u8> {
    let (es, ee) = (gs + guard, ge - guard);
    quantile_core(l, es, ee, 1.max(ee - es + 1), scale)
}

pub fn map_quantile(l: &[f32], gs: i32, ge: i32, scale: f64) -> Vec<u8> {
    quantile_core(l, gs, ge, ge - gs, scale)
}

pub fn map_tempered_quantile(l: &[f32], gs: i32, ge: i32, scale: f64, guard: i32, alpha: f64) -> Vec<u8> {
    let (gq, gl) = if guard > 0 {
        (map_guard_bands_quantile(l, gs, ge, scale, guard), map_guard_bands(l, gs, ge, scale, guard))
    } else {
        (map_quantile(l, gs, ge, scale), map_luminosity_default(l, gs, ge, scale))
    };
    let a = alpha.clamp(0.0, 1.0);
    let (wq, wl) = ((1.0 - a) as f32, a as f32);
    gq.iter().zip(&gl).map(|(&q, &lin)| cast_u8(rint(wq * q as f32 + wl * lin as f32) as f64)).collect()
}

/// `np.linspace(0, 1, bins + 1, dtype=float32)`: computed in f64, then cast.
fn unit_edges(bins: usize) -> Vec<f32> {
    let mut e: Vec<f32> = (0..=bins).map(|i| (i as f64 * (1.0 / bins as f64)) as f32).collect();
    e[bins] = 1.0;
    e
}

/// numpy `np.histogram(z, bins, range=(0, 1))` counts for float32 data.
fn histogram_f32(z: &[f32], bins: usize) -> Vec<f32> {
    let edges = unit_edges(bins);
    let norm = bins as f32 / (1.0 - 0.0);
    let mut counts = vec![0f32; bins];
    for &v in z {
        let mut idx = ((v - 0.0) * norm) as usize;
        if idx == bins {
            idx -= 1;
        }
        if v < edges[idx] {
            idx -= 1;
        }
        if v >= edges[idx + 1] && idx != bins - 1 {
            idx += 1;
        }
        counts[idx] += 1.0;
    }
    counts
}

fn np_interp(x: f64, xp: &[f64], fp: &[f64]) -> f64 {
    if x <= xp[0] {
        return if x < xp[0] { 0.0 } else { fp[0] };
    }
    let last = xp.len() - 1;
    if x >= xp[last] {
        return if x > xp[last] { 1.0 } else { fp[last] };
    }
    let j = xp.partition_point(|&p| p <= x) - 1;
    let slope = (fp[j + 1] - fp[j]) / (xp[j + 1] - xp[j]);
    slope * (x - xp[j]) + fp[j]
}

fn unit_range(l: &[f32]) -> Option<Vec<f32>> {
    let (lmin, lmax) = min_max(l);
    let (lmin, mut lmax) = (lmin as f64, lmax as f64);
    if !lmin.is_finite() || !lmax.is_finite() {
        return None;
    }
    if lmax - lmin < 1.0 {
        lmax = lmin + 1.0;
    }
    let span = (lmax - lmin) as f32;
    Some(l.iter().map(|&v| ((v - lmin as f32) / span).clamp(0.0, 1.0)).collect())
}

#[allow(clippy::too_many_arguments)]
pub fn map_smoothed_quantile(
    l: &[f32],
    gs: i32,
    ge: i32,
    scale: f64,
    guard: i32,
    bins: usize,
    sigma: f64,
    alpha: f64,
) -> Vec<u8> {
    let g = guard.max(0);
    let (es, ee) = (gs + g, ge - g);
    let rng = 1.max(ee - es);
    let Some(z) = unit_range(l) else { return vec![0; l.len()] };
    let bins = bins.max(16);
    let mut hist = histogram_f32(&z, bins);
    let sigma = sigma.max(0.0);
    if sigma > 0.0 {
        let h64: Vec<f64> = hist.iter().map(|&v| v as f64).collect();
        hist = gaussian_filter1d(&h64, sigma).expect("gaussian_filter1d").into_iter().map(|v| v as f32).collect();
    }
    let total: f32 = hist.iter().sum();
    let scale32 = scale as f32;
    if total <= 0.0 {
        let v = es as f32 + rng as f32 * 0.5;
        return vec![cast_u8(rint(v * scale32) as f64); l.len()];
    }
    let mut cdf = Vec::with_capacity(bins);
    let mut acc = 0f32;
    for &h in &hist {
        acc += h;
        cdf.push(acc);
    }
    let denom = cdf[bins - 1] + 1e-8f32;
    for c in &mut cdf {
        *c /= denom;
    }
    let edges = unit_edges(bins);
    let centers: Vec<f64> = (0..bins).map(|i| (0.5f32 * (edges[i] + edges[i + 1])) as f64).collect();
    let cdf64: Vec<f64> = cdf.iter().map(|&c| c as f64).collect();
    let a = alpha.clamp(0.0, 1.0);
    let (wq, wl) = ((1.0 - a) as f32, a as f32);
    z.iter()
        .map(|&zv| {
            let fz = np_interp(zv as f64, &centers, &cdf64) as f32;
            let g_quant = es as f32 + fz * rng as f32;
            let g_lin = es as f32 + zv * rng as f32;
            cast_u8(rint((wq * g_quant + wl * g_lin) * scale32) as f64)
        })
        .collect()
}

/// numpy `np.quantile(z, qs)` (linear method) for float32 data and float32 quantiles.
fn quantiles_f32(z: &[f32], qs: &[f32]) -> Vec<f32> {
    let mut sorted = z.to_vec();
    sorted.sort_by(f32::total_cmp);
    let n = sorted.len();
    qs.iter()
        .map(|&q| {
            let virt = (n as f32 * q) + (1.0f32 - q) - 1.0f32;
            let prev = virt.floor();
            let (lo, hi) = if virt < 0.0 {
                (0, 0)
            } else if virt > (n - 1) as f32 {
                (n - 1, n - 1)
            } else {
                (prev as usize, (prev as usize + 1).min(n - 1))
            };
            let gamma = virt - prev;
            let (a, b) = (sorted[lo], sorted[hi]);
            let diff = b - a;
            if gamma >= 0.5 { b - diff * (1.0 - gamma) } else { a + diff * gamma }
        })
        .collect()
}

pub fn map_spline_quantile(
    l: &[f32],
    gs: i32,
    ge: i32,
    scale: f64,
    guard: i32,
    profile: &str,
    gamma: f64,
) -> Vec<u8> {
    let g = guard.max(0);
    let (es, ee) = (gs + g, ge - g);
    let rng = 1.max(ee - es);
    let Some(z) = unit_range(l) else { return vec![0; l.len()] };

    let qs = [0.0f32, 0.1, 0.25, 0.5, 0.75, 0.9, 1.0];
    let mut xp = quantiles_f32(&z, &qs);
    for i in 1..xp.len() {
        if xp[i] <= xp[i - 1] {
            xp[i] = (xp[i - 1] + 1e-4).min(1.0);
        }
    }
    let gamma = gamma.max(1e-3);
    let q_out: Vec<f32> = qs
        .iter()
        .map(|&q| match profile {
            "compressed_ends" => q.powf(gamma as f32),
            "expanded_ends" => q.powf((1.0 / gamma) as f32),
            _ => q,
        })
        .collect();
    let y: Vec<f64> = q_out.iter().map(|&q| (es as f32 + q * rng as f32) as f64).collect();
    let xp64: Vec<f64> = xp.iter().map(|&v| v as f64).collect();
    let z64: Vec<f64> = z.iter().map(|&v| v as f64).collect();
    let scale32 = scale as f32;
    let mapped: Vec<f32> = match pchip_interpolate(&xp64, &y, &z64) {
        Ok(v) => v.into_iter().map(|v| v as f32).collect(),
        Err(_) => z.iter().map(|&v| es as f32 + v * rng as f32).collect(),
    };
    mapped.iter().map(|&v| cast_u8(rint(v * scale32) as f64)).collect()
}

pub fn map_color_clustering(
    rgb: &ndarray::Array3<u8>,
    mask: ArrayView2<bool>,
    gs: i32,
    ge: i32,
    scale: f64,
) -> Array2<u8> {
    let (h, w) = mask.dim();
    let mut out = Array2::<u8>::zeros((h, w));
    let pixels: Vec<([u8; 3], (usize, usize))> = mask
        .indexed_iter()
        .filter(|(_, m)| **m)
        .map(|(p, _)| ([rgb[[p.0, p.1, 0]], rgb[[p.0, p.1, 1]], rgb[[p.0, p.1, 2]]], p))
        .collect();
    if pixels.is_empty() {
        return out;
    }
    let mut unique: Vec<[u8; 3]> = pixels.iter().map(|p| p.0).collect();
    unique.sort_unstable();
    unique.dedup();
    let hues: Vec<u8> = unique.iter().map(|&c| hue_u8(c)).collect();
    let sorted = numpy_argsort_u8(&hues);
    let palette_indices = linspace(gs as f64, ge as f64, unique.len());
    let mut color_to_index = vec![0u8; unique.len()];
    for (i, &si) in sorted.iter().enumerate() {
        color_to_index[si] = cast_u8((palette_indices[i] as i64 as f64) * scale);
    }
    for (color, p) in pixels {
        out[p] = color_to_index[unique.binary_search(&color).unwrap()];
    }
    out
}

pub fn map_perceptual(rgb: &ndarray::Array3<u8>, mask: ArrayView2<bool>, gs: i32, ge: i32, scale: f64) -> Array2<u8> {
    let (h, w) = mask.dim();
    let mut out = Array2::<u8>::zeros((h, w));
    let pixels: Vec<((usize, usize), f32)> = mask
        .indexed_iter()
        .filter(|(_, m)| **m)
        .map(|(p, _)| (p, lab_l([rgb[[p.0, p.1, 0]], rgb[[p.0, p.1, 1]], rgb[[p.0, p.1, 2]]])))
        .collect();
    if pixels.is_empty() {
        return out;
    }
    let lums: Vec<f32> = pixels.iter().map(|p| p.1).collect();
    let norm = normalized(&lums);
    let scale32 = scale as f32;
    for ((p, _), n) in pixels.iter().zip(norm) {
        out[*p] = cast_u8(((gs as f32 + n * (ge - gs) as f32) * scale32) as f64);
    }
    out
}

/// numpy's default `np.argsort` (introsort) for uint8 keys, reproduced so equal keys land in the
/// same order. shortcut: the depth-limit heapsort fallback is omitted (needs adversarial input).
pub fn numpy_argsort_u8(v: &[u8]) -> Vec<usize> {
    const SMALL: isize = 16;
    let n = v.len();
    let mut t: Vec<usize> = (0..n).collect();
    if n < 2 {
        return t;
    }
    let mut stack: Vec<(isize, isize)> = Vec::new();
    let (mut pl, mut pr) = (0isize, n as isize - 1);
    loop {
        while pr - pl > SMALL {
            let pm = pl + ((pr - pl) >> 1);
            let key = |t: &Vec<usize>, i: isize| v[t[i as usize]];
            if key(&t, pm) < key(&t, pl) {
                t.swap(pm as usize, pl as usize);
            }
            if key(&t, pr) < key(&t, pm) {
                t.swap(pr as usize, pm as usize);
            }
            if key(&t, pm) < key(&t, pl) {
                t.swap(pm as usize, pl as usize);
            }
            let vp = key(&t, pm);
            let (mut pi, mut pj) = (pl, pr - 1);
            t.swap(pm as usize, pj as usize);
            loop {
                loop {
                    pi += 1;
                    if key(&t, pi) >= vp {
                        break;
                    }
                }
                loop {
                    pj -= 1;
                    if vp >= key(&t, pj) {
                        break;
                    }
                }
                if pi >= pj {
                    break;
                }
                t.swap(pi as usize, pj as usize);
            }
            t.swap(pi as usize, (pr - 1) as usize);
            if pi - pl < pr - pi {
                stack.push((pi + 1, pr));
                pr = pi - 1;
            } else {
                stack.push((pl, pi - 1));
                pl = pi + 1;
            }
        }
        for pi in pl + 1..=pr {
            let vi = t[pi as usize];
            let vp = v[vi];
            let mut pj = pi;
            while pj > pl && vp < v[t[(pj - 1) as usize]] {
                t[pj as usize] = t[(pj - 1) as usize];
                pj -= 1;
            }
            t[pj as usize] = vi;
        }
        match stack.pop() {
            Some((l, r)) => (pl, pr) = (l, r),
            None => break,
        }
    }
    t
}
