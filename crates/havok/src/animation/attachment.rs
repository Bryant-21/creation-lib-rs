/// `hkaBoneAttachment` semantics:
/// T_bone_from_attachment = inv(T_world_from_bone) * T_world_from_attachment
/// T_world_from_attachment = T_world_from_bone * T_bone_from_attachment
use crate::animation::pose::{QsTransform, quat_rotate};

#[derive(Debug, Clone)]
pub struct BoneAttachment {
    pub bone_name: String,
    /// E.g. a NIF node or particle emitter.
    pub attached_object_name: String,
    pub name: String,
    /// Stored as (translation, rotation xyzw, scale).
    pub bone_from_attachment: QsTransform,
}

/// `bone_world` is the driving bone's model-space transform (from `Pose::model_at`).
pub fn compose_world_transform(
    bone_world: &QsTransform,
    attachment: &BoneAttachment,
) -> QsTransform {
    QsTransform::compose(bone_world, &attachment.bone_from_attachment)
}

pub fn world_to_bone_relative(
    bone_world: &QsTransform,
    attachment_world: &QsTransform,
) -> QsTransform {
    // bone_from_attachment = inv(bone_world) * attachment_world, with
    //   inv_t = -q_conj(rot) * t / scale
    //   inv_r = q_conj(rot)
    //   inv_s = 1/scale
    let inv_rot = [
        -bone_world.rotation[0],
        -bone_world.rotation[1],
        -bone_world.rotation[2],
        bone_world.rotation[3],
    ];
    let neg_t = [
        -bone_world.translation[0],
        -bone_world.translation[1],
        -bone_world.translation[2],
    ];
    let inv_scale = [
        if bone_world.scale[0].abs() > 1e-10 {
            1.0 / bone_world.scale[0]
        } else {
            1.0
        },
        if bone_world.scale[1].abs() > 1e-10 {
            1.0 / bone_world.scale[1]
        } else {
            1.0
        },
        if bone_world.scale[2].abs() > 1e-10 {
            1.0 / bone_world.scale[2]
        } else {
            1.0
        },
    ];
    let neg_t_rot = quat_rotate(&inv_rot, &neg_t);
    let inv_t = [
        neg_t_rot[0] * inv_scale[0],
        neg_t_rot[1] * inv_scale[1],
        neg_t_rot[2] * inv_scale[2],
    ];
    let inv_bone = QsTransform {
        translation: inv_t,
        rotation: inv_rot,
        scale: inv_scale,
    };
    QsTransform::compose(&inv_bone, attachment_world)
}
