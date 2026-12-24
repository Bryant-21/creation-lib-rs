//! Matrix and packing helpers for the skin, bone-deform and skeleton objects the bake writes.
//! Matrices are row-major `m[row][col]`; Havok stores them column-major, see `to_havok`.

pub type Mat4 = [[f64; 4]; 4];

pub const IDENTITY: Mat4 = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

pub fn from_havok(cols: &[f32; 16]) -> Mat4 {
    let mut m = [[0.0; 4]; 4];
    for (c, col) in cols.chunks(4).enumerate() {
        for (r, v) in col.iter().enumerate() {
            m[r][c] = f64::from(*v);
        }
    }
    m
}

pub fn to_havok(m: &Mat4) -> Vec<f32> {
    (0..4)
        .flat_map(|c| (0..4).map(move |r| m[r][c] as f32))
        .collect()
}

pub fn mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [[0.0; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = (0..4).map(|k| a[r][k] * b[k][c]).sum();
        }
    }
    out
}

pub fn transform_point(m: &Mat4, p: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|r| m[r][0] * p[0] + m[r][1] * p[1] + m[r][2] * p[2] + m[r][3])
}

pub fn transform_vector(m: &Mat4, v: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|r| m[r][0] * v[0] + m[r][1] * v[1] + m[r][2] * v[2])
}

/// Inverse of an affine matrix with any invertible 3x3 part; `None` when it is singular.
pub fn invert_affine(m: &Mat4) -> Option<Mat4> {
    let a = |r: usize, c: usize| m[r][c];
    let cof = [
        [
            a(1, 1) * a(2, 2) - a(1, 2) * a(2, 1),
            a(0, 2) * a(2, 1) - a(0, 1) * a(2, 2),
            a(0, 1) * a(1, 2) - a(0, 2) * a(1, 1),
        ],
        [
            a(1, 2) * a(2, 0) - a(1, 0) * a(2, 2),
            a(0, 0) * a(2, 2) - a(0, 2) * a(2, 0),
            a(0, 2) * a(1, 0) - a(0, 0) * a(1, 2),
        ],
        [
            a(1, 0) * a(2, 1) - a(1, 1) * a(2, 0),
            a(0, 1) * a(2, 0) - a(0, 0) * a(2, 1),
            a(0, 0) * a(1, 1) - a(0, 1) * a(1, 0),
        ],
    ];
    let det = a(0, 0) * cof[0][0] + a(0, 1) * cof[1][0] + a(0, 2) * cof[2][0];
    if det.abs() < 1e-12 {
        return None;
    }
    let mut out = IDENTITY;
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = cof[r][c] / det;
        }
        out[r][3] = -(0..3).map(|k| out[r][k] * m[k][3]).sum::<f64>();
    }
    Some(out)
}

/// `hclSimpleMeshBoneDeformOperator::_calculateTriangleTransform`:
/// origin at the centroid, columns a-c, b-c and their (unnormalized) cross product.
pub fn triangle_frame(a: [f64; 3], b: [f64; 3], c: [f64; 3]) -> Mat4 {
    let centroid: [f64; 3] = std::array::from_fn(|i| (a[i] + b[i] + c[i]) / 3.0);
    let u: [f64; 3] = std::array::from_fn(|i| a[i] - centroid[i]);
    let v: [f64; 3] = std::array::from_fn(|i| b[i] - centroid[i]);
    let n = [
        u[1] * v[2] - u[2] * v[1],
        u[2] * v[0] - u[0] * v[2],
        u[0] * v[1] - u[1] * v[0],
    ];
    let mut m = IDENTITY;
    for r in 0..3 {
        m[r][0] = u[r];
        m[r][1] = v[r];
        m[r][2] = n[r];
        m[r][3] = centroid[r];
    }
    m
}

