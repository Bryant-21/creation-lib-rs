use std::collections::HashMap;

use super::access::{array, triangle, triangle_value};
use super::OperationResult;
use crate::model::{NifFile, NifValue};

/// Convert strip indices (`Points`, else `Strips`) into `Triangles`.
pub fn triangulate(nif: &mut NifFile, block_id: usize) -> OperationResult {
    let Some(block) = nif.get_block(block_id) else {
        return OperationResult::fail(format!("Block {block_id} not found"));
    };
    let strips = match block.get_field("Points") {
        Some(NifValue::Array(strips)) if !strips.is_empty() => strips.as_slice(),
        _ => array(block.get_field("Strips")),
    };
    if strips.is_empty() {
        return OperationResult::fail(format!("Block {block_id} has no strip data"));
    }
    let mut triangles = Vec::new();
    for strip in strips {
        let NifValue::Array(strip) = strip else { continue };
        if strip.len() < 3 {
            continue;
        }
        for i in 0..strip.len() - 2 {
            let (v0, v1, v2) = (strip[i].as_i64(), strip[i + 1].as_i64(), strip[i + 2].as_i64());
            if v0 == v1 || v1 == v2 || v0 == v2 {
                continue;
            }
            triangles.push(if i % 2 == 0 {
                triangle_value([v0, v1, v2])
            } else {
                triangle_value([v0, v2, v1])
            });
        }
    }
    let count = triangles.len();
    let block = &mut nif.blocks[block_id];
    block.set_field("Triangles", NifValue::Array(triangles));
    block.set_field("Num Triangles", NifValue::UInt(count as u64));
    OperationResult::ok(
        format!("Triangulated {count} triangle(s) from strips"),
        vec![block_id],
    )
}

/// Greedy single-pass strippifier following shared edges.
pub fn strippify(nif: &mut NifFile, block_id: usize) -> OperationResult {
    let Some(block) = nif.get_block(block_id) else {
        return OperationResult::fail(format!("Block {block_id} not found"));
    };
    let triangles = array(block.get_field("Triangles"));
    if triangles.is_empty() {
        return OperationResult::fail(format!("Block {block_id} has no triangle data"));
    }
    let tri_verts: Vec<[i64; 3]> = triangles.iter().map(|t| triangle(t).unwrap_or([0; 3])).collect();
    let mut edge_adj: HashMap<(i64, i64), Vec<(usize, i64)>> = HashMap::new();
    for (ti, &[v0, v1, v2]) in tri_verts.iter().enumerate() {
        for (a, b, opposite) in [(v0, v1, v2), (v1, v2, v0), (v0, v2, v1)] {
            edge_adj
                .entry((a.min(b), a.max(b)))
                .or_default()
                .push((ti, opposite));
        }
    }
    let mut used = vec![false; tri_verts.len()];
    let mut strips: Vec<Vec<i64>> = Vec::new();
    for start in 0..tri_verts.len() {
        if used[start] {
            continue;
        }
        used[start] = true;
        let [v0, v1, v2] = tri_verts[start];
        let mut strip = vec![v0, v1, v2];
        let mut last_edge = (v1, v2);
        loop {
            let key = (last_edge.0.min(last_edge.1), last_edge.0.max(last_edge.1));
            let mut found = false;
            for &(adj, opposite) in edge_adj.get(&key).map(Vec::as_slice).unwrap_or(&[]) {
                if used[adj] {
                    continue;
                }
                used[adj] = true;
                strip.push(opposite);
                last_edge = (last_edge.1, opposite);
                found = true;
                break;
            }
            if !found {
                break;
            }
        }
        strips.push(strip);
    }
    let total: usize = strips.iter().map(Vec::len).sum();
    let count = strips.len();
    let value = NifValue::Array(
        strips
            .into_iter()
            .map(|s| NifValue::Array(s.into_iter().map(NifValue::Int).collect()))
            .collect(),
    );
    let block = &mut nif.blocks[block_id];
    block.set_field("Points", value.clone());
    block.set_field("Strips", value);
    block.set_field("Num Strips", NifValue::UInt(count as u64));
    OperationResult::ok(
        format!("Created {count} strip(s) with {total} total indices"),
        vec![block_id],
    )
}
