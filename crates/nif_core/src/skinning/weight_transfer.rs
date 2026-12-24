use super::{BoneIndices, SkinData, Weights, k_nearest, np_sum_f32, np_sum_f64};

type V3 = [f64; 3];

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
/// numpy `dot` on 3-vectors: FMA chain (BLAS ddot).
fn dot(a: V3, b: V3) -> f64 {
    a[2].mul_add(b[2], a[1].mul_add(b[1], a[0] * b[0]))
}
fn cross(a: V3, b: V3) -> V3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn widen(v: [f32; 3]) -> V3 {
    [f64::from(v[0]), f64::from(v[1]), f64::from(v[2])]
}

fn barycentric_coords(point: V3, v0: V3, v1: V3, v2: V3) -> (V3, f64) {
    let edge1 = sub(v1, v0);
    let edge2 = sub(v2, v0);
    let normal = cross(edge1, edge2);
    let area2 = dot(normal, normal);
    if area2 < 1e-12 {
        return ([1.0, 0.0, 0.0], f64::INFINITY);
    }
    let len = area2.sqrt();
    let n_hat = [normal[0] / len, normal[1] / len, normal[2] / len];
    let plane_dist = dot(sub(point, v0), n_hat);
    let projected = [
        point[0] - plane_dist * n_hat[0],
        point[1] - plane_dist * n_hat[1],
        point[2] - plane_dist * n_hat[2],
    ];
    let dp = sub(projected, v0);
    let d00 = dot(edge1, edge1);
    let d01 = dot(edge1, edge2);
    let d11 = dot(edge2, edge2);
    let d20 = dot(dp, edge1);
    let d21 = dot(dp, edge2);
    let denom = d00 * d11 - d01 * d01;
    if denom.abs() < 1e-12 {
        return ([1.0, 0.0, 0.0], f64::INFINITY);
    }
    let v = (d11 * d20 - d01 * d21) / denom;
    let w = (d00 * d21 - d01 * d20) / denom;
    ([1.0 - v - w, v, w], plane_dist.abs())
}

fn find_nearest_triangle(point: V3, centroids: &[V3], verts: &[V3], tris: &[[u32; 3]]) -> (usize, V3, f64) {
    let mut best_tri = 0;
    let mut best_bary = [1.0, 0.0, 0.0];
    let mut best_score = f64::INFINITY;
    for (_, ti) in k_nearest(centroids, point, 8) {
        let t = tris[ti];
        let (v0, v1, v2) = (verts[t[0] as usize], verts[t[1] as usize], verts[t[2] as usize]);
        let (bary, _) = barycentric_coords(point, v0, v1, v2);
        let mut c = [bary[0].clamp(0.0, 1.0), bary[1].clamp(0.0, 1.0), bary[2].clamp(0.0, 1.0)];
        let s = np_sum_f64(&c) + 1e-12;
        for x in &mut c {
            *x /= s;
        }
        let closest = [
            c[0] * v0[0] + c[1] * v1[0] + c[2] * v2[0],
            c[0] * v0[1] + c[1] * v1[1] + c[2] * v2[1],
            c[0] * v0[2] + c[1] * v1[2] + c[2] * v2[2],
        ];
        let d = sub(point, closest);
        let dist = dot(d, d).sqrt();
        if dist < best_score {
            best_score = dist;
            best_tri = ti;
            best_bary = bary;
        }
    }
    (best_tri, best_bary, best_score)
}

/// Sort heaviest first (stable), keep `max_b`, store as f32, then normalize in f32.
fn finish_row(mut map: Vec<(i32, f64)>, out_w: &mut [f32], out_bi: &mut [i32]) {
    map.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (j, (bi, w)) in map.into_iter().take(out_w.len()).enumerate() {
        out_bi[j] = bi;
        out_w[j] = w as f32;
    }
    let total = np_sum_f32(out_w);
    if total > 0.0 {
        for w in out_w.iter_mut() {
            *w /= total;
        }
    }
}

fn accumulate(map: &mut Vec<(i32, f64)>, bi: i32, w: f64) {
    match map.iter_mut().find(|(b, _)| *b == bi) {
        Some(e) => e.1 += w,
        None => map.push((bi, w)),
    }
}

