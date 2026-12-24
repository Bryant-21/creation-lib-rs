//! Analytic two-bone IK with a pole vector (world-space inputs, `(x, y, z, w)` quaternions).

use super::quat_util::{
    IDENTITY, cross3, dot3, mat_vec, norm3, quat_conjugate, quat_from_to, quat_multiply, quat_normalize,
    quat_to_matrix,
};
use super::{Quat, Vec3};

const EPS: f64 = 1e-9;
const DEFAULT_BONE_AXIS: Vec3 = [1.0, 0.0, 0.0];

fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: Vec3, s: f64) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn unit_axis_or_default(axis: Option<Vec3>) -> Vec3 {
    match axis {
        None => DEFAULT_BONE_AXIS,
        Some(a) => {
            let n = norm3(a);
            if n > EPS { [a[0] / n, a[1] / n, a[2] / n] } else { DEFAULT_BONE_AXIS }
        }
    }
}

pub struct TwoBoneChain {
    pub root_world_pos: Vec3,
    pub mid_world_pos: Vec3,
    pub tip_world_pos: Vec3,
    pub root_to_mid_length: f64,
    pub mid_to_tip_length: f64,
    pub root_world_rot: Quat,
    pub mid_world_rot: Quat,
    /// Unit vector in each bone's local frame pointing at the next joint; `None` = +X.
    pub root_local_child_dir: Option<Vec3>,
    pub mid_local_child_dir: Option<Vec3>,
}

/// Returns `(new_root_world_quat, new_mid_local_quat)`; the mid quaternion is parent-local to the new root.
/// Bone lengths are preserved; an unreachable target extends the chain fully toward it.
pub fn solve_two_bone_ik(chain: &TwoBoneChain, target_world_pos: Vec3, pole_world_pos: Vec3) -> (Quat, Quat) {
    let root = chain.root_world_pos;
    let (l1, l2) = (chain.root_to_mid_length, chain.mid_to_tip_length);
    let max_reach = l1 + l2 - EPS;
    let root_axis = unit_axis_or_default(chain.root_local_child_dir);
    let mid_axis = unit_axis_or_default(chain.mid_local_child_dir);

    let d_vec = sub(target_world_pos, root);
    let d_len = norm3(d_vec);
    if d_len < EPS {
        return (chain.root_world_rot, chain.mid_world_rot);
    }
    let d_clamped = d_len.max(EPS).min(max_reach);
    let forward = [d_vec[0] / d_len, d_vec[1] / d_len, d_vec[2] / d_len];

    let cos_root = ((l1 * l1 + d_clamped * d_clamped - l2 * l2) / (2.0 * l1 * d_clamped)).clamp(-1.0, 1.0);
    let theta_root = cos_root.acos();

    let mut pole_dir = sub(pole_world_pos, root);
    let mut pole_len = norm3(pole_dir);
    if pole_len < EPS {
        let cur_mid_dir = sub(chain.mid_world_pos, root);
        let proj = dot3(cur_mid_dir, forward);
        pole_dir = sub(cur_mid_dir, scale(forward, proj));
        pole_len = norm3(pole_dir);
    }
    if pole_len < EPS {
        pole_dir = [0.0, 0.0, 1.0];
    } else {
        pole_dir = [pole_dir[0] / pole_len, pole_dir[1] / pole_len, pole_dir[2] / pole_len];
    }

    let mut right = cross3(pole_dir, forward);
    let mut right_len = norm3(right);
    if right_len < EPS {
        let ortho = if forward[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0] };
        right = cross3(ortho, forward);
        right_len = norm3(right);
    }
    let right = [right[0] / right_len, right[1] / right_len, right[2] / right_len];
    let up = cross3(forward, right);

    let (f_scale, u_scale) = (l1 * theta_root.cos(), l1 * theta_root.sin());
    let new_mid_world = [
        root[0] + forward[0] * f_scale + up[0] * u_scale,
        root[1] + forward[1] * f_scale + up[1] * u_scale,
        root[2] + forward[2] * f_scale + up[2] * u_scale,
    ];

    let old_root_axis_world = mat_vec(&quat_to_matrix(chain.root_world_rot), root_axis);
    let m = sub(new_mid_world, root);
    let new_root_axis_world = [m[0] / l1, m[1] / l1, m[2] / l1];
    let swing_root = quat_from_to(old_root_axis_world, new_root_axis_world);
    let new_root_world_rot = quat_normalize(quat_multiply(swing_root, chain.root_world_rot));

    let tip_dir = sub(target_world_pos, new_mid_world);
    let tip_len = norm3(tip_dir);
    if tip_len < EPS {
        return (new_root_world_rot, IDENTITY);
    }
    let tip_dir = [tip_dir[0] / tip_len, tip_dir[1] / tip_len, tip_dir[2] / tip_len];
    let new_root_inv = quat_conjugate(new_root_world_rot);
    let tip_dir_local = mat_vec(&quat_to_matrix(new_root_inv), tip_dir);
    let new_mid_local_rot = quat_normalize(quat_from_to(mid_axis, tip_dir_local));
    (new_root_world_rot, new_mid_local_rot)
}

/// The parent-local `q_local` such that the bone's new local rotation is `q_local * old_local`.
pub fn world_rot_delta_to_local(world_rot_new: Quat, world_rot_old: Quat, parent_world_rot: Quat) -> Quat {
    let world_delta = quat_normalize(quat_multiply(world_rot_new, quat_conjugate(world_rot_old)));
    let parent_inv = quat_conjugate(parent_world_rot);
    quat_normalize(quat_multiply(quat_multiply(parent_inv, world_delta), parent_world_rot))
}
