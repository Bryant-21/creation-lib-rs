//! Collision shape generators: capsule, cylinder, sphere, auto-fit and optimised decompositions, fitted with a PCA axis.
//! The principal axis comes from a Jacobi eigen solve rather than LAPACK, so a fitted axis may differ in sign or in the last
//! bits; the shapes are geometrically equivalent.

use std::collections::{HashMap, HashSet};

use super::access::{structure, vec3_value, vec4_value};
use super::collision::{HAVOK_SCALE, create_box_shape, create_convex_shape};
use crate::model::{NifFile, NifValue};

type V3 = [f64; 3];

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn norm(a: V3) -> f64 {
    dot(a, a).sqrt()
}

fn mean_f32(verts: &[[f32; 3]]) -> [f32; 3] {
    let mut sum = [0f32; 3];
    for v in verts {
        for axis in 0..3 {
            sum[axis] += v[axis];
        }
    }
    sum.map(|s| s / verts.len() as f32)
}

fn principal_eigenvector(mut a: [[f64; 3]; 3]) -> V3 {
    let mut v = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for _ in 0..64 {
        let off = a[0][1].abs() + a[0][2].abs() + a[1][2].abs();
        if off < 1e-18 {
            break;
        }
        for (p, q) in [(0, 1), (0, 2), (1, 2)] {
            if a[p][q].abs() < 1e-300 {
                continue;
            }
            let theta = (a[q][q] - a[p][p]) / (2.0 * a[p][q]);
            let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
            let t = if theta == 0.0 { 1.0 } else { t };
            let c = 1.0 / (t * t + 1.0).sqrt();
            let s = t * c;
            for row in a.iter_mut() {
                let (akp, akq) = (row[p], row[q]);
                row[p] = c * akp - s * akq;
                row[q] = s * akp + c * akq;
            }
            let (mut rp, mut rq) = (a[p], a[q]);
            for (x, y) in rp.iter_mut().zip(rq.iter_mut()) {
                let (apk, aqk) = (*x, *y);
                *x = c * apk - s * aqk;
                *y = s * apk + c * aqk;
            }
            a[p] = rp;
            a[q] = rq;
            for row in v.iter_mut() {
                let (vkp, vkq) = (row[p], row[q]);
                row[p] = c * vkp - s * vkq;
                row[q] = s * vkp + c * vkq;
            }
        }
    }
    let largest = (0..3)
        .max_by(|&i, &j| a[i][i].total_cmp(&a[j][j]))
        .unwrap_or(0);
    [v[0][largest], v[1][largest], v[2][largest]]
}

struct PcaFit {
    center: V3,
    axis: V3,
    projections: Vec<f64>,
    centered: Vec<V3>,
}

fn fit_pca_axis(verts: &[[f32; 3]]) -> PcaFit {
    let center32 = mean_f32(verts);
    let center = center32.map(f64::from);
    let centered: Vec<V3> = verts
        .iter()
        .map(|v| [0, 1, 2].map(|a| f64::from(v[a] - center32[a])))
        .collect();
    let denom = (verts.len().saturating_sub(1)).max(1) as f64;
    let mut cov = [[0.0; 3]; 3];
    for c in &centered {
        for i in 0..3 {
            for j in 0..3 {
                cov[i][j] += c[i] * c[j];
            }
        }
    }
    for row in cov.iter_mut() {
        for cell in row.iter_mut() {
            *cell /= denom;
        }
    }
    let mut axis = principal_eigenvector(cov);
    let length = norm(axis).max(1e-12);
    axis = axis.map(|c| c / length);
    let projections = centered.iter().map(|c| dot(*c, axis)).collect();
    PcaFit { center, axis, projections, centered }
}

fn perpendicular_distances(fit: &PcaFit) -> Vec<f64> {
    fit.centered
        .iter()
        .zip(&fit.projections)
        .map(|(c, p)| norm(sub(*c, fit.axis.map(|a| a * p))))
        .collect()
}

fn min_max(values: &[f64]) -> (f64, f64) {
    values.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
        (lo.min(*v), hi.max(*v))
    })
}

fn max_of(values: &[f64]) -> f64 {
    values.iter().copied().fold(f64::NEG_INFINITY, f64::max)
}

fn elongation_ratio(verts: &[[f32; 3]]) -> f64 {
    let fit = fit_pca_axis(verts);
    let (lo, hi) = min_max(&fit.projections);
    let perp = perpendicular_distances(&fit);
    let perp_extent = if perp.is_empty() { 1e-12 } else { 2.0 * max_of(&perp) };
    (hi - lo) / perp_extent.max(1e-12)
}

fn axis_points(fit: &PcaFit) -> (V3, V3, f64) {
    let (lo, hi) = min_max(&fit.projections);
    let perp = perpendicular_distances(fit);
    let radius = if perp.is_empty() { 0.1 } else { max_of(&perp) };
    let at = |t: f64| [0, 1, 2].map(|a| fit.center[a] + fit.axis[a] * t);
    (at(lo), at(hi), radius)
}

