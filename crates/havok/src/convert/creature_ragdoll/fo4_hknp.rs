//! FO4 `skeleton.nif` ragdolls: the `bhkRagdollSystem` blob is an hk_2014 `hknpRagdollData`
//! (bodies, hkp constraint data, the ragdoll `hkaSkeleton` and its bone -> body map), read here
//! into a [`CreatureRagdollIr`] in game units.

use super::{
    BoneMappingIr, ConstraintIr, ConstraintKindIr, ConvexHullIr, CreatureRagdollError,
    CreatureRagdollIr, FO4_HAVOK_SCALE, LimitedHingeIr, MassPropertiesIr, QsTransformIr,
    RagdollLimitsIr, RagdollShapeIr, RigBoneIr, RigSkeletonIr, RigidBodyIr, normalized_quaternion,
    qs_from_matrix, rotate_vector, transform_source_shape, validate_creature_ragdoll_ir,
};
use crate::hkx::HkxFile;
use crate::hkx::model::{HkxMember, HkxObject};
use crate::hkx::types::HkxValue;

fn bad(reason: impl Into<String>) -> CreatureRagdollError {
    CreatureRagdollError::Fo4RagdollSource { reason: reason.into() }
}

fn get<'a>(members: &'a [HkxMember], name: &str) -> Result<&'a HkxValue, CreatureRagdollError> {
    members.iter().find(|m| m.name == name).map(|m| &m.value).ok_or_else(|| bad(format!("missing member {name}")))
}

fn fields<'a>(value: &'a HkxValue, what: &str) -> Result<&'a [HkxMember], CreatureRagdollError> {
    match value {
        HkxValue::Object(members) | HkxValue::TypedObject { members, .. } => Ok(members),
        other => Err(bad(format!("{what}: expected a struct, found {}", other.variant_name()))),
    }
}

fn array<'a>(members: &'a [HkxMember], name: &str) -> Result<&'a [HkxValue], CreatureRagdollError> {
    match get(members, name)? {
        HkxValue::Array(values) => Ok(values),
        other => Err(bad(format!("{name}: expected an array, found {}", other.variant_name()))),
    }
}

fn number(value: &HkxValue, what: &str) -> Result<f64, CreatureRagdollError> {
    Ok(match value {
        HkxValue::F32(v) | HkxValue::Half(v) => f64::from(*v),
        HkxValue::Bool(v) => f64::from(u8::from(*v)),
        HkxValue::I8(v) => f64::from(*v),
        HkxValue::U8(v) => f64::from(*v),
        HkxValue::I16(v) => f64::from(*v),
        HkxValue::U16(v) => f64::from(*v),
        HkxValue::I32(v) => f64::from(*v),
        HkxValue::U32(v) => f64::from(*v),
        HkxValue::I64(v) => *v as f64,
        HkxValue::U64(v) => *v as f64,
        other => return Err(bad(format!("{what}: expected a number, found {}", other.variant_name()))),
    })
}

fn num(members: &[HkxMember], name: &str) -> Result<f64, CreatureRagdollError> {
    number(get(members, name)?, name)
}

fn floats<'a>(members: &'a [HkxMember], name: &str, len: usize) -> Result<&'a [f32], CreatureRagdollError> {
    match get(members, name)? {
        HkxValue::F32List(values) if values.len() >= len => Ok(values),
        other => Err(bad(format!("{name}: expected {len} floats, found {}", other.variant_name()))),
    }
}

fn xyz(values: &[f32], scale: f32) -> [f32; 3] {
    [values[0] * scale, values[1] * scale, values[2] * scale]
}

fn pointer<'a>(objects: &'a [HkxObject], members: &[HkxMember], name: &str) -> Result<&'a HkxObject, CreatureRagdollError> {
    match get(members, name)? {
        HkxValue::Pointer(Some(index)) => objects.get(*index).ok_or_else(|| bad(format!("{name} points past the objects ({index})"))),
        other => Err(bad(format!("{name}: expected a pointer, found {other:?}"))),
    }
}

/// An hkTransform (rotation columns, then translation) with its translation in game units.
fn frame(members: &[HkxMember], name: &str) -> Result<QsTransformIr, CreatureRagdollError> {
    let values: [f32; 16] = floats(members, name, 16)?[..16].try_into().unwrap();
    let mut frame = qs_from_matrix(values);
    frame.translation = frame.translation.map(|v| v * FO4_HAVOK_SCALE);
    Ok(frame)
}

