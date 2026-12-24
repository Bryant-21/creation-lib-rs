use super::two_bone::{TwoBoneParams, solve_two_bone};
/// Extends two-bone IK with a third (base) joint: joints 1-2-3 are placed with two-bone IK, then joint
/// 0 is adjusted to orient the chain toward the target. Useful for tail, spine and finger chains.
use crate::animation::pose::{
    quat_from_axis_angle, quat_mul, quat_normalize, vec3_cross, vec3_dot, vec3_len, vec3_normalize,
    vec3_sub,
};

#[derive(Debug, Clone)]
pub struct ThreeJointParams {
    pub joint0_ws: [f32; 3],
    pub joint1_ws: [f32; 3],
    pub joint2_ws: [f32; 3],
    pub joint3_ws: [f32; 3],
    pub target_ws: [f32; 3],
    pub pole_ws: [f32; 3],
    pub gain: f32,
}

#[derive(Debug, Clone)]
pub struct ThreeJointResult {
    pub joint0_new_rot_ws: [f32; 4],
    pub joint1_new_rot_ws: [f32; 4],
    pub joint2_new_rot_ws: [f32; 4],
}

/// Splits the chain at joint1: [1,2,3] is solved as a two-bone sub-chain against the target, then
/// joint0 rotates to bring joint1 to its new position.
pub fn solve_three_joint(
    rot0_ws: &[f32; 4],
    rot1_ws: &[f32; 4],
    rot2_ws: &[f32; 4],
    params: &ThreeJointParams,
) -> ThreeJointResult {
    // The inner chain [1,2,3] solves first, placing joint3 at the target.
    let inner = solve_two_bone(
        rot1_ws,
        rot2_ws,
        &TwoBoneParams {
            root_ws: params.joint1_ws,
            mid_ws: params.joint2_ws,
            end_ws: params.joint3_ws,
            target_ws: params.target_ws,
            pole_ws: params.pole_ws,
            gain: params.gain,
        },
    );

    // Rotate joint0 about cross(joint0 to joint1, joint0 to target) so its chain aims at the target.
    let dir_to_j1 = vec3_normalize(&vec3_sub(&params.joint1_ws, &params.joint0_ws));
    let dir_to_target = vec3_normalize(&vec3_sub(&params.target_ws, &params.joint0_ws));
    let axis = vec3_normalize(&vec3_cross(&dir_to_j1, &dir_to_target));
    let dot = vec3_dot(&dir_to_j1, &dir_to_target).clamp(-1.0, 1.0);
    let angle = dot.acos();

    let joint0_delta = if vec3_len(&axis) < 1e-6 || angle < 1e-6 {
        [0.0f32, 0.0, 0.0, 1.0]
    } else {
        quat_from_axis_angle(&axis, angle * params.gain)
    };
    let joint0_new_ws = quat_normalize(&quat_mul(&joint0_delta, rot0_ws));

    ThreeJointResult {
        joint0_new_rot_ws: joint0_new_ws,
        joint1_new_rot_ws: inner.root_new_rot_ws,
        joint2_new_rot_ws: inner.mid_new_rot_ws,
    }
}