fn interpolate_weights(bary: V3, tri: [u32; 3], source: &SkinData, out_w: &mut [f32], out_bi: &mut [i32]) {
    let mut bc = [bary[0].clamp(0.0, 1.0), bary[1].clamp(0.0, 1.0), bary[2].clamp(0.0, 1.0)];
    let sum = np_sum_f64(&bc);
    if sum < 1e-12 {
        bc = [1.0, 0.0, 0.0];
    } else {
        for x in &mut bc {
            *x /= sum;
        }
    }
    let mut map = Vec::new();
    for (corner, c) in bc.iter().enumerate() {
        let vi = tri[corner] as usize;
        for j in 0..out_w.len() {
            let w = f64::from(source.weights[vi][j]);
            if w > 0.0 {
                accumulate(&mut map, source.bone_indices[vi][j], w * c);
            }
        }
    }
    finish_row(map, out_w, out_bi);
}

fn proximity_row(source: &SkinData, src_verts: &[V3], target: V3, radius: f64, out_w: &mut [f32], out_bi: &mut [i32]) {
    let near = k_nearest(src_verts, target, 8);
    let mut valid: Vec<(f64, usize)> = near.iter().copied().filter(|(d, _)| *d <= radius).collect();
    if valid.is_empty() {
        valid.push(near[0]);
    }
    let mut inv: Vec<f64> = valid.iter().map(|(d, _)| 1.0 / (d + 1e-6)).collect();
    let s = np_sum_f64(&inv);
    for x in &mut inv {
        *x /= s;
    }
    let mut map = Vec::new();
    for ((_, vi), idw) in valid.iter().zip(&inv) {
        for j in 0..out_w.len() {
            let w = f64::from(source.weights[*vi][j]);
            if w > 0.0 {
                accumulate(&mut map, source.bone_indices[*vi][j], w * idw);
            }
        }
    }
    finish_row(map, out_w, out_bi);
}

#[derive(Debug, Clone, PartialEq)]
pub struct TransferStats {
    pub method: String,
    pub transferred: usize,
    pub fallback_count: usize,
    /// Present for the hybrid method only.
    pub fallback_threshold: Option<f64>,
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

/// Transfer bone weights from `source` to the target mesh. `method` is "barycentric",
/// "proximity" or "hybrid" (anything else behaves as barycentric). A `fallback_threshold`
/// of 0 auto-computes three times the source's median first-edge length.
pub fn transfer_weights(
    source: &SkinData,
    target_vertices: &[[f32; 3]],
    method: &str,
    search_radius: f64,
    fallback_threshold: f64,
) -> (Weights, BoneIndices, TransferStats) {
    let n_target = target_vertices.len();
    let max_b = if source.num_vertices() > 0 { source.weights[0].len() } else { 4 };
    let mut out_w = vec![vec![0.0f32; max_b]; n_target];
    let mut out_bi = vec![vec![0i32; max_b]; n_target];
    let mut stats =
        TransferStats { method: method.to_string(), transferred: 0, fallback_count: 0, fallback_threshold: None };

    if source.num_vertices() == 0 || source.num_triangles() == 0 {
        return (out_w, out_bi, stats);
    }
    let src_verts: Vec<V3> = source.vertices.iter().map(|v| widen(*v)).collect();

    if method == "proximity" {
        for i in 0..n_target {
            proximity_row(source, &src_verts, widen(target_vertices[i]), search_radius, &mut out_w[i], &mut out_bi[i]);
        }
        stats.transferred = n_target;
        return (out_w, out_bi, stats);
    }

    let tris = &source.triangles;
    let centroids: Vec<V3> = tris
        .iter()
        .map(|t| {
            let (a, b, c) = (src_verts[t[0] as usize], src_verts[t[1] as usize], src_verts[t[2] as usize]);
            [(a[0] + b[0] + c[0]) / 3.0, (a[1] + b[1] + c[1]) / 3.0, (a[2] + b[2] + c[2]) / 3.0]
        })
        .collect();

    let mut threshold = fallback_threshold;
    if method == "hybrid" && threshold <= 0.0 {
        let e0 = tris
            .iter()
            .map(|t| {
                let d = sub(src_verts[t[1] as usize], src_verts[t[0] as usize]);
                dot(d, d).sqrt()
            })
            .collect();
        threshold = median(e0) * 3.0;
    }

    for i in 0..n_target {
        let pt = widen(target_vertices[i]);
        let (tri_idx, bary, dist) = find_nearest_triangle(pt, &centroids, &src_verts, tris);
        if method == "hybrid" && dist > threshold {
            stats.fallback_count += 1;
            proximity_row(source, &src_verts, pt, search_radius, &mut out_w[i], &mut out_bi[i]);
        } else {
            interpolate_weights(bary, tris[tri_idx], source, &mut out_w[i], &mut out_bi[i]);
        }
    }
    stats.transferred = n_target;
    if method == "hybrid" {
        stats.fallback_threshold = Some(threshold);
    }
    (out_w, out_bi, stats)
}