fn shape(objects: &[HkxObject], object: &HkxObject) -> Result<RagdollShapeIr, CreatureRagdollError> {
    let s = FO4_HAVOK_SCALE;
    let m = &object.members[..];
    let vertices = || -> Result<Vec<[f32; 3]>, CreatureRagdollError> {
        array(m, "vertices")?.iter().map(|v| match v {
            HkxValue::F32List(v) if v.len() >= 3 => Ok(xyz(v, s)),
            other => Err(bad(format!("vertex: {}", other.variant_name()))),
        }).collect()
    };
    Ok(match object.class_name.as_str() {
        "hknpCapsuleShape" => RagdollShapeIr::Capsule {
            vertex_a: xyz(floats(m, "a", 3)?, s),
            vertex_b: xyz(floats(m, "b", 3)?, s),
            radius: num(m, "convexRadius")? as f32 * s,
        },
        "hknpSphereShape" => RagdollShapeIr::Sphere {
            center: *vertices()?.first().ok_or_else(|| bad("sphere without a vertex"))?,
            radius: num(m, "convexRadius")? as f32 * s,
        },
        "hknpConvexPolytopeShape" | "hknpConvexShape" => RagdollShapeIr::ConvexHull(ConvexHullIr {
            vertices: vertices()?,
            // FO4 pads the plane array to a SIMD multiple with NaN / zero-normal rows; those are dropped.
            planes: array(m, "planes")?.iter().filter_map(|p| match p {
                HkxValue::F32List(p) if p.len() >= 4 => {
                    let real = p[..4].iter().all(|v| v.is_finite()) && p[..3].iter().map(|v| v * v).sum::<f32>() > 0.25;
                    real.then(|| Ok([p[0], p[1], p[2], p[3] * s]))
                }
                other => Some(Err(bad(format!("plane: {}", other.variant_name())))),
            }).collect::<Result<_, _>>()?,
            convex_radius: num(m, "convexRadius")? as f32 * s,
        }),
        "hknpDynamicCompoundShape" | "hknpStaticCompoundShape" => {
            let instances = fields(get(m, "instances")?, "instances")?;
            let children = array(instances, "elements")?
                .iter()
                .map(|element| {
                    let element = fields(element, "instance")?;
                    let child = shape(objects, pointer(objects, element, "shape")?)?;
                    transform_source_shape(child, &frame(element, "transform")?)
                })
                .collect::<Result<_, _>>()?;
            RagdollShapeIr::Compound { children }
        }
        other => return Err(bad(format!("unsupported body shape {other}"))),
    })
}

