use super::access::{array, field, field_mut, field_num, triangle, vec3_lenient, vec3_value};
use super::mesh::target_shapes;
use super::OperationResult;
use crate::model::{NifFile, NifValue};

/// Recomputes area-weighted smooth normals. Arithmetic stays in `f32` and accumulates column by column like numpy
/// `add.at`, so results are reproducible bit for bit.
pub fn fix_normals(nif: &mut NifFile, block_id: Option<usize>) -> OperationResult {
    let mut modified = Vec::new();
    for id in target_shapes(nif, block_id) {
        let block = &nif.blocks[id];
        let vertex_data = array(block.get_field("Vertex Data"));
        let triangles = array(block.get_field("Triangles"));
        if vertex_data.is_empty() || triangles.is_empty() {
            continue;
        }
        let verts: Vec<[f32; 3]> = vertex_data
            .iter()
            .map(|vd| {
                let p = vec3_lenient(field(vd, "Vertex"));
                [p[0] as f32, p[1] as f32, p[2] as f32]
            })
            .collect();
        let tris: Vec<[usize; 3]> = triangles
            .iter()
            .map(|t| {
                let t = triangle(t).unwrap_or([0; 3]);
                [t[0] as usize, t[1] as usize, t[2] as usize]
            })
            .collect();
        if tris.iter().flatten().any(|&i| i >= verts.len()) {
            return OperationResult::fail(format!("Block {id} has out-of-range triangle indices"));
        }
        let face_normals: Vec<[f32; 3]> = tris
            .iter()
            .map(|t| {
                let (v0, v1, v2) = (verts[t[0]], verts[t[1]], verts[t[2]]);
                let a = [v1[0] - v0[0], v1[1] - v0[1], v1[2] - v0[2]];
                let b = [v2[0] - v0[0], v2[1] - v0[1], v2[2] - v0[2]];
                [
                    a[1] * b[2] - a[2] * b[1],
                    a[2] * b[0] - a[0] * b[2],
                    a[0] * b[1] - a[1] * b[0],
                ]
            })
            .collect();
        let mut normals = vec![[0f32; 3]; verts.len()];
        for col in 0..3 {
            for (t, face) in tris.iter().zip(&face_normals) {
                let n = &mut normals[t[col]];
                for axis in 0..3 {
                    n[axis] += face[axis];
                }
            }
        }
        for n in &mut normals {
            let mut length = ((n[0] * n[0] + n[1] * n[1]) + n[2] * n[2]).sqrt();
            if length < 1e-8 {
                length = 1.0;
            }
            for axis in n.iter_mut() {
                *axis /= length;
            }
        }
        if let Some(NifValue::Array(vertex_data)) = nif.blocks[id].get_field_mut("Vertex Data") {
            for (vd, n) in vertex_data.iter_mut().zip(&normals) {
                if let NifValue::Struct(fields) = vd {
                    fields.insert(
                        "Normal".into(),
                        vec3_value([n[0] as f64, n[1] as f64, n[2] as f64]),
                    );
                }
            }
        }
        modified.push(id);
    }
    OperationResult::ok(format!("Fixed normals on {} shape(s)", modified.len()), modified)
}

pub fn flip_normals(nif: &mut NifFile, block_id: Option<usize>) -> OperationResult {
    let mut modified = Vec::new();
    for id in target_shapes(nif, block_id) {
        let Some(NifValue::Array(vertex_data)) = nif.blocks[id].get_field_mut("Vertex Data") else {
            continue;
        };
        if vertex_data.is_empty() {
            continue;
        }
        for vd in vertex_data.iter_mut() {
            if let Some(n @ NifValue::Struct(_)) = field_mut(vd, "Normal") {
                let p = vec3_lenient(Some(n));
                *n = vec3_value([-p[0], -p[1], -p[2]]);
            }
        }
        modified.push(id);
    }
    OperationResult::ok(format!("Flipped normals on {} shape(s)", modified.len()), modified)
}

pub fn normalize_normals(nif: &mut NifFile, block_id: Option<usize>) -> OperationResult {
    let mut modified = Vec::new();
    for id in target_shapes(nif, block_id) {
        let Some(NifValue::Array(vertex_data)) = nif.blocks[id].get_field_mut("Vertex Data") else {
            continue;
        };
        if vertex_data.is_empty() {
            continue;
        }
        let mut fixed = 0;
        for vd in vertex_data.iter_mut() {
            let Some(n @ NifValue::Struct(_)) = field_mut(vd, "Normal") else {
                continue;
            };
            let (nx, ny, nz) = (
                field_num(n, "x").unwrap_or(0.0),
                field_num(n, "y").unwrap_or(0.0),
                field_num(n, "z").unwrap_or(0.0),
            );
            let length = (nx * nx + ny * ny + nz * nz).powf(0.5);
            if length > 1e-8 && (length - 1.0).abs() > 1e-4 {
                *n = vec3_value([nx / length, ny / length, nz / length]);
                fixed += 1;
            }
        }
        if fixed > 0 {
            modified.push(id);
        }
    }
    OperationResult::ok(
        format!("Normalized normals on {} shape(s)", modified.len()),
        modified,
    )
}