pub fn create_capsule_shape(
    nif: &mut NifFile,
    verts_nif: &[[f32; 3]],
    havok_scale_factor: f64,
) -> Option<usize> {
    if verts_nif.len() < 2 {
        return None;
    }
    let fit = fit_pca_axis(verts_nif);
    let (p1, p2, radius) = axis_points(&fit);
    let s = 1.0 / havok_scale_factor;
    let r = NifValue::Float(radius * s);
    Some(nif.add_block_zeroed(
        "bhkCapsuleShape",
        [
            ("First Point", vec3_value(p1.map(|c| c * s))),
            ("Second Point", vec3_value(p2.map(|c| c * s))),
            ("Radius", r.clone()),
            ("Radius 1", r.clone()),
            ("Radius 2", r),
        ],
    ))
}

pub fn create_cylinder_shape(
    nif: &mut NifFile,
    verts_nif: &[[f32; 3]],
    radius: f64,
    havok_scale_factor: f64,
) -> Option<usize> {
    if verts_nif.len() < 2 {
        return None;
    }
    let fit = fit_pca_axis(verts_nif);
    let (a, b, cyl_radius) = axis_points(&fit);
    let s = 1.0 / havok_scale_factor;
    let vec4 = |p: V3| vec4_value([p[0] * s, p[1] * s, p[2] * s, 0.0]);
    Some(nif.add_block_zeroed(
        "bhkCylinderShape",
        [
            ("Vertex A", vec4(a)),
            ("Vertex B", vec4(b)),
            ("Cylinder Radius", NifValue::Float(cyl_radius * s)),
            ("Radius", NifValue::Float(radius)),
        ],
    ))
}

/// `bhkTransformShape` holding a translation-only matrix, as `m11..m44`.
pub(super) fn translation_transform(center: V3) -> NifValue {
    structure([
        ("m11", NifValue::Float(1.0)), ("m12", NifValue::Float(0.0)),
        ("m13", NifValue::Float(0.0)), ("m14", NifValue::Float(center[0])),
        ("m21", NifValue::Float(0.0)), ("m22", NifValue::Float(1.0)),
        ("m23", NifValue::Float(0.0)), ("m24", NifValue::Float(center[1])),
        ("m31", NifValue::Float(0.0)), ("m32", NifValue::Float(0.0)),
        ("m33", NifValue::Float(1.0)), ("m34", NifValue::Float(center[2])),
        ("m41", NifValue::Float(0.0)), ("m42", NifValue::Float(0.0)),
        ("m43", NifValue::Float(0.0)), ("m44", NifValue::Float(1.0)),
    ])
}

/// Returns `(transform_block_id, sphere_block_id)`.
pub fn create_sphere_shape(
    nif: &mut NifFile,
    verts_nif: &[[f32; 3]],
    radius: f64,
    havok_scale_factor: f64,
) -> Option<(usize, usize)> {
    if verts_nif.is_empty() {
        return None;
    }
    let s = 1.0 / havok_scale_factor;
    let centroid32 = mean_f32(verts_nif);
    let sphere_radius = verts_nif
        .iter()
        .map(|v| {
            let d = [0, 1, 2].map(|a| v[a] - centroid32[a]);
            f64::from(((d[0] * d[0] + d[1] * d[1]) + d[2] * d[2]).sqrt())
        })
        .fold(f64::NEG_INFINITY, f64::max);
    let sphere = nif.add_block_zeroed("bhkSphereShape", [("Radius", NifValue::Float(sphere_radius * s))]);
    let center = centroid32.map(|c| f64::from(c) * s);
    let transform = nif.add_block_zeroed(
        "bhkTransformShape",
        [
            ("Shape", NifValue::Ref(sphere as i32)),
            ("Transform", translation_transform(center)),
            ("Radius", NifValue::Float(radius)),
        ],
    );
    Some((transform, sphere))
}

/// Pick and create the best-fit primitive for a vertex cloud: capsule when
/// elongated (> 2.5), cylinder (> 1.5), box when roughly cuboid, else convex hull.
pub fn pick_best_primitive(nif: &mut NifFile, verts_nif: &[[f32; 3]], radius: f64) -> Option<usize> {
    if verts_nif.len() < 3 {
        return None;
    }
    let ratio = elongation_ratio(verts_nif);
    if ratio > 2.5 {
        return create_capsule_shape(nif, verts_nif, HAVOK_SCALE);
    }
    if ratio > 1.5 {
        return create_cylinder_shape(nif, verts_nif, radius, HAVOK_SCALE);
    }
    let mut extents = [0, 1, 2].map(|a| {
        let lo = verts_nif.iter().map(|v| v[a]).fold(f32::INFINITY, f32::min);
        let hi = verts_nif.iter().map(|v| v[a]).fold(f32::NEG_INFINITY, f32::max);
        hi - lo
    });
    extents.sort_by(f32::total_cmp);
    if extents[0] > 1e-6
        && extents[2] / extents[0] < 2.0
        && let Some((transform_id, _)) = create_box_shape(nif, verts_nif, radius, HAVOK_SCALE)
    {
        return Some(transform_id);
    }
    create_convex_shape(nif, verts_nif, radius, HAVOK_SCALE)
}

