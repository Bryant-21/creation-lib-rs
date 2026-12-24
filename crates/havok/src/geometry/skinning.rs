/// Linear-blend skinning. Only positions are deformed.

/// Column-major: `[col0, col1, col2, col3]`.
pub type Mat4 = [[f32; 4]; 4];

/// (bone_index, weight). A vertex's weights must sum to 1.0 for correct LBS.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SkinWeight {
    pub bone: u16,
    pub weight: f32,
}

/// `bind_pose_inv` is one inverse-bind-pose matrix per bone, `bone_pose` one world-space pose matrix per bone,
/// `weights` one list per vertex. Vertices with an empty list keep their bind-space position.
pub fn apply_lbs(
    vertices: &[[f32; 3]],
    bind_pose_inv: &[Mat4],
    bone_pose: &[Mat4],
    weights: &[Vec<SkinWeight>],
) -> Vec<[f32; 3]> {
    assert_eq!(
        vertices.len(),
        weights.len(),
        "weights length must equal vertex count"
    );

    vertices
        .iter()
        .zip(weights.iter())
        .map(|(&v, ws)| {
            if ws.is_empty() {
                return v;
            }
            let mut out = [0.0f32; 3];
            for sw in ws {
                let bi = sw.bone as usize;
                if bi >= bind_pose_inv.len() || bi >= bone_pose.len() {
                    continue;
                }
                let sm = mat4_mul(bone_pose[bi], bind_pose_inv[bi]);
                let tv = transform_point(sm, v);
                out[0] += tv[0] * sw.weight;
                out[1] += tv[1] * sw.weight;
                out[2] += tv[2] * sw.weight;
            }
            out
        })
        .collect()
}

/// Normalizes a vertex's weights to sum to 1.0 and removes zero entries. If all are zero the list is left
/// empty, so `apply_lbs` treats the vertex as unskinned.
pub fn normalize_weights(weights: &mut Vec<SkinWeight>) {
    weights.retain(|sw| sw.weight > 0.0);
    let total: f32 = weights.iter().map(|sw| sw.weight).sum();
    if total > 1e-10 {
        for sw in weights.iter_mut() {
            sw.weight /= total;
        }
    }
}

pub fn mat4_identity() -> Mat4 {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

pub fn mat4_mul(a: Mat4, b: Mat4) -> Mat4 {
    let mut out = [[0.0f32; 4]; 4];
    for col in 0..4 {
        for row in 0..4 {
            let mut sum = 0.0f32;
            for k in 0..4 {
                sum += a[k][row] * b[col][k];
            }
            out[col][row] = sum;
        }
    }
    out
}

/// Includes the w-divide.
pub fn transform_point(m: Mat4, p: [f32; 3]) -> [f32; 3] {
    let x = m[0][0] * p[0] + m[1][0] * p[1] + m[2][0] * p[2] + m[3][0];
    let y = m[0][1] * p[0] + m[1][1] * p[1] + m[2][1] * p[2] + m[3][1];
    let z = m[0][2] * p[0] + m[1][2] * p[1] + m[2][2] * p[2] + m[3][2];
    let w = m[0][3] * p[0] + m[1][3] * p[1] + m[2][3] * p[2] + m[3][3];
    if w.abs() > 1e-10 {
        [x / w, y / w, z / w]
    } else {
        [x, y, z]
    }
}

/// Inverse by cofactor expansion. Valid only for affine (non-shearing, non-projective) transforms;
/// `None` if singular (det ~ 0).
pub fn mat4_inverse_affine(m: Mat4) -> Option<Mat4> {
    let (r, t) = mat4_decompose_affine(m);
    let det = r[0][0] * (r[1][1] * r[2][2] - r[1][2] * r[2][1])
        - r[0][1] * (r[1][0] * r[2][2] - r[1][2] * r[2][0])
        + r[0][2] * (r[1][0] * r[2][1] - r[1][1] * r[2][0]);
    if det.abs() < 1e-10 {
        return None;
    }
    let inv_det = 1.0 / det;
    let ri = [
        [
            (r[1][1] * r[2][2] - r[1][2] * r[2][1]) * inv_det,
            -(r[0][1] * r[2][2] - r[0][2] * r[2][1]) * inv_det,
            (r[0][1] * r[1][2] - r[0][2] * r[1][1]) * inv_det,
        ],
        [
            -(r[1][0] * r[2][2] - r[1][2] * r[2][0]) * inv_det,
            (r[0][0] * r[2][2] - r[0][2] * r[2][0]) * inv_det,
            -(r[0][0] * r[1][2] - r[0][2] * r[1][0]) * inv_det,
        ],
        [
            (r[1][0] * r[2][1] - r[1][1] * r[2][0]) * inv_det,
            -(r[0][0] * r[2][1] - r[0][1] * r[2][0]) * inv_det,
            (r[0][0] * r[1][1] - r[0][1] * r[1][0]) * inv_det,
        ],
    ];
    let ti = [
        -(ri[0][0] * t[0] + ri[1][0] * t[1] + ri[2][0] * t[2]),
        -(ri[0][1] * t[0] + ri[1][1] * t[1] + ri[2][1] * t[2]),
        -(ri[0][2] * t[0] + ri[1][2] * t[1] + ri[2][2] * t[2]),
    ];
    Some([
        [ri[0][0], ri[0][1], ri[0][2], 0.0],
        [ri[1][0], ri[1][1], ri[1][2], 0.0],
        [ri[2][0], ri[2][1], ri[2][2], 0.0],
        [ti[0], ti[1], ti[2], 1.0],
    ])
}

fn mat4_decompose_affine(m: Mat4) -> ([[f32; 3]; 3], [f32; 3]) {
    let r = [
        [m[0][0], m[1][0], m[2][0]],
        [m[0][1], m[1][1], m[2][1]],
        [m[0][2], m[1][2], m[2][2]],
    ];
    let t = [m[3][0], m[3][1], m[3][2]];
    (r, t)
}
