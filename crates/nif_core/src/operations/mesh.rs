//! Mesh operations: bounds, degenerate triangles, face and UV flips.

use super::access::{array, field, field_mut, field_num, structure, triangle, vec3_lenient, vec3_value};
use super::OperationResult;
use crate::model::{NifFile, NifValue};

/// Shapes an operation applies to: the given block, or every `BSTriShape`.
pub fn target_shapes(nif: &NifFile, block_id: Option<usize>) -> Vec<usize> {
    match block_id {
        Some(id) => nif.get_block(id).map(|_| id).into_iter().collect(),
        None => nif.find_blocks("BSTriShape"),
    }
}

pub fn update_bounds(nif: &mut NifFile, block_id: Option<usize>) -> OperationResult {
    let mut modified = Vec::new();
    for id in target_shapes(nif, block_id) {
        let points: Vec<[f64; 3]> = array(nif.blocks[id].get_field("Vertex Data"))
            .iter()
            .map(|vd| vec3_lenient(field(vd, "Vertex")))
            .collect();
        if points.is_empty() {
            continue;
        }
        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for p in &points {
            for axis in 0..3 {
                lo[axis] = lo[axis].min(p[axis]);
                hi[axis] = hi[axis].max(p[axis]);
            }
        }
        let center = [
            (lo[0] + hi[0]) / 2.0,
            (lo[1] + hi[1]) / 2.0,
            (lo[2] + hi[2]) / 2.0,
        ];
        let radius = points
            .iter()
            .map(|p| {
                ((p[0] - center[0]).powi(2) + (p[1] - center[1]).powi(2) + (p[2] - center[2]).powi(2))
                    .sqrt()
            })
            .fold(f64::NEG_INFINITY, f64::max);
        nif.blocks[id].set_field(
            "Bounding Sphere",
            structure([("Center", vec3_value(center)), ("Radius", NifValue::Float(radius))]),
        );
        modified.push(id);
    }
    OperationResult::ok(format!("Updated bounds on {} shape(s)", modified.len()), modified)
}

pub fn prune_degenerate_tris(nif: &mut NifFile, block_id: Option<usize>) -> OperationResult {
    let mut total_removed = 0;
    let mut modified = Vec::new();
    for id in target_shapes(nif, block_id) {
        let triangles = array(nif.blocks[id].get_field("Triangles")).to_vec();
        if triangles.is_empty() {
            continue;
        }
        let clean: Vec<NifValue> = triangles
            .iter()
            .filter(|t| {
                let [a, b, c] = triangle(t).unwrap_or([0; 3]);
                a != b && b != c && a != c
            })
            .cloned()
            .collect();
        let removed = triangles.len() - clean.len();
        if removed > 0 {
            let count = clean.len() as u64;
            let block = &mut nif.blocks[id];
            block.set_field("Triangles", NifValue::Array(clean));
            block.set_field("Num Triangles", NifValue::UInt(count));
            total_removed += removed;
            modified.push(id);
        }
    }
    OperationResult::ok(format!("Pruned {total_removed} degenerate triangle(s)"), modified)
}

pub fn flip_faces(nif: &mut NifFile, block_id: Option<usize>) -> OperationResult {
    let mut modified = Vec::new();
    for id in target_shapes(nif, block_id) {
        let Some(NifValue::Array(triangles)) = nif.blocks[id].get_field_mut("Triangles") else {
            continue;
        };
        if triangles.is_empty() {
            continue;
        }
        for t in triangles.iter_mut() {
            if let NifValue::Struct(fields) = t {
                let v1 = fields.get("v1").cloned().unwrap_or(NifValue::UInt(0));
                let v2 = fields.get("v2").cloned().unwrap_or(NifValue::UInt(0));
                fields.insert("v1".into(), v2);
                fields.insert("v2".into(), v1);
            }
        }
        modified.push(id);
    }
    OperationResult::ok(format!("Flipped faces on {} shape(s)", modified.len()), modified)
}

pub fn flip_uvs_v(nif: &mut NifFile, block_id: Option<usize>) -> OperationResult {
    let mut modified = Vec::new();
    for id in target_shapes(nif, block_id) {
        let Some(NifValue::Array(vertex_data)) = nif.blocks[id].get_field_mut("Vertex Data") else {
            continue;
        };
        if vertex_data.is_empty() {
            continue;
        }
        for vd in vertex_data.iter_mut() {
            if let Some(uv) = field_mut(vd, "UV") {
                let v = field_num(uv, "v").unwrap_or(0.0);
                if let NifValue::Struct(fields) = uv {
                    fields.insert("v".into(), NifValue::Float(1.0 - v));
                }
            }
        }
        modified.push(id);
    }
    OperationResult::ok(format!("Flipped UV V on {} shape(s)", modified.len()), modified)
}