/// `source` is the skeleton.nif `bhkRagdollSystem` blob; `body_bones[i]` is the node whose `bhkNPCollisionObject`
/// has Body ID `i` (FO4 leaves the ragdoll bone names null, so the NIF binding names them).
/// `animation_skeleton` is skeleton.hkx in game units. Also returns the FO4 data defects repaired, one line each.
pub fn extract_fo4_hknp_creature_ragdoll(
    source: &HkxFile,
    body_bones: &[String],
    animation_skeleton: RigSkeletonIr,
) -> Result<(CreatureRagdollIr, Vec<String>), CreatureRagdollError> {
    let s = FO4_HAVOK_SCALE;
    let objects = source.objects();
    let root = objects.iter().find(|o| o.class_name == "hknpRagdollData").ok_or_else(|| bad("no hknpRagdollData"))?;
    let root = &root.members[..];
    let body_cinfos = array(root, "bodyCinfos")?;
    if body_cinfos.len() != body_bones.len() {
        return Err(bad(format!("{} bodies, {} bound nodes", body_cinfos.len(), body_bones.len())));
    }
    let (motions, materials, motion_properties) = (array(root, "motionCinfos")?, array(root, "materials")?, array(root, "motionProperties")?);
    let pick = |values: &[HkxValue], index: f64, what: &str| -> Result<Vec<HkxMember>, CreatureRagdollError> {
        values.get(index as usize).ok_or_else(|| bad(format!("{what} {index} out of range"))).and_then(|v| fields(v, what)).map(<[HkxMember]>::to_vec)
    };

    let mut bodies = Vec::with_capacity(body_cinfos.len());
    for (body, name) in body_cinfos.iter().zip(body_bones) {
        let b = fields(body, "bodyCinfo")?;
        let position = xyz(floats(b, "position", 3)?, s);
        let o = floats(b, "orientation", 4)?;
        let rotation = normalized_quaternion([o[0], o[1], o[2], o[3]]);
        let motion = pick(motions, num(b, "motionId")?, "motionCinfo")?;
        let inverse_mass = num(&motion, "inverseMass")? as f32;
        if inverse_mass <= 0.0 {
            return Err(bad(format!("body {name} is not dynamic (inverse mass {inverse_mass})")));
        }
        let com_world = xyz(floats(&motion, "centerOfMassWorld", 3)?, s);
        let inverse = [-rotation[0], -rotation[1], -rotation[2], rotation[3]];
        let center_of_mass = rotate_vector(inverse, [com_world[0] - position[0], com_world[1] - position[1], com_world[2] - position[2]]);
        let inertia = floats(&motion, "inverseInertiaLocal", 3)?;
        let material = pick(materials, num(b, "materialId")?, "material")?;
        let properties = pick(motion_properties, num(&motion, "motionPropertiesId")?, "motionProperties")?;
        let or = |members: &[HkxMember], field: &str, default: f32| num(members, field).map_or(default, |v| v as f32);
        bodies.push(RigidBodyIr {
            name: name.clone(),
            ragdoll_bone: name.clone(),
            shape: shape(objects, pointer(objects, b, "shape")?)?,
            world_from_body: QsTransformIr { translation: position, rotation, scale: [1.0; 3] },
            mass_properties: MassPropertiesIr {
                mass: inverse_mass.recip(),
                center_of_mass,
                inertia_diagonal: [0, 1, 2].map(|i| inertia[i].recip() * s * s),
            },
            friction: or(&material, "dynamicFriction", 0.5),
            restitution: or(&material, "restitution", 0.4),
            linear_damping: or(&properties, "linearDamping", 0.0),
            angular_damping: or(&properties, "angularDamping", 0.0),
            collision_filter_info: num(b, "collisionFilterInfo")? as u32,
            biped_part: None,
        });
    }

    let body_name = |index: f64| body_bones.get(index as usize).cloned().ok_or_else(|| bad(format!("constraint body {index} out of range")));
    let mut constraints = Vec::new();
    let mut repairs = Vec::new();
    for (index, cinfo) in array(root, "constraintCinfos")?.iter().enumerate() {
        let c = fields(cinfo, "constraintCinfo")?;
        let data = pointer(objects, c, "constraintData")?;
        let atoms = fields(get(&data.members, "atoms")?, "atoms")?;
        let transforms = fields(get(atoms, "transforms")?, "transforms")?;
        let (frame_a, frame_b) = (frame(transforms, "transformA")?, frame(transforms, "transformB")?);
        let limit = |atom: &str, field: &str| -> Result<f32, CreatureRagdollError> { Ok(num(fields(get(atoms, atom)?, atom)?, field)? as f32) };
        let max_friction_torque = limit("angFriction", "maxFrictionTorque")?;
        let mut range = |atom: &str| -> Result<(f32, f32), CreatureRagdollError> {
            let (min, max) = (limit(atom, "minAngle")?, limit(atom, "maxAngle")?);
            if min <= max {
                return Ok((min, max));
            }
            repairs.push(format!("constraint_{index} {atom}: FO4 min angle {min} > max {max}, swapped"));
            Ok((max, min))
        };
        let kind = match data.class_name.as_str() {
            "hkpRagdollConstraintData" => {
                let ((plane_min, plane_max), (twist_min, twist_max)) = (range("planesLimit")?, range("twistLimit")?);
                ConstraintKindIr::Ragdoll(RagdollLimitsIr {
                    frame_a,
                    frame_b,
                    cone_limit: limit("coneLimit", "maxAngle")?,
                    plane_min,
                    plane_max,
                    twist_min,
                    twist_max,
                    max_friction_torque,
                })
            }
            "hkpLimitedHingeConstraintData" => {
                let (min_angle, max_angle) = range("angLimit")?;
                ConstraintKindIr::LimitedHinge(LimitedHingeIr { frame_a, frame_b, min_angle, max_angle, max_friction_torque })
            }
            other => return Err(bad(format!("unsupported constraint {other}"))),
        };
        constraints.push(ConstraintIr {
            name: format!("constraint_{index}"),
            body_a: body_name(num(c, "bodyA")?)?,
            body_b: body_name(num(c, "bodyB")?)?,
            kind,
        });
    }

    let skeleton = pointer(objects, root, "skeleton")?;
    let skeleton = &skeleton.members[..];
    let bone_to_body = array(root, "boneToBodyMap")?.iter().map(|v| number(v, "boneToBodyMap")).collect::<Result<Vec<_>, _>>()?;
    let parents = array(skeleton, "parentIndices")?;
    let poses = array(skeleton, "referencePose")?;
    let bones = array(skeleton, "bones")?;
    if parents.len() != bones.len() || poses.len() != bones.len() || bone_to_body.len() != bones.len() {
        return Err(bad("ragdoll skeleton arrays differ in length"));
    }
    let mut ragdoll_bones = Vec::with_capacity(bones.len());
    for (index, ((bone, parent), pose)) in bones.iter().zip(parents).zip(poses).enumerate() {
        let pose = match pose {
            HkxValue::F32List(p) if p.len() >= 12 => p,
            other => return Err(bad(format!("referencePose: {}", other.variant_name()))),
        };
        let body = bone_to_body[index];
        ragdoll_bones.push(RigBoneIr {
            name: if body >= 0.0 { body_name(body)? } else { format!("ragdoll_bone_{index}") },
            parent: usize::try_from(number(parent, "parentIndices")? as i64).ok(),
            reference_pose: QsTransformIr { translation: xyz(pose, s), rotation: [pose[4], pose[5], pose[6], pose[7]], scale: [pose[8], pose[9], pose[10]] },
            lock_translation: num(fields(bone, "bone")?, "lockTranslation")? != 0.0,
        });
    }

    let mappings = body_bones
        .iter()
        .map(|bone| BoneMappingIr { ragdoll_bone: bone.clone(), animation_bone: bone.clone(), ragdoll_from_animation: QsTransformIr::identity() })
        .collect();
    let ir = CreatureRagdollIr {
        name: animation_skeleton.name.clone(),
        animation_skeleton,
        ragdoll_skeleton: RigSkeletonIr { name: "ragdoll".into(), bones: ragdoll_bones },
        bodies,
        constraints,
        mappings,
    };
    validate_creature_ragdoll_ir(&ir)?;
    Ok((ir, repairs))
}