pub fn create_optimized_collision(
    nif: &mut NifFile,
    verts_nif: &[[f32; 3]],
    tri_indices: Option<&[[i32; 3]]>,
    radius: f64,
) -> Vec<usize> {
    if verts_nif.len() < 4 {
        if verts_nif.len() >= 2 {
            return create_capsule_shape(nif, verts_nif, HAVOK_SCALE).into_iter().collect();
        }
        return Vec::new();
    }
    let fit = fit_pca_axis(verts_nif);
    let (lo, hi) = min_max(&fit.projections);
    let ratio = {
        let perp = perpendicular_distances(&fit);
        let extent = if perp.is_empty() { 1e-12 } else { 2.0 * max_of(&perp) };
        (hi - lo) / extent.max(1e-12)
    };
    let perp = perpendicular_distances(&fit);
    let max_perp = if perp.is_empty() { 0.1 } else { max_of(&perp) };
    let tolerance = max_perp * 0.15;
    let outlier_indices: Vec<usize> = perp
        .iter()
        .enumerate()
        .filter(|(_, d)| **d > max_perp + tolerance)
        .map(|(i, _)| i)
        .collect();

    let primitive = if ratio > 2.0 {
        create_capsule_shape(nif, verts_nif, HAVOK_SCALE)
    } else if ratio > 1.3 {
        create_cylinder_shape(nif, verts_nif, radius, HAVOK_SCALE)
    } else {
        create_box_shape(nif, verts_nif, radius, HAVOK_SCALE).map(|(t, _)| t)
    };
    let Some(primitive) = primitive else {
        return create_convex_shape(nif, verts_nif, radius, HAVOK_SCALE).into_iter().collect();
    };
    let mut shape_ids = vec![primitive];
    if (outlier_indices.len() as f64) < verts_nif.len() as f64 * 0.10 {
        return shape_ids;
    }

    let clusters = match tri_indices {
        Some(tris) if !tris.is_empty() => cluster_by_adjacency(verts_nif, &outlier_indices, tris),
        _ => {
            let outliers: Vec<[f32; 3]> = outlier_indices.iter().map(|i| verts_nif[*i]).collect();
            cluster_spatial(&outliers)
        }
    };
    for cluster in clusters {
        if cluster.len() < 4 {
            continue;
        }
        if let Some(hull) = create_convex_shape(nif, &cluster, radius, HAVOK_SCALE) {
            shape_ids.push(hull);
        }
    }
    shape_ids
}

fn cluster_by_adjacency(
    verts: &[[f32; 3]],
    outlier_indices: &[usize],
    tri_indices: &[[i32; 3]],
) -> Vec<Vec<[f32; 3]>> {
    let outlier_set: HashSet<usize> = outlier_indices.iter().copied().collect();
    let mut adjacency: HashMap<usize, Vec<usize>> =
        outlier_set.iter().map(|v| (*v, Vec::new())).collect();
    for tri in tri_indices {
        let members: Vec<usize> = tri
            .iter()
            .map(|v| *v as usize)
            .filter(|v| outlier_set.contains(v))
            .collect();
        for i in 0..members.len() {
            for j in i + 1..members.len() {
                adjacency.get_mut(&members[i]).expect("outlier").push(members[j]);
                adjacency.get_mut(&members[j]).expect("outlier").push(members[i]);
            }
        }
    }
    let mut visited = HashSet::new();
    let mut clusters = Vec::new();
    for &start in outlier_indices {
        if visited.contains(&start) {
            continue;
        }
        let mut component = Vec::new();
        let mut queue = vec![start];
        while let Some(v) = queue.pop() {
            if !visited.insert(v) {
                continue;
            }
            component.push(verts[v]);
            queue.extend(adjacency[&v].iter().filter(|n| !visited.contains(n)));
        }
        clusters.push(component);
    }
    clusters
}

/// Greedy distance clustering: join the first cluster within 20% of the
/// bounding-box diagonal, else start a new one.
fn cluster_spatial(verts: &[[f32; 3]]) -> Vec<Vec<[f32; 3]>> {
    if verts.is_empty() {
        return Vec::new();
    }
    let extents = [0, 1, 2].map(|a| {
        let lo = verts.iter().map(|v| v[a]).fold(f32::INFINITY, f32::min);
        let hi = verts.iter().map(|v| v[a]).fold(f32::NEG_INFINITY, f32::max);
        f64::from(hi - lo)
    });
    let threshold = norm(extents) * 0.20;
    let mut clusters: Vec<Vec<[f32; 3]>> = Vec::new();
    let mut centroids: Vec<V3> = Vec::new();
    for vertex in verts {
        let p = vertex.map(f64::from);
        match centroids.iter().position(|c| norm(sub(p, *c)) < threshold) {
            Some(index) => {
                clusters[index].push(*vertex);
                let n = clusters[index].len() as f64;
                centroids[index] = [0, 1, 2].map(|a| {
                    clusters[index].iter().map(|v| f64::from(v[a])).sum::<f64>() / n
                });
            }
            None => {
                clusters.push(vec![*vertex]);
                centroids.push(p);
            }
        }
    }
    clusters
}

