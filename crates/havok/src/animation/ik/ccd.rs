/// Cyclic Coordinate Descent (CCD) N-bone IK solver; parameters follow `hkaCcdIkSolver` semantics.
use crate::animation::pose::{
    quat_from_axis_angle, quat_mul, quat_normalize, quat_rotate, vec3_cross, vec3_dot, vec3_len,
    vec3_normalize, vec3_sub,
};

#[derive(Debug, Clone)]
pub struct CcdParams {
    pub max_iterations: u32,
    /// Stop when the end effector is within this distance of the target.
    pub tolerance: f32,
    /// Rotation gain per step in [0, 1]. 1.0 = full rotation each step.
    pub gain: f32,
}

impl Default for CcdParams {
    fn default() -> Self {
        CcdParams {
            max_iterations: 16,
            tolerance: 1e-3,
            gain: 1.0,
        }
    }
}

/// Solve N-bone IK via CCD. Joints run 0 (root) .. N-1 (end effector); all
/// inputs and the returned rotations (xyzw) are world-space.
pub fn solve_ccd(
    joint_positions: &[[f32; 3]],
    joint_rotations: &[[f32; 4]],
    target: &[f32; 3],
    params: &CcdParams,
) -> Vec<[f32; 4]> {
    let n = joint_positions.len();
    assert_eq!(joint_rotations.len(), n);
    assert!(n >= 2, "CCD requires at least 2 joints");

    let mut rotations: Vec<[f32; 4]> = joint_rotations.to_vec();
    let mut positions: Vec<[f32; 3]> = joint_positions.to_vec();
    let end_idx = n - 1;

    for _iter in 0..params.max_iterations {
        let end_pos = positions[end_idx];
        if vec3_len(&vec3_sub(&end_pos, target)) < params.tolerance {
            break;
        }

        for i in (0..end_idx).rev() {
            let joint_pos = positions[i];
            let to_end = vec3_normalize(&vec3_sub(&positions[end_idx], &joint_pos));
            let to_target = vec3_normalize(&vec3_sub(target, &joint_pos));

            let dot = vec3_dot(&to_end, &to_target).clamp(-1.0, 1.0);
            if dot > 0.9999 {
                continue;
            }

            let axis = vec3_normalize(&vec3_cross(&to_end, &to_target));
            let angle = dot.acos() * params.gain;
            let delta = quat_from_axis_angle(&axis, angle);

            rotations[i] = quat_normalize(&quat_mul(&delta, &rotations[i]));

            // Re-rotate every descendant's position around joint i.
            for j in (i + 1)..n {
                let rel = vec3_sub(&positions[j], &joint_pos);
                let rotated = quat_rotate(&delta, &rel);
                positions[j] = [
                    joint_pos[0] + rotated[0],
                    joint_pos[1] + rotated[1],
                    joint_pos[2] + rotated[2],
                ];
            }
        }
    }

    rotations
}
