/// Diffs two poses of the same skeleton: per-bone position and rotation deltas plus max and mean summaries.
use crate::animation::pose::{Pose, vec3_len, vec3_sub};

#[derive(Debug, Clone)]
pub struct BoneDiff {
    pub bone_name: String,
    pub position_delta: f32,
    /// Radians, in [0, π].
    pub rotation_angle: f32,
}

#[derive(Debug, Clone)]
pub struct PoseDiffSummary {
    pub per_bone: Vec<BoneDiff>,
    pub max_position_delta: f32,
    pub mean_position_delta: f32,
    pub max_rotation_angle: f32,
    pub mean_rotation_angle: f32,
}

/// Both poses must have the same bone count.
pub fn pose_diff(a: &mut Pose, b: &mut Pose) -> PoseDiffSummary {
    let n = a.bone_count();
    assert_eq!(n, b.bone_count(), "pose bone count mismatch");

    let mut per_bone = Vec::with_capacity(n);

    for i in 0..n {
        let ma = a.model_at(i);
        let mb = b.model_at(i);

        let pos_delta = vec3_len(&vec3_sub(&ma.translation, &mb.translation));
        let rot_angle = quat_angle_between(&ma.rotation, &mb.rotation);

        per_bone.push(BoneDiff {
            bone_name: a.skeleton().bone_names[i].clone(),
            position_delta: pos_delta,
            rotation_angle: rot_angle,
        });
    }

    let max_pos = per_bone
        .iter()
        .map(|b| b.position_delta)
        .fold(0.0f32, f32::max);
    let mean_pos = if n > 0 {
        per_bone.iter().map(|b| b.position_delta).sum::<f32>() / n as f32
    } else {
        0.0
    };
    let max_rot = per_bone
        .iter()
        .map(|b| b.rotation_angle)
        .fold(0.0f32, f32::max);
    let mean_rot = if n > 0 {
        per_bone.iter().map(|b| b.rotation_angle).sum::<f32>() / n as f32
    } else {
        0.0
    };

    PoseDiffSummary {
        per_bone,
        max_position_delta: max_pos,
        mean_position_delta: mean_pos,
        max_rotation_angle: max_rot,
        mean_rotation_angle: mean_rot,
    }
}

fn quat_angle_between(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    // dot(a, b) is the cosine of the half angle; clamped against rounding error.
    let dot = (a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3])
        .abs()
        .clamp(0.0, 1.0);
    2.0 * dot.acos()
}
