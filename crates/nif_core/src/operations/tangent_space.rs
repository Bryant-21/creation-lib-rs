use super::access::{array, field, field_num, triangle, vec3_lenient, vec3_value};
use super::OperationResult;
use crate::model::{NifFile, NifValue};

fn norm3(v: [f64; 3]) -> f64 {
    ((v[0] * v[0] + v[1] * v[1]) + v[2] * v[2]).sqrt()
}

fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    (a[0] * b[0] + a[1] * b[1]) + a[2] * b[2]
}

fn safe_length(v: [f64; 3]) -> f64 {
    let length = norm3(v);
    if length < 1e-8 { 1.0 } else { length }
}

/// Area-weighted per-vertex tangent frame with Gram-Schmidt orthogonalisation.
pub fn generate_tangent_space(nif: &mut NifFile, block_id: usize) -> OperationResult {
    let Some(block) = nif.get_block(block_id) else {
        return OperationResult::fail(format!("Block {block_id} not found"));
    };
    let vertex_data = array(block.get_field("Vertex Data"));
    let triangles = array(block.get_field("Triangles"));
    if vertex_data.is_empty() || triangles.is_empty() {
        return OperationResult::fail("Block has no vertex/triangle data");
    }
    let n_verts = vertex_data.len();
    let mut positions = Vec::with_capacity(n_verts);
    let mut normals = Vec::with_capacity(n_verts);
    let mut uvs = Vec::with_capacity(n_verts);
    for vd in vertex_data {
        positions.push(vec3_lenient(field(vd, "Vertex")));
        let n = vec3_lenient(field(vd, "Normal"));
        let length = safe_length(n);
        normals.push([n[0] / length, n[1] / length, n[2] / length]);
        let uv = field(vd, "UV");
        uvs.push([
            uv.and_then(|uv| field_num(uv, "u")).unwrap_or(0.0),
            uv.and_then(|uv| field_num(uv, "v")).unwrap_or(0.0),
        ]);
    }
    let tris: Vec<[usize; 3]> = triangles
        .iter()
        .map(|t| {
            let t = triangle(t).unwrap_or([0; 3]);
            [t[0] as usize, t[1] as usize, t[2] as usize]
        })
        .collect();
    if tris.iter().flatten().any(|&i| i >= n_verts) {
        return OperationResult::fail(format!("Block {block_id} has out-of-range triangle indices"));
    }

    let mut face_t = Vec::with_capacity(tris.len());
    let mut face_b = Vec::with_capacity(tris.len());
    for t in &tris {
        let (p0, p1, p2) = (positions[t[0]], positions[t[1]], positions[t[2]]);
        let (uv0, uv1, uv2) = (uvs[t[0]], uvs[t[1]], uvs[t[2]]);
        let edge1 = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
        let edge2 = [p2[0] - p0[0], p2[1] - p0[1], p2[2] - p0[2]];
        let duv1 = [uv1[0] - uv0[0], uv1[1] - uv0[1]];
        let duv2 = [uv2[0] - uv0[0], uv2[1] - uv0[1]];
        let mut det = duv1[0] * duv2[1] - duv1[1] * duv2[0];
        if det.abs() < 1e-12 {
            det = 1.0;
        }
        let inv_det = 1.0 / det;
        let mut ft = [0.0; 3];
        let mut fb = [0.0; 3];
        for axis in 0..3 {
            ft[axis] = inv_det * (duv2[1] * edge1[axis] - duv1[1] * edge2[axis]);
            fb[axis] = inv_det * (-duv2[0] * edge1[axis] + duv1[0] * edge2[axis]);
        }
        face_t.push(ft);
        face_b.push(fb);
    }
    let mut tangents = vec![[0.0f64; 3]; n_verts];
    let mut bitangents = vec![[0.0f64; 3]; n_verts];
    for col in 0..3 {
        for (i, t) in tris.iter().enumerate() {
            for axis in 0..3 {
                tangents[t[col]][axis] += face_t[i][axis];
                bitangents[t[col]][axis] += face_b[i][axis];
            }
        }
    }

    let mut written = Vec::with_capacity(n_verts);
    for i in 0..n_verts {
        let n = normals[i];
        let dot_nt = dot3(n, tangents[i]);
        let mut t = [
            tangents[i][0] - n[0] * dot_nt,
            tangents[i][1] - n[1] * dot_nt,
            tangents[i][2] - n[2] * dot_nt,
        ];
        let t_len = safe_length(t);
        t = [t[0] / t_len, t[1] / t_len, t[2] / t_len];

        let cross = [
            n[1] * t[2] - n[2] * t[1],
            n[2] * t[0] - n[0] * t[2],
            n[0] * t[1] - n[1] * t[0],
        ];
        let d = dot3(cross, bitangents[i]);
        let sign = if d < 0.0 { -1.0 } else { 1.0 };
        let mut b = [cross[0] * sign, cross[1] * sign, cross[2] * sign];
        let b_len = safe_length(b);
        b = [b[0] / b_len, b[1] / b_len, b[2] / b_len];
        written.push((t, b));
    }

    if let Some(NifValue::Array(vertex_data)) = nif.blocks[block_id].get_field_mut("Vertex Data") {
        for (vd, (t, b)) in vertex_data.iter_mut().zip(written) {
            if let NifValue::Struct(fields) = vd {
                fields.insert("Tangent".into(), vec3_value(t));
                fields.insert("Bitangent X".into(), NifValue::Float(b[0]));
                fields.insert("Bitangent Y".into(), NifValue::Float(b[1]));
                fields.insert("Bitangent Z".into(), NifValue::Float(b[2]));
            }
        }
    }
    OperationResult::ok(
        format!("Generated tangent space for block {block_id}"),
        vec![block_id],
    )
}
