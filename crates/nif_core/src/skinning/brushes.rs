//! Weight painting brush operations. Pure math, no UI. Scalar types follow numpy 2: weights are f32, brush parameters f64,
//! and `f32 op python-float` stays f32.

use std::collections::{BTreeSet, VecDeque};

use super::{BoneIndices, Weights, np_sum_f32};

pub type Adjacency = Vec<Vec<usize>>;

/// Vertex adjacency (sorted, unique neighbours per vertex).
pub fn build_adjacency(triangles: &[[u32; 3]], num_vertices: usize) -> Adjacency {
    let mut adj: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); num_vertices];
    for t in triangles {
        let (a, b, c) = (t[0] as usize, t[1] as usize, t[2] as usize);
        adj[a].extend([b, c]);
        adj[b].extend([a, c]);
        adj[c].extend([a, b]);
    }
    adj.into_iter().map(|s| s.into_iter().collect()).collect()
}

pub fn falloff_factor(distance: f64, radius: f64, falloff: f64) -> f64 {
    if radius <= 0.0 {
        return 0.0;
    }
    let t = distance / radius;
    if t >= 1.0 {
        return 0.0;
    }
    let base = 1.0 - t.powf(1.0 / falloff.max(0.01));
    base * base
}

pub fn ensure_bone_slot(weights: &mut [f32], bone_indices: &mut [i32], bone_idx: i32) -> usize {
    if let Some(j) = bone_indices.iter().position(|b| *b == bone_idx) {
        return j;
    }
    if let Some(j) = weights.iter().position(|w| *w <= 0.0) {
        bone_indices[j] = bone_idx;
        weights[j] = 0.0;
        return j;
    }
    let mut min_j = 0;
    for (j, w) in weights.iter().enumerate() {
        if *w < weights[min_j] {
            min_j = j;
        }
    }
    bone_indices[min_j] = bone_idx;
    weights[min_j] = 0.0;
    min_j
}

pub fn normalize_vertex(row: &mut [f32]) {
    let total = np_sum_f32(row);
    if total > 0.0 {
        for w in row.iter_mut() {
            *w /= total;
        }
    }
    for w in row.iter_mut() {
        *w = w.clamp(0.0, 1.0);
    }
}