/// `hkQsTransform` as 12 floats: translation, rotation quaternion (x, y, z, w), scale. The translation
/// and scale w lanes are unused (vanilla skeletons hold 0 or 1 there).
pub fn qs_transform(m: &Mat4) -> [f32; 12] {
    let col = |c: usize| [m[0][c], m[1][c], m[2][c]];
    let len = |v: [f64; 3]| (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    let scale = [len(col(0)), len(col(1)), len(col(2))];
    let r = |row: usize, c: usize| m[row][c] / scale[c].max(1e-12);
    let trace = r(0, 0) + r(1, 1) + r(2, 2);
    let q = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        [
            (r(2, 1) - r(1, 2)) / s,
            (r(0, 2) - r(2, 0)) / s,
            (r(1, 0) - r(0, 1)) / s,
            0.25 * s,
        ]
    } else if r(0, 0) > r(1, 1) && r(0, 0) > r(2, 2) {
        let s = (1.0 + r(0, 0) - r(1, 1) - r(2, 2)).sqrt() * 2.0;
        [
            0.25 * s,
            (r(0, 1) + r(1, 0)) / s,
            (r(0, 2) + r(2, 0)) / s,
            (r(2, 1) - r(1, 2)) / s,
        ]
    } else if r(1, 1) > r(2, 2) {
        let s = (1.0 + r(1, 1) - r(0, 0) - r(2, 2)).sqrt() * 2.0;
        [
            (r(0, 1) + r(1, 0)) / s,
            0.25 * s,
            (r(1, 2) + r(2, 1)) / s,
            (r(0, 2) - r(2, 0)) / s,
        ]
    } else {
        let s = (1.0 + r(2, 2) - r(0, 0) - r(1, 1)).sqrt() * 2.0;
        [
            (r(0, 2) + r(2, 0)) / s,
            (r(1, 2) + r(2, 1)) / s,
            0.25 * s,
            (r(1, 0) - r(0, 1)) / s,
        ]
    };
    let qn = (q.iter().map(|v| v * v).sum::<f64>()).sqrt().max(1e-12);
    [
        m[0][3] as f32,
        m[1][3] as f32,
        m[2][3] as f32,
        0.0,
        (q[0] / qn) as f32,
        (q[1] / qn) as f32,
        (q[2] / qn) as f32,
        (q[3] / qn) as f32,
        scale[0] as f32,
        scale[1] as f32,
        scale[2] as f32,
        1.0,
    ]
}

/// Matrix of an `hkQsTransform` (12 floats as stored in a skeleton's `referencePose`).
pub fn qs_matrix(q: &[f32]) -> Mat4 {
    let (x, y, z, w) = (f64::from(q[4]), f64::from(q[5]), f64::from(q[6]), f64::from(q[7]));
    let s = [f64::from(q[8]), f64::from(q[9]), f64::from(q[10])];
    [
        [(1.0 - 2.0 * (y * y + z * z)) * s[0], 2.0 * (x * y - z * w) * s[1], 2.0 * (x * z + y * w) * s[2], f64::from(q[0])],
        [2.0 * (x * y + z * w) * s[0], (1.0 - 2.0 * (x * x + z * z)) * s[1], 2.0 * (y * z - x * w) * s[2], f64::from(q[1])],
        [2.0 * (x * z - y * w) * s[0], 2.0 * (y * z + x * w) * s[1], (1.0 - 2.0 * (x * x + y * y)) * s[2], f64::from(q[2])],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

/// FO4 packed vector: three i16 sharing one power-of-two step, the fourth i16 holding the upper half
/// of the f32 `step / 65536` (what `nif_core::sf_cloth` unpacks).
pub fn pack_vector(v: [f64; 3]) -> [i16; 4] {
    let max = v.iter().fold(0.0f64, |a, x| a.max(x.abs()));
    if max == 0.0 {
        return [0; 4];
    }
    let step = 2f64.powi((max / 32767.0).log2().ceil() as i32);
    let exponent = ((step / 65536.0) as f32).to_bits() >> 16;
    let q = |x: f64| (x / step).round().clamp(-32767.0, 32767.0) as i16;
    [q(v[0]), q(v[1]), q(v[2]), exponent as u16 as i16]
}

pub fn unpack_vector(p: [i16; 4]) -> [f64; 3] {
    let step = f64::from(f32::from_bits(u32::from(p[3] as u16) << 16)) * 65536.0;
    [p[0] as f64 * step, p[1] as f64 * step, p[2] as f64 * step]
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::unpack_vector as unpack;

    #[test]
    fn packed_vectors_match_vanilla_exponents_and_round_trip() {
        // Vanilla cape: unit normals use exponent 12288, positions near 40 units use 13056.
        assert_eq!(pack_vector([-0.054, 0.998, -0.039])[3], 12288);
        assert_eq!(pack_vector([7.19, 10.72, 40.24])[3], 13056);
        for v in [[0.3, -0.2, 0.9], [40.2, -3.1, 70.5], [1e-3, 0.0, -2e-3]] {
            let back = unpack(pack_vector(v));
            let max = v.iter().fold(0.0f64, |a, x| a.max(x.abs()));
            assert!(
                (0..3).all(|i| (back[i] - v[i]).abs() <= max / 32767.0),
                "{v:?} -> {back:?}"
            );
        }
        assert_eq!(pack_vector([0.0; 3]), [0; 4]);
    }

}
