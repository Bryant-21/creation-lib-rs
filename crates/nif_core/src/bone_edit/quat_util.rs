//! Quaternions are `(x, y, z, w)`.

use super::{Mat3, Quat, Vec3};

pub const IDENTITY: Quat = [0.0, 0.0, 0.0, 1.0];

/// numpy `dot` on 3-vectors: fused multiply-add chain (what BLAS ddot does).
pub fn dot3(a: Vec3, b: Vec3) -> f64 {
    a[2].mul_add(b[2], a[1].mul_add(b[1], a[0] * b[0]))
}

pub fn norm3(a: Vec3) -> f64 {
    dot3(a, a).sqrt()
}

pub fn cross3(a: Vec3, b: Vec3) -> Vec3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

/// numpy `m @ v` (BLAS gemv accumulates column 1 first, then 0, then 2, with FMA).
pub fn mat_vec(m: &Mat3, v: Vec3) -> Vec3 {
    let row = |r: &[f64; 3]| r[2].mul_add(v[2], r[0].mul_add(v[0], r[1] * v[1]));
    [row(&m[0]), row(&m[1]), row(&m[2])]
}

/// numpy `a @ b` for 3x3 matrices (FMA chain over the shared index).
pub fn mat_mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut out = [[0.0; 3]; 3];
    for (r, row) in out.iter_mut().enumerate() {
        for (c, cell) in row.iter_mut().enumerate() {
            *cell = a[r][2].mul_add(b[2][c], a[r][1].mul_add(b[1][c], a[r][0] * b[0][c]));
        }
    }
    out
}

pub fn quat_multiply(q1: Quat, q2: Quat) -> Quat {
    let [x1, y1, z1, w1] = q1;
    let [x2, y2, z2, w2] = q2;
    [
        w1 * x2 + x1 * w2 + y1 * z2 - z1 * y2,
        w1 * y2 - x1 * z2 + y1 * w2 + z1 * x2,
        w1 * z2 + x1 * y2 - y1 * x2 + z1 * w2,
        w1 * w2 - x1 * x2 - y1 * y2 - z1 * z2,
    ]
}

/// Unit-length copy; identity for a zero-length input.
pub fn quat_normalize(q: Quat) -> Quat {
    let n = dot4(q, q).sqrt();
    if n < 1e-12 {
        return IDENTITY;
    }
    [q[0] / n, q[1] / n, q[2] / n, q[3] / n]
}

fn dot4(a: Quat, b: Quat) -> f64 {
    a[3].mul_add(b[3], a[2].mul_add(b[2], a[1].mul_add(b[1], a[0] * b[0])))
}

pub fn quat_conjugate(q: Quat) -> Quat {
    [-q[0], -q[1], -q[2], q[3]]
}

pub fn quat_to_matrix(q: Quat) -> Mat3 {
    let [x, y, z, w] = q;
    [
        [1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y - z * w), 2.0 * (x * z + y * w)],
        [2.0 * (x * y + z * w), 1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z - x * w)],
        [2.0 * (x * z - y * w), 2.0 * (y * z + x * w), 1.0 - 2.0 * (x * x + y * y)],
    ]
}

/// Inverse of `quat_to_matrix`, picking the most stable diagonal element.
pub fn mat_to_quat(m: &Mat3) -> Quat {
    let trace = m[0][0] + m[1][1] + m[2][2];
    if trace > 0.0 {
        let s = 0.5 / (trace + 1.0).sqrt();
        return [(m[2][1] - m[1][2]) * s, (m[0][2] - m[2][0]) * s, (m[1][0] - m[0][1]) * s, 0.25 / s];
    }
    if m[0][0] > m[1][1] && m[0][0] > m[2][2] {
        let s = 2.0 * (1.0 + m[0][0] - m[1][1] - m[2][2]).sqrt();
        return [0.25 * s, (m[0][1] + m[1][0]) / s, (m[0][2] + m[2][0]) / s, (m[2][1] - m[1][2]) / s];
    }
    if m[1][1] > m[2][2] {
        let s = 2.0 * (1.0 + m[1][1] - m[0][0] - m[2][2]).sqrt();
        return [(m[0][1] + m[1][0]) / s, 0.25 * s, (m[1][2] + m[2][1]) / s, (m[0][2] - m[2][0]) / s];
    }
    let s = 2.0 * (1.0 + m[2][2] - m[0][0] - m[1][1]).sqrt();
    [(m[0][2] + m[2][0]) / s, (m[1][2] + m[2][1]) / s, 0.25 * s, (m[1][0] - m[0][1]) / s]
}

pub fn quat_from_axis_angle(axis: Vec3, angle_rad: f64) -> Quat {
    let n = norm3(axis);
    if n < 1e-12 {
        return IDENTITY;
    }
    let a = [axis[0] / n, axis[1] / n, axis[2] / n];
    let (s, c) = ((angle_rad * 0.5).sin(), (angle_rad * 0.5).cos());
    [a[0] * s, a[1] * s, a[2] * s, c]
}

pub fn quat_from_to(v_from: Vec3, v_to: Vec3) -> Quat {
    let nf = norm3(v_from).max(1e-12);
    let nt = norm3(v_to).max(1e-12);
    let a = [v_from[0] / nf, v_from[1] / nf, v_from[2] / nf];
    let b = [v_to[0] / nt, v_to[1] / nt, v_to[2] / nt];
    let d = dot3(a, b);
    if d > 0.999999 {
        return IDENTITY;
    }
    if d < -0.999999 {
        let ortho = if a[0].abs() < 0.9 { [1.0, 0.0, 0.0] } else { [0.0, 1.0, 0.0] };
        let axis = cross3(a, ortho);
        let n = norm3(axis).max(1e-12);
        return [axis[0] / n, axis[1] / n, axis[2] / n, 0.0];
    }
    let axis = cross3(a, b);
    let s = ((1.0 + d) * 2.0).sqrt();
    let inv_s = 1.0 / s;
    quat_normalize([axis[0] * inv_s, axis[1] * inv_s, axis[2] * inv_s, s * 0.5])
}
