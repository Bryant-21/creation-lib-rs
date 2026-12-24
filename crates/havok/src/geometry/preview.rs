use std::collections::HashSet;
use std::f64::consts::PI;

use crate::error::{HavokError, HavokResult};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PreviewMesh {
    pub vertices: Vec<[f64; 3]>,
    pub triangles: Vec<[usize; 3]>,
}

pub fn merge_preview_meshes(meshes: &[PreviewMesh]) -> Option<PreviewMesh> {
    let mut merged = PreviewMesh::default();
    for mesh in meshes {
        if mesh.vertices.is_empty() || mesh.triangles.is_empty() {
            continue;
        }
        let offset = merged.vertices.len();
        merged.vertices.extend_from_slice(&mesh.vertices);
        merged.triangles.extend(
            mesh.triangles
                .iter()
                .map(|[a, b, c]| [a + offset, b + offset, c + offset]),
        );
    }
    (!merged.vertices.is_empty()).then_some(merged)
}

pub fn wireframe_lines(mesh: &PreviewMesh) -> Vec<[f64; 3]> {
    if mesh.vertices.is_empty() || mesh.triangles.is_empty() {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for &[a, b, c] in &mesh.triangles {
        for (first, second) in [(a, b), (b, c), (c, a)] {
            if seen.insert((first.min(second), first.max(second))) {
                lines.push(mesh.vertices[first]);
                lines.push(mesh.vertices[second]);
            }
        }
    }
    lines
}

pub fn capsule_from_endpoints(
    point_a: [f64; 3],
    point_b: [f64; 3],
    radius: f64,
    havok_scale: f64,
    segments: usize,
    hemi_rings: usize,
) -> HavokResult<PreviewMesh> {
    let a = scale3(point_a, havok_scale);
    let b = scale3(point_b, havok_scale);
    let radius = radius * havok_scale;
    let direction = sub3(b, a);
    let (basis_u, basis_v) = orthonormal_basis(direction);
    let axis = normalize(direction);

    let mut vertices = Vec::with_capacity(2 * (hemi_rings + 1) * segments);
    for ring in 0..=hemi_rings {
        let angle = (PI / 2.0) * (ring as f64 / hemi_rings as f64);
        let radial = angle.sin() * radius;
        let offset = angle.cos() * radius;
        for segment in 0..segments {
            let phi = 2.0 * PI * segment as f64 / segments as f64;
            let (cos_phi, sin_phi) = (phi.cos(), phi.sin());
            let ring_dir = [
                cos_phi * basis_u[0] + sin_phi * basis_v[0],
                cos_phi * basis_u[1] + sin_phi * basis_v[1],
                cos_phi * basis_u[2] + sin_phi * basis_v[2],
            ];
            for (end, sign) in [(a, -1.0), (b, 1.0)] {
                vertices.push([
                    end[0] + sign * axis[0] * offset + ring_dir[0] * radial,
                    end[1] + sign * axis[1] * offset + ring_dir[1] * radial,
                    end[2] + sign * axis[2] * offset + ring_dir[2] * radial,
                ]);
            }
        }
    }

    let triangles = convex_hull_triangles(&vertices)?;
    Ok(PreviewMesh { vertices, triangles })
}

pub fn sphere_from_center(
    center: [f64; 3],
    radius: f64,
    havok_scale: f64,
    segments: usize,
    rings: usize,
) -> PreviewMesh {
    let center = scale3(center, havok_scale);
    let radius = radius * havok_scale;

    let mut vertices = Vec::with_capacity((rings + 1) * segments);
    for ring in 0..=rings {
        let theta = PI * ring as f64 / rings as f64;
        let (sin_theta, cos_theta) = (theta.sin(), theta.cos());
        for segment in 0..segments {
            let phi = 2.0 * PI * segment as f64 / segments as f64;
            vertices.push([
                center[0] + radius * sin_theta * phi.cos(),
                center[1] + radius * sin_theta * phi.sin(),
                center[2] + radius * cos_theta,
            ]);
        }
    }

    let mut triangles = Vec::with_capacity(2 * rings * segments);
    for ring in 0..rings {
        for segment in 0..segments {
            let next_segment = (segment + 1) % segments;
            let current = ring * segments + segment;
            let next_row = (ring + 1) * segments + segment;
            let current_next = ring * segments + next_segment;
            let next_row_next = (ring + 1) * segments + next_segment;
            triangles.push([current, next_row, current_next]);
            triangles.push([current_next, next_row, next_row_next]);
        }
    }
    PreviewMesh { vertices, triangles }
}

pub fn box_from_half_extents(half_extents: [f64; 3], havok_scale: f64, center: [f64; 3]) -> PreviewMesh {
    let [hx, hy, hz] = scale3(half_extents, havok_scale);
    let [cx, cy, cz] = scale3(center, havok_scale);
    let vertices = vec![
        [cx - hx, cy - hy, cz - hz],
        [cx + hx, cy - hy, cz - hz],
        [cx + hx, cy + hy, cz - hz],
        [cx - hx, cy + hy, cz - hz],
        [cx - hx, cy - hy, cz + hz],
        [cx + hx, cy - hy, cz + hz],
        [cx + hx, cy + hy, cz + hz],
        [cx - hx, cy + hy, cz + hz],
    ];
    let triangles = vec![
        [0, 1, 2],
        [0, 2, 3],
        [4, 6, 5],
        [4, 7, 6],
        [0, 4, 5],
        [0, 5, 1],
        [1, 5, 6],
        [1, 6, 2],
        [2, 6, 7],
        [2, 7, 3],
        [3, 7, 4],
        [3, 4, 0],
    ];
    PreviewMesh { vertices, triangles }
}

fn convex_hull_triangles(vertices: &[[f64; 3]]) -> HavokResult<Vec<[usize; 3]>> {
    if vertices.len() < 3 {
        return Ok(Vec::new());
    }
    convex_hull_simplices(vertices).map_err(|reason| {
        HavokError::InvalidInput(format!("failed to build 3D convex hull preview triangles: {reason}"))
    })
}

/// scipy-style hull simplices as triangles; empty below 4 points or for collinear input.
pub fn convex_hull_simplices(vertices: &[[f64; 3]]) -> Result<Vec<[usize; 3]>, String> {
    if vertices.len() < 4 {
        return Ok(Vec::new());
    }
    Ok(super::quickhull::quickhull_3d(vertices))
}

fn orthonormal_basis(direction: [f64; 3]) -> ([f64; 3], [f64; 3]) {
    let axis = normalize(direction);
    let reference = if axis[2].abs() < 0.95 { [0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0] };
    let u = normalize(cross(reference, axis));
    let v = normalize(cross(axis, u));
    (u, v)
}

fn normalize(vector: [f64; 3]) -> [f64; 3] {
    let length = vector.iter().map(|c| c * c).sum::<f64>().sqrt();
    if length <= 1e-8 {
        return [1.0, 0.0, 0.0];
    }
    vector.map(|c| c / length)
}

fn cross(left: [f64; 3], right: [f64; 3]) -> [f64; 3] {
    [
        left[1] * right[2] - left[2] * right[1],
        left[2] * right[0] - left[0] * right[2],
        left[0] * right[1] - left[1] * right[0],
    ]
}

fn scale3(value: [f64; 3], factor: f64) -> [f64; 3] {
    value.map(|c| c * factor)
}

fn sub3(left: [f64; 3], right: [f64; 3]) -> [f64; 3] {
    [left[0] - right[0], left[1] - right[1], left[2] - right[2]]
}
