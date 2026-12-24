//! Column-vector 4x4 transforms with FBX Euler conventions.

pub type Mat4 = [[f64; 4]; 4];

pub const IDENTITY: Mat4 = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];

pub fn mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [[0.0; 4]; 4];
    for (r, row) in out.iter_mut().enumerate() {
        for (c, cell) in row.iter_mut().enumerate() {
            *cell = (0..4).map(|k| a[r][k] * b[k][c]).sum();
        }
    }
    out
}

fn axis_rotation(axis: usize, degrees: f64) -> Mat4 {
    let (s, c) = degrees.to_radians().sin_cos();
    let mut m = IDENTITY;
    let (i, j) = match axis {
        0 => (1, 2),
        1 => (2, 0),
        _ => (0, 1),
    };
    m[i][i] = c;
    m[i][j] = -s;
    m[j][i] = s;
    m[j][j] = c;
    m
}

/// FBX `RotationOrder` enum 0..5 (XYZ, XZY, YZX, YXZ, ZXY, ZYX): the first axis is applied first.
const ORDERS: [[usize; 3]; 6] = [[0, 1, 2], [0, 2, 1], [1, 2, 0], [1, 0, 2], [2, 0, 1], [2, 1, 0]];

pub fn euler_matrix(degrees: [f64; 3], order: i32) -> Mat4 {
    let axes = ORDERS[usize::try_from(order).ok().filter(|o| *o < 6).unwrap_or(0)];
    axes.iter().fold(IDENTITY, |acc, &axis| mul(&axis_rotation(axis, degrees[axis]), &acc))
}

pub fn transpose3(m: &Mat4) -> Mat4 {
    let mut out = IDENTITY;
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = m[c][r];
        }
    }
    out
}

pub struct Trs {
    pub translation: [f64; 3],
    pub rotation: [f64; 3],
    pub pre_rotation: [f64; 3],
    pub post_rotation: [f64; 3],
    pub rotation_order: i32,
    pub scaling: [f64; 3],
}

impl Default for Trs {
    fn default() -> Self {
        Self {
            translation: [0.0; 3],
            rotation: [0.0; 3],
            pre_rotation: [0.0; 3],
            post_rotation: [0.0; 3],
            rotation_order: 0,
            scaling: [1.0; 3],
        }
    }
}

impl Trs {
    /// `T * Rpre * R * Rpost^-1 * S` (rotation and scaling pivots are not modelled).
    pub fn local_matrix(&self) -> Mat4 {
        let post_inv = transpose3(&euler_matrix(self.post_rotation, 0));
        let r = mul(&mul(&euler_matrix(self.pre_rotation, 0), &euler_matrix(self.rotation, self.rotation_order)), &post_inv);
        let mut m = r;
        for (c, s) in self.scaling.iter().enumerate() {
            for row in m.iter_mut().take(3) {
                row[c] *= s;
            }
        }
        for (r, t) in self.translation.iter().enumerate() {
            m[r][3] = *t;
        }
        m
    }
}

/// NIF (x,y,z) -> FBX (y,z,x) axis swizzle, then XYZ Euler degrees.
pub fn rotation_matrix_to_euler(m: &[[f64; 3]; 3]) -> [f64; 3] {
    let sm = [
        [m[1][1], m[1][2], m[1][0]],
        [m[2][1], m[2][2], m[2][0]],
        [m[0][1], m[0][2], m[0][0]],
    ];
    let sy = (sm[0][0].powi(2) + sm[1][0].powi(2)).sqrt();
    let (rx, ry, rz) = if sy >= 1e-6 {
        (sm[2][1].atan2(sm[2][2]), (-sm[2][0]).atan2(sy), sm[1][0].atan2(sm[0][0]))
    } else {
        ((-sm[1][2]).atan2(sm[1][1]), (-sm[2][0]).atan2(sy), 0.0)
    };
    [rx.to_degrees(), ry.to_degrees(), rz.to_degrees()]
}