fn norm_axis1(p: [f32; 3], c: [f32; 3]) -> f32 {
    let d = [p[0] - c[0], p[1] - c[1], p[2] - c[2]];
    (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
}

fn affected_in_radius(
    positions: &[[f32; 3]],
    center: [f32; 3],
    radius: f64,
    selection_mask: Option<&[bool]>,
) -> (Vec<f32>, Vec<usize>) {
    let dists: Vec<f32> = positions.iter().map(|p| norm_axis1(*p, center)).collect();
    let r = radius as f32;
    let affected = (0..dists.len())
        .filter(|&i| dists[i] < r && selection_mask.is_none_or(|m| m[i]))
        .collect();
    (dists, affected)
}

fn mask_factor(vertex_mask: Option<&[f32]>, vi: usize) -> f64 {
    vertex_mask.map_or(1.0, |m| 1.0 - f64::from(m[vi]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintMode {
    Add,
    Subtract,
    Set,
}

pub struct Brush<'a> {
    pub positions: &'a [[f32; 3]],
    pub center: [f32; 3],
    pub radius: f64,
    pub strength: f64,
    pub vertex_mask: Option<&'a [f32]>,
    pub selection_mask: Option<&'a [bool]>,
}

#[allow(clippy::too_many_arguments)]
pub fn paint_weight(
    weights: &[Vec<f32>],
    bone_indices: &[Vec<i32>],
    bone_idx: i32,
    brush: &Brush,
    mode: PaintMode,
    falloff: f64,
    auto_normalize: bool,
) -> (Weights, BoneIndices) {
    let (mut w, mut bi) = (weights.to_vec(), bone_indices.to_vec());
    let (dists, affected) = affected_in_radius(brush.positions, brush.center, brush.radius, brush.selection_mask);
    for vi in affected {
        let mf = mask_factor(brush.vertex_mask, vi);
        if mf <= 0.0 {
            continue;
        }
        let ff = falloff_factor(f64::from(dists[vi]), brush.radius, falloff);
        let delta = brush.strength * ff * mf;
        let slot = ensure_bone_slot(&mut w[vi], &mut bi[vi], bone_idx);
        let cur = w[vi][slot];
        w[vi][slot] = match mode {
            PaintMode::Add => {
                let x = cur + delta as f32;
                if x < 1.0 { x } else { 1.0 }
            }
            PaintMode::Subtract => {
                let x = cur - delta as f32;
                if x > 0.0 { x } else { 0.0 }
            }
            PaintMode::Set => delta.clamp(0.0, 1.0) as f32,
        };
        if auto_normalize {
            normalize_vertex(&mut w[vi]);
        }
    }
    (w, bi)
}

fn top_bones(map: Vec<(i32, f64)>, max_b: usize) -> Vec<(i32, f64)> {
    let mut sorted = map;
    sorted.sort_by(|a, b| b.1.total_cmp(&a.1));
    sorted.truncate(max_b);
    sorted
}

fn add_to(map: &mut Vec<(i32, f64)>, bi: i32, w: f64) {
    match map.iter_mut().find(|(b, _)| *b == bi) {
        Some(e) => e.1 += w,
        None => map.push((bi, w)),
    }
}

fn blend_slots(
    read_w: &[f32],
    write_w: &mut [f32],
    bi: &mut [i32],
    top: &[(i32, f64)],
    effective_strength: f64,
) {
    for j in 0..write_w.len() {
        if let Some(&(b, avg_w)) = top.get(j) {
            let orig_w = bi.iter().position(|x| *x == b).map_or(0.0, |k| f64::from(read_w[k]));
            write_w[j] = (orig_w * (1.0 - effective_strength) + avg_w * effective_strength) as f32;
            bi[j] = b;
        } else {
            write_w[j] = 0.0;
            bi[j] = 0;
        }
    }
}

pub fn smooth_weights(
    weights: &[Vec<f32>],
    bone_indices: &[Vec<i32>],
    adjacency: &Adjacency,
    brush: &Brush,
    iterations: usize,
) -> (Weights, BoneIndices) {
    let (mut w, mut bi) = (weights.to_vec(), bone_indices.to_vec());
    let max_b = w.first().map_or(0, Vec::len);
    let (_, affected) = affected_in_radius(brush.positions, brush.center, brush.radius, brush.selection_mask);
    for _ in 0..iterations {
        let mut new_w = w.clone();
        for &vi in &affected {
            let mf = mask_factor(brush.vertex_mask, vi);
            if mf <= 0.0 {
                continue;
            }
            let neighbors = &adjacency[vi];
            if neighbors.is_empty() {
                continue;
            }
            let mut map: Vec<(i32, f64)> = Vec::new();
            for &ni in neighbors {
                for j in 0..max_b {
                    let x = f64::from(w[ni][j]);
                    if x > 0.0 {
                        add_to(&mut map, bi[ni][j], x);
                    }
                }
            }
            let n = neighbors.len() as f64;
            for e in &mut map {
                e.1 /= n;
            }
            let top = top_bones(map, max_b);
            let (read, write) = (w[vi].clone(), &mut new_w[vi]);
            blend_slots(&read, write, &mut bi[vi], &top, brush.strength * mf);
            let total = np_sum_f32(write);
            if total > 0.0 {
                for x in write.iter_mut() {
                    *x /= total;
                }
            }
        }
        w = new_w;
    }
    (w, bi)
}

pub fn blur_weights(
    weights: &[Vec<f32>],
    bone_indices: &[Vec<i32>],
    brush: &Brush,
) -> (Weights, BoneIndices) {
    let (mut w, mut bi) = (weights.to_vec(), bone_indices.to_vec());
    let max_b = w.first().map_or(0, Vec::len);
    let (dists, affected) = affected_in_radius(brush.positions, brush.center, brush.radius, brush.selection_mask);
    if affected.is_empty() {
        return (w, bi);
    }
    let mut map: Vec<(i32, f64)> = Vec::new();
    for &vi in &affected {
        let inv = 1.0 / (f64::from(dists[vi]) + 1e-6);
        for j in 0..max_b {
            let x = f64::from(w[vi][j]);
            if x > 0.0 {
                add_to(&mut map, bi[vi][j], x * inv);
            }
        }
    }
    let total_inv = affected.iter().fold(0.0, |a, &vi| a + 1.0 / (f64::from(dists[vi]) + 1e-6));
    if total_inv > 0.0 {
        for e in &mut map {
            e.1 /= total_inv;
        }
    }
    let top = top_bones(map, max_b);
    for &vi in &affected {
        let mf = mask_factor(brush.vertex_mask, vi);
        if mf <= 0.0 {
            continue;
        }
        let eff = brush.strength * mf;
        for j in 0..max_b {
            if let Some(&(b, avg_w)) = top.get(j) {
                let orig_w = bi[vi].iter().position(|x| *x == b).map_or(0.0, |k| f64::from(w[vi][k]));
                w[vi][j] = (orig_w * (1.0 - eff) + avg_w * eff) as f32;
                bi[vi][j] = b;
            } else {
                w[vi][j] = 0.0;
                bi[vi][j] = 0;
            }
        }
        let total = np_sum_f32(&w[vi]);
        if total > 0.0 {
            for x in w[vi].iter_mut() {
                *x /= total;
            }
        }
    }
    (w, bi)
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub fn gradient_weights(
    weights: &[Vec<f32>],
    bone_indices: &[Vec<i32>],
    bone_idx: i32,
    positions: &[[f32; 3]],
    start: [f32; 3],
    end: [f32; 3],
    auto_normalize: bool,
) -> (Weights, BoneIndices) {
    let (mut w, mut bi) = (weights.to_vec(), bone_indices.to_vec());
    let dir = [end[0] - start[0], end[1] - start[1], end[2] - start[2]];
    let length_sq = dot3(dir, dir);
    if f64::from(length_sq) < 1e-12 {
        return (w, bi);
    }
    let max_dist = f64::from(length_sq.sqrt());
    for vi in 0..positions.len() {
        let p = positions[vi];
        let to_vert = [p[0] - start[0], p[1] - start[1], p[2] - start[2]];
        let t = dot3(to_vert, dir) / length_sq;
        #[allow(clippy::manual_range_contains)] // NaN must fall through
        if t < 0.0 || t > 1.0 {
            continue;
        }
        let closest = [start[0] + t * dir[0], start[1] + t * dir[1], start[2] + t * dir[2]];
        let off = [p[0] - closest[0], p[1] - closest[1], p[2] - closest[2]];
        if f64::from(dot3(off, off).sqrt()) > max_dist {
            continue;
        }
        let slot = ensure_bone_slot(&mut w[vi], &mut bi[vi], bone_idx);
        w[vi][slot] = 1.0 - t;
        if auto_normalize {
            normalize_vertex(&mut w[vi]);
        }
    }
    (w, bi)
}

const MIRROR_PAIRS: [(&str, &str); 6] =
    [("L", "R"), ("Left", "Right"), ("l_", "r_"), ("L_", "R_"), ("LArm", "RArm"), ("LLeg", "RLeg")];

fn bone_mirror_map(bone_names: &[String]) -> std::collections::HashMap<i32, i32> {
    let mut map = std::collections::HashMap::new();
    for (i, name) in bone_names.iter().enumerate() {
        if map.contains_key(&(i as i32)) {
            continue;
        }
        for (l, r) in MIRROR_PAIRS {
            let mirror = if name.contains(l) {
                name.replacen(l, r, 1)
            } else if name.contains(r) {
                name.replacen(r, l, 1)
            } else {
                continue;
            };
            if let Some(j) = bone_names.iter().position(|n| *n == mirror) {
                map.insert(i as i32, j as i32);
                map.insert(j as i32, i as i32);
                break;
            }
        }
    }
    map
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorSide {
    Positive,
    Negative,
    Both,
}

/// Mirror weights across `axis` (0=X,1=Y,2=Z), swapping L/R bones.
pub fn mirror_weights(
    weights: &[Vec<f32>],
    bone_indices: &[Vec<i32>],
    bone_names: &[String],
    positions: &[[f32; 3]],
    axis: usize,
    tolerance: f64,
    source_side: MirrorSide,
) -> (Weights, BoneIndices) {
    let mirror = bone_mirror_map(bone_names);
    let tol32 = tolerance as f32;
    let wide = |p: [f32; 3]| [f64::from(p[0]), f64::from(p[1]), f64::from(p[2])];

    let copy_side = |w: &mut Weights, bi: &mut BoneIndices, source_positive: bool| {
        let (src, tgt): (Vec<usize>, Vec<usize>) = if source_positive {
            (
                (0..positions.len()).filter(|&i| positions[i][axis] > tol32).collect(),
                (0..positions.len()).filter(|&i| positions[i][axis] < -tol32).collect(),
            )
        } else {
            (
                (0..positions.len()).filter(|&i| positions[i][axis] < -tol32).collect(),
                (0..positions.len()).filter(|&i| positions[i][axis] > tol32).collect(),
            )
        };
        if src.is_empty() || tgt.is_empty() {
            return;
        }
        let tgt_pts: Vec<[f64; 3]> = tgt.iter().map(|&i| wide(positions[i])).collect();
        for &si in &src {
            let mut q = positions[si];
            q[axis] = -q[axis];
            let (dist, idx) = super::k_nearest(&tgt_pts, wide(q), 1)[0];
            if dist > tolerance {
                continue;
            }
            let ti = tgt[idx];
            for j in 0..w[si].len() {
                let b = bi[si][j];
                let wt = w[si][j];
                bi[ti][j] = mirror.get(&b).copied().unwrap_or(b);
                w[ti][j] = wt;
            }
        }
    };

    let (mut w, mut bi) = (weights.to_vec(), bone_indices.to_vec());
    match source_side {
        MirrorSide::Negative => copy_side(&mut w, &mut bi, false),
        MirrorSide::Positive => copy_side(&mut w, &mut bi, true),
        MirrorSide::Both => {
            let (orig_w, orig_bi) = (w.clone(), bi.clone());
            copy_side(&mut w, &mut bi, true);
            let (mut pos_to_neg_w, mut pos_to_neg_bi) = (w, bi);
            let (mut w2, mut bi2) = (orig_w, orig_bi);
            copy_side(&mut w2, &mut bi2, false);
            for i in 0..positions.len() {
                if positions[i][axis] > tol32 {
                    pos_to_neg_w[i] = w2[i].clone();
                    pos_to_neg_bi[i] = bi2[i].clone();
                }
            }
            w = pos_to_neg_w;
            bi = pos_to_neg_bi;
        }
    }
    (w, bi)
}

#[allow(clippy::too_many_arguments)]
pub fn flood_fill_weight(
    weights: &[Vec<f32>],
    bone_indices: &[Vec<i32>],
    bone_idx: i32,
    weight_value: f64,
    start_vertex: usize,
    adjacency: &Adjacency,
    threshold: f64,
    auto_normalize: bool,
    vertex_mask: Option<&[f32]>,
    selection_mask: Option<&[bool]>,
) -> (Weights, BoneIndices) {
    let (mut w, mut bi) = (weights.to_vec(), bone_indices.to_vec());
    if start_vertex >= w.len() {
        return (w, bi);
    }
    let thr32 = threshold as f32;
    let mut visited = vec![false; w.len()];
    visited[start_vertex] = true;
    let mut queue = VecDeque::from([start_vertex]);
    while let Some(vi) = queue.pop_front() {
        if vertex_mask.is_some_and(|m| m[vi] >= 1.0) || selection_mask.is_some_and(|m| !m[vi]) {
            continue;
        }
        let slot = ensure_bone_slot(&mut w[vi], &mut bi[vi], bone_idx);
        w[vi][slot] = weight_value.clamp(0.0, 1.0) as f32;
        if auto_normalize {
            normalize_vertex(&mut w[vi]);
        }
        for &ni in &adjacency[vi] {
            if visited[ni] || selection_mask.is_some_and(|m| !m[ni]) {
                continue;
            }
            let has_weight = bi[ni].iter().zip(&w[ni]).any(|(b, x)| *b == bone_idx && *x >= thr32);
            let total_w = f64::from(np_sum_f32(&w[ni]));
            if has_weight || total_w < threshold {
                visited[ni] = true;
                queue.push_back(ni);
            }
        }
    }
    (w, bi)
}
