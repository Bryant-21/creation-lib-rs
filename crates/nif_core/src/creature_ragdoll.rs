use havok_native::math::cross;
use std::collections::{HashMap, HashSet};

use havok_native::collision::capsule::build_fo4_capsule_collision;
use havok_native::collision::compressed_mesh::BuildOptions;
use havok_native::collision::sphere::build_fo4_sphere_collision;
use havok_native::convert::creature_ragdoll::{
    BoneMappingIr, ConstraintIr, ConstraintKindIr, ConvexHullIr, CreatureRagdollError,
    CreatureRagdollIr, HingeIr, LimitedHingeIr, MassPropertiesIr, PrismaticIr, QsTransformIr,
    RagdollLimitsIr, RagdollShapeIr, RigBoneIr, RigSkeletonIr, RigidBodyIr,
    reconstruct_fo4_embedded_creature_ragdoll, transform_source_shape, validate_creature_ragdoll_ir,
};
use havok_native::hkx::types::HkxValue;
use indexmap::IndexMap;
use thiserror::Error;

use crate::model::{NifBlock, NifFile, NifValue};

pub const LEGACY_BHK_TO_FO4_CHARACTER_SCALE: f32 = 6.999_125;
const SKYRIM_BHK_TO_FO4_CHARACTER_SCALE: f32 = 69.991_25;
const FO4_CHARACTER_CONTROLLER_LAYER: u8 = 30;
const FO4_CHARACTER_CONTROLLER_BODY_FLAGS: u32 = 0x10;

#[derive(Debug, Error, PartialEq)]
pub enum LegacyCreatureRagdollError {
    #[error(
        "unsupported legacy creature NIF header: version {version:?}, user {user_version}, Bethesda {bs_version}"
    )]
    UnsupportedHeader {
        version: (u8, u8, u8, u8),
        user_version: u32,
        bs_version: u32,
    },
    #[error("legacy creature NIF contains no articulated rigid-body closure")]
    MissingRagdoll,
    #[error("block {block} is missing required field {field}")]
    MissingField { block: usize, field: String },
    #[error("block {block} field {field} references invalid block {target}")]
    InvalidReference {
        block: usize,
        field: String,
        target: i32,
    },
    #[error("node {node} has more than one parent")]
    MultipleNodeParents { node: usize },
    #[error("node hierarchy contains a cycle at block {node}")]
    NodeCycle { node: usize },
    #[error("rigid body {body} is linked to more than one target node")]
    DuplicateBodyTarget { body: usize },
    #[error("target node {node} is outside animation root {root}")]
    TargetOutsideAnimationRoot { node: usize, root: usize },
    #[error("animation node {node} has no unique non-empty name")]
    InvalidBoneName { node: usize },
    #[error("legacy ragdoll has {components} articulated components; exactly one is required")]
    MultipleComponents { components: usize },
    #[error("legacy ragdoll is not a tree: {reason}")]
    NonTree { reason: String },
    #[error("rigid body {body} uses unsupported source shape {shape}")]
    UnsupportedShape { body: usize, shape: String },
    #[error("rigid body {body} uses compound source shape {shape}")]
    UnsupportedCompoundShape { body: usize, shape: String },
    #[error("constraint block {constraint} uses unsupported source semantic {kind}")]
    UnsupportedConstraint { constraint: usize, kind: String },
    #[error("rigid body {body} has material off-diagonal inertia at [{row},{column}]")]
    OffDiagonalInertia {
        body: usize,
        row: usize,
        column: usize,
    },
    #[error("constraint block {constraint} has a degenerate {frame} frame")]
    DegenerateConstraintFrame { constraint: usize, frame: String },
    #[error("legacy ragdoll value {path} is missing, invalid, or non-finite")]
    InvalidValue { path: String },
    #[error(transparent)]
    InvalidIr(#[from] CreatureRagdollError),
    #[error("could not install FO4 creature collision: {reason}")]
    Install { reason: String },
}

#[derive(Clone, Copy, Debug)]
struct Transform {
    translation: [f32; 3],
    rotation: [f32; 4],
    scale: f32,
}

impl Transform {
    fn identity() -> Self {
        Self {
            translation: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: 1.0,
        }
    }

    fn combine(self, local: Self) -> Self {
        Self {
            translation: add(
                self.translation,
                rotate(self.rotation, scale3(local.translation, self.scale)),
            ),
            rotation: normalize_quaternion(quat_mul(self.rotation, local.rotation))
                .unwrap_or([0.0, 0.0, 0.0, 1.0]),
            scale: self.scale * local.scale,
        }
    }

    fn rigid(self) -> Self {
        Self { scale: 1.0, ..self }
    }

    fn relative_to(self, world: Self) -> Self {
        let inverse_rotation = quat_conjugate(self.rotation);
        let scale = world.scale / self.scale;
        Self {
            translation: scale3(
                rotate(inverse_rotation, sub(world.translation, self.translation)),
                self.scale.recip(),
            ),
            rotation: normalize_quaternion(quat_mul(inverse_rotation, world.rotation))
                .unwrap_or([0.0, 0.0, 0.0, 1.0]),
            scale,
        }
    }

    fn from_qs(qs: &QsTransformIr) -> Self {
        Self {
            translation: qs.translation,
            rotation: qs.rotation,
            scale: qs.scale[0],
        }
    }

    fn apply(self, point: [f32; 3]) -> [f32; 3] {
        add(self.translation, rotate(self.rotation, scale3(point, self.scale)))
    }

    fn qs(self) -> QsTransformIr {
        QsTransformIr {
            translation: self.translation,
            rotation: self.rotation,
            scale: [self.scale; 3],
        }
    }
}

#[derive(Debug)]
struct SourceConstraint {
    block_id: usize,
    body_a: usize,
    body_b: usize,
    kind: ConstraintKindIr,
}

pub fn extract_fnv_fo3_creature_ragdoll(
    nif: &NifFile,
) -> Result<CreatureRagdollIr, LegacyCreatureRagdollError> {
    if !matches!((nif.header.version, nif.header.user_version, nif.header.bs_version),
        ((20, 2, 0, 7), 11, 34) | ((20, 0, 0, 4 | 5), 11, 11)) {
        return Err(LegacyCreatureRagdollError::UnsupportedHeader {
            version: nif.header.version,
            user_version: nif.header.user_version,
            bs_version: nif.header.bs_version,
        });
    }
    extract_bhk_ragdoll(nif, LEGACY_BHK_TO_FO4_CHARACTER_SCALE, false)
}

/// Skyrim Havok units are metres, so lengths scale by the full FO4 game-units-per-metre factor instead of FNV/FO3's tenth of it.
pub fn extract_skyrim_nif_creature_ragdoll(
    nif: &NifFile,
) -> Result<CreatureRagdollIr, LegacyCreatureRagdollError> {
    if !matches!((nif.header.version, nif.header.user_version, nif.header.bs_version), ((20, 2, 0, 7), 12, 83 | 100)) {
        return Err(LegacyCreatureRagdollError::UnsupportedHeader {
            version: nif.header.version,
            user_version: nif.header.user_version,
            bs_version: nif.header.bs_version,
        });
    }
    extract_skyrim_blocks_ragdoll(nif)
}

/// This IR has no Ragdoll.hkx skeleton mapper, so helper nodes whose names repeat may drop out of its animation skeleton.
pub(crate) fn extract_skyrim_blocks_ragdoll(nif: &NifFile) -> Result<CreatureRagdollIr, LegacyCreatureRagdollError> {
    extract_bhk_ragdoll(nif, SKYRIM_BHK_TO_FO4_CHARACTER_SCALE, true)
}

fn extract_bhk_ragdoll(
    nif: &NifFile,
    units: f32,
    drop_unbodied_duplicate_names: bool,
) -> Result<CreatureRagdollIr, LegacyCreatureRagdollError> {
    let node_ids = nif
        .find_blocks("NiNode")
        .into_iter()
        .collect::<HashSet<_>>();
    let parent_of_node = node_parents(nif, &node_ids)?;
    let body_targets = body_targets(nif, &node_ids)?;
    let constraints = source_constraints(nif, &body_targets, units)?;
    if constraints.is_empty() {
        return Err(LegacyCreatureRagdollError::MissingRagdoll);
    }

    let body_ids = constraints
        .iter()
        .flat_map(|constraint| [constraint.body_a, constraint.body_b])
        .collect::<HashSet<_>>();
    let components = connected_components(&body_ids, &constraints);
    if components.len() != 1 {
        return Err(LegacyCreatureRagdollError::MultipleComponents {
            components: components.len(),
        });
    }
    let (root_body, parent_of_body, body_order) = body_tree(&body_ids, &constraints)?;
    let filter_ids = allocate_filter_ids(&body_order, &parent_of_body)?;
    let first_target = body_targets[&root_body];
    let animation_root = animation_root(first_target, nif, &parent_of_node);
    let (animation_skeleton, animation_world) =
        animation_skeleton(nif, animation_root, &node_ids, &body_targets, &body_ids, drop_unbodied_duplicate_names)?;

    // A FO4 bhkNPCollisionObject body drives its bone directly (no skeleton mapper in the embedded ragdoll), so
    // every body sits on its bone. A bhkRigidBodyT's offset moves into its shape, centre of mass and constraint
    // frames instead.
    let mut body_world = HashMap::new();
    let mut body_offset = HashMap::new();
    for body_id in &body_order {
        let target_world = animation_world[&body_targets[body_id]].rigid();
        let body = &nif.blocks[*body_id];
        if body.type_name == "bhkRigidBodyT" {
            let offset_world = animation_world[&body_targets[body_id]].combine(body_local_transform(body, units)?).rigid();
            body_offset.insert(*body_id, target_world.relative_to(offset_world));
        }
        body_world.insert(*body_id, target_world);
    }

    let body_order_indices = body_order
        .iter()
        .enumerate()
        .map(|(index, body)| (*body, index))
        .collect::<HashMap<_, _>>();
    let mut ragdoll_bones = Vec::with_capacity(body_order.len());
    let mut bodies = Vec::with_capacity(body_order.len());
    let mut mappings = Vec::with_capacity(body_order.len());
    let mut names = HashSet::new();
    let mut body_names = HashMap::new();

    for body_id in &body_order {
        let target = body_targets[body_id];
        let animation_bone = bone_name(&nif.blocks[target])?;
        if !names.insert(animation_bone.clone()) {
            return Err(LegacyCreatureRagdollError::InvalidBoneName { node: target });
        }
        let body_name = format!("{animation_bone}_body");
        body_names.insert(*body_id, body_name.clone());
        let parent_body = parent_of_body.get(body_id).copied();
        let reference_pose = match parent_body {
            Some(parent) => body_world[&parent].relative_to(body_world[body_id]).qs(),
            None => body_world[body_id].qs(),
        };
        ragdoll_bones.push(RigBoneIr {
            name: animation_bone.clone(),
            parent: parent_body.map(|parent| body_order_indices[&parent]),
            reference_pose,
            lock_translation: false,
        });

        let animation_pose = animation_world[&target];
        mappings.push(BoneMappingIr {
            ragdoll_bone: animation_bone.clone(),
            animation_bone: animation_bone.clone(),
            ragdoll_from_animation: body_world[body_id].relative_to(animation_pose).qs(),
        });

        let subsystem_id = filter_ids[body_id];
        let parent_id = parent_body
            .map(|parent| filter_ids[&parent])
            .unwrap_or(subsystem_id);
        let mut body = parse_body(
            nif,
            *body_id,
            &animation_bone,
            &body_name,
            body_world[body_id],
            hkp_group_filter_info(subsystem_id, parent_id),
            units,
        )?;
        if let Some(offset) = body_offset.get(body_id) {
            body.shape = transform_source_shape(body.shape, &offset.qs())?;
            // shortcut: a rotated offset leaves the inertia diagonal unrotated; FNV/FO3 bhkRigidBodyT rotations are identity.
            body.mass_properties.center_of_mass = offset.apply(body.mass_properties.center_of_mass);
        }
        bodies.push(body);
    }

    let constraints = constraints
        .into_iter()
        .map(|mut constraint| {
            let (frame_a, frame_b) = constraint_frames_mut(&mut constraint.kind);
            for (body, frame) in [(constraint.body_a, frame_a), (constraint.body_b, frame_b)] {
                if let Some(offset) = body_offset.get(&body) {
                    *frame = offset.combine(Transform::from_qs(frame)).qs();
                }
            }
            constraint
        })
        .map(|constraint| ConstraintIr {
            name: format!(
                "{}_{}",
                nif.blocks[constraint.block_id].type_name, constraint.block_id
            ),
            body_a: body_names[&constraint.body_a].clone(),
            body_b: body_names[&constraint.body_b].clone(),
            kind: constraint.kind,
        })
        .collect::<Vec<_>>();
    let name = source_name(nif);
    let ir = CreatureRagdollIr {
        name: name.clone(),
        animation_skeleton,
        ragdoll_skeleton: RigSkeletonIr {
            name: format!("{name}_Ragdoll"),
            bones: ragdoll_bones,
        },
        bodies,
        constraints,
        mappings,
    };
    validate_creature_ragdoll_ir(&ir)?;
    Ok(ir)
}

pub fn install_fo4_creature_ragdoll_collision(
    nif: &mut NifFile,
    ir: &CreatureRagdollIr,
) -> Result<usize, LegacyCreatureRagdollError> {
    let embedded = reconstruct_fo4_embedded_creature_ragdoll(ir)?;
    let target_ids = embedded
        .animation_bone_targets
        .iter()
        .map(|name| unique_named_node(nif, name))
        .collect::<Result<Vec<_>, _>>()?;
    for target in &target_ids {
        require_open_collision_slot(nif, *target)?;
    }

    let mut system_fields = IndexMap::new();
    system_fields.insert(
        "Binary Data".to_string(),
        crate::cloth::bytes_to_byte_array(&embedded.binary_data),
    );
    let system_id = nif.add_block("bhkRagdollSystem", Some(system_fields));
    // bhkWorld::SetMotion(force=0), which KillImpl uses for a graphless death, ignores a root without BSX Havok.
    crate::convert_file::ensure_root_havok_bsx_flag(nif, target_ids[0]);
    for (body_id, target) in target_ids.into_iter().enumerate() {
        install_np_collision_object(nif, target, system_id, body_id)?;
    }
    Ok(embedded.animation_bone_targets.len())
}

pub fn install_fo4_creature_controller_collision(
    nif: &mut NifFile,
    total_height_havok: f32,
    radius_havok: f32,
    up: [f32; 3],
) -> Result<(), LegacyCreatureRagdollError> {
    install_fo4_creature_controller_with_origin(nif, total_height_havok, radius_havok, up, 0.0)
}

/// `center` is how far along `up` from the skeleton origin the capsule's middle sits, in Havok units.
pub fn install_fo4_creature_controller_with_origin(
    nif: &mut NifFile,
    total_height_havok: f32,
    radius_havok: f32,
    up: [f32; 3],
    center: f32,
) -> Result<(), LegacyCreatureRagdollError> {
    if !total_height_havok.is_finite()
        || !radius_havok.is_finite()
        || !center.is_finite()
        || total_height_havok < radius_havok * 2.0
        || radius_havok <= 0.0
    {
        return Err(LegacyCreatureRagdollError::Install {
            reason: format!(
                "invalid controller capsule height/radius {total_height_havok}/{radius_havok}"
            ),
        });
    }
    let up_length = up.iter().map(|value| value * value).sum::<f32>().sqrt();
    if !up_length.is_finite() || up_length <= f32::EPSILON {
        return Err(LegacyCreatureRagdollError::Install {
            reason: "controller up axis is invalid".to_string(),
        });
    }
    let up = up.map(|value| value / up_length);
    // FO4 scales an actor's sphere without moving its centre, which sinks or lifts the actor. A capsule scales about the origin.
    let radius_havok = if center == 0.0 { radius_havok } else { radius_havok.min(total_height_havok * 0.495) };
    let half_axis = total_height_havok * 0.5 - radius_havok;
    // FO4 syncs the controller body to its node and rests the shape's bottom on the ground, so the offset lives in the shape.
    let a = [
        up[0] * (center + half_axis),
        up[1] * (center + half_axis),
        up[2] * (center + half_axis),
        radius_havok,
    ];
    let b = [
        -(up[0] * (half_axis - center)),
        -(up[1] * (half_axis - center)),
        -(up[2] * (half_axis - center)),
        radius_havok,
    ];
    // Vanilla FO4 CharacterController bodies are layer 30 CHARCONTROLLER with body flags 0x10. The source filter would
    // make a layer-1 static body.
    let options = BuildOptions {
        layer: FO4_CHARACTER_CONTROLLER_LAYER,
        ..BuildOptions::default()
    };
    let blob = if half_axis <= f32::EPSILON {
        build_fo4_sphere_collision(radius_havok, [0.0; 3], &options)
    } else {
        let convex_radius = (radius_havok * 0.5).min(0.05);
        build_fo4_capsule_collision(a, b, convex_radius, [0.0; 3], &options)
    }
    .and_then(|blob| {
        let mut file = havok_native::hkx::HkxFile::read(&blob)?;
        for body in file
            .objects_mut()
            .iter_mut()
            .flat_map(|object| object.members.iter_mut())
            .filter(|member| member.name == "bodyCinfos")
            .filter_map(|member| match &mut member.value {
                HkxValue::Array(bodies) => Some(bodies),
                _ => None,
            })
            .flatten()
        {
            if let HkxValue::Object(members) = body {
                if let Some(flags) = members.iter_mut().find(|member| member.name == "flags") {
                    flags.value = match flags.value {
                        HkxValue::I32(_) => HkxValue::I32(FO4_CHARACTER_CONTROLLER_BODY_FLAGS as i32),
                        _ => HkxValue::U32(FO4_CHARACTER_CONTROLLER_BODY_FLAGS),
                    };
                }
            }
        }
        Ok(file.save())
    })
    .map_err(|error| LegacyCreatureRagdollError::Install {
        reason: format!("build CharacterController collision: {error}"),
    })?;
    let target = ensure_character_controller_node(nif)?;
    require_open_collision_slot(nif, target)?;
    let mut system_fields = IndexMap::new();
    system_fields.insert(
        "Binary Data".to_string(),
        crate::cloth::bytes_to_byte_array(&blob),
    );
    let system_id = nif.add_block("bhkPhysicsSystem", Some(system_fields));
    install_np_collision_object(nif, target, system_id, 0)?;
    Ok(())
}

fn unique_named_node(
    nif: &NifFile,
    expected_name: &str,
) -> Result<usize, LegacyCreatureRagdollError> {
    let mut matches = named_nodes(nif, expected_name);
    if matches.len() > 1 {
        // Some skeletons have sibling "Bip01 Head" nodes: one KF-driven (interpolated controller), one ragdoll-driven (its
        // bhkBlendController stripped). The ragdoll body belongs on the latter.
        let ragdoll_driven = matches.iter().copied().filter(|&node| !keyframe_driven(nif, node)).collect::<Vec<_>>();
        if let [node] = ragdoll_driven.as_slice() {
            matches = vec![*node];
        }
    }
    match matches.as_slice() {
        [target] => Ok(*target),
        [] => Err(LegacyCreatureRagdollError::Install {
            reason: format!("visual skeleton has no node named {expected_name:?}"),
        }),
        _ => Err(LegacyCreatureRagdollError::Install {
            reason: format!("visual skeleton has duplicate nodes named {expected_name:?}"),
        }),
    }
}

fn keyframe_driven(nif: &NifFile, node: usize) -> bool {
    let reference = |block: usize, field: &str| match nif.blocks.get(block).and_then(|block| block.get_field(field)) {
        Some(NifValue::Ref(value)) => usize::try_from(*value).ok(),
        _ => None,
    };
    reference(node, "Controller").and_then(|controller| reference(controller, "Interpolator")).is_some()
}

fn named_nodes(nif: &NifFile, expected_name: &str) -> Vec<usize> {
    nif.blocks
        .iter()
        .filter(|block| {
            matches!(block.type_name.as_str(), "NiNode" | "BSFadeNode")
                && matches!(
                    block.get_field("Name"),
                    Some(NifValue::String(name)) if name.eq_ignore_ascii_case(expected_name)
                )
        })
        .map(|block| block.block_id)
        .collect()
}

fn ensure_character_controller_node(
    nif: &mut NifFile,
) -> Result<usize, LegacyCreatureRagdollError> {
    match named_nodes(nif, "CharacterController").as_slice() {
        [target] => return Ok(*target),
        [] => {}
        _ => {
            return Err(LegacyCreatureRagdollError::Install {
                reason: "visual skeleton has duplicate nodes named \"CharacterController\""
                    .to_string(),
            });
        }
    }
    let roots = nif
        .header
        .footer_roots
        .iter()
        .filter_map(|root| usize::try_from(*root).ok())
        .filter(|root| {
            nif.blocks
                .get(*root)
                .is_some_and(|block| matches!(block.type_name.as_str(), "NiNode" | "BSFadeNode"))
        })
        .collect::<Vec<_>>();
    let [root] = roots.as_slice() else {
        return Err(LegacyCreatureRagdollError::Install {
            reason: format!(
                "visual skeleton has no unique scene root for a CharacterController node"
            ),
        });
    };
    let root = *root;
    let controller = nif.add_block("NiNode", None);
    nif.blocks[controller].set_field("Name", NifValue::String("CharacterController".to_string()));
    let children = nif.blocks[root]
        .get_field_mut("Children")
        .and_then(|value| match value {
            NifValue::Array(children) => Some(children),
            _ => None,
        })
        .ok_or_else(|| LegacyCreatureRagdollError::Install {
            reason: format!("visual skeleton root {root} has no Children array"),
        })?;
    children.push(NifValue::Ref(controller as i32));
    let count = children.len() as u64;
    nif.blocks[root].set_field("Num Children", NifValue::UInt(count));
    Ok(controller)
}

fn require_open_collision_slot(
    nif: &NifFile,
    target: usize,
) -> Result<(), LegacyCreatureRagdollError> {
    let occupied = nif.blocks[target]
        .get_field("Collision Object")
        .and_then(reference)
        .is_some_and(|reference| reference >= 0);
    if occupied {
        return Err(LegacyCreatureRagdollError::Install {
            reason: format!("visual skeleton node {target} already has collision"),
        });
    }
    Ok(())
}

fn install_np_collision_object(
    nif: &mut NifFile,
    target: usize,
    system_id: usize,
    body_id: usize,
) -> Result<(), LegacyCreatureRagdollError> {
    let mut collision_fields = IndexMap::new();
    collision_fields.insert("Target".to_string(), NifValue::Ref(target as i32));
    collision_fields.insert("Flags".to_string(), NifValue::UInt(0x80));
    collision_fields.insert("Data".to_string(), NifValue::Ref(system_id as i32));
    collision_fields.insert("Body ID".to_string(), NifValue::UInt(body_id as u64));
    let collision_id = nif.add_block("bhkNPCollisionObject", Some(collision_fields));
    let target_node =
        nif.blocks
            .get_mut(target)
            .ok_or_else(|| LegacyCreatureRagdollError::Install {
                reason: format!("visual skeleton collision target {target} disappeared"),
            })?;
    target_node.set_field("Collision Object", NifValue::Ref(collision_id as i32));
    Ok(())
}

fn node_parents(
    nif: &NifFile,
    node_ids: &HashSet<usize>,
) -> Result<HashMap<usize, usize>, LegacyCreatureRagdollError> {
    let mut parents = HashMap::new();
    for parent in node_ids {
        for child in ref_array(nif.blocks[*parent].get_field("Children")) {
            if !node_ids.contains(&child) {
                continue;
            }
            if parents.insert(child, *parent).is_some() {
                return Err(LegacyCreatureRagdollError::MultipleNodeParents { node: child });
            }
        }
    }
    for node in node_ids {
        let mut visited = HashSet::new();
        let mut current = *node;
        while let Some(parent) = parents.get(&current).copied() {
            if !visited.insert(current) {
                return Err(LegacyCreatureRagdollError::NodeCycle { node: current });
            }
            current = parent;
        }
    }
    Ok(parents)
}

fn body_targets(
    nif: &NifFile,
    node_ids: &HashSet<usize>,
) -> Result<HashMap<usize, usize>, LegacyCreatureRagdollError> {
    let mut result = HashMap::new();
    for collision_id in nif.find_blocks("bhkNiCollisionObject") {
        let collision = &nif.blocks[collision_id];
        let target = required_ref(nif, collision, "Target")?;
        let body = required_ref(nif, collision, "Body")?;
        if !node_ids.contains(&target) {
            return Err(LegacyCreatureRagdollError::InvalidReference {
                block: collision_id,
                field: "Target".to_string(),
                target: target as i32,
            });
        }
        if !matches!(
            nif.blocks[body].type_name.as_str(),
            "bhkRigidBody" | "bhkRigidBodyT"
        ) {
            continue;
        }
        if let Some(previous) = result.insert(body, target)
            && previous != target
        {
            return Err(LegacyCreatureRagdollError::DuplicateBodyTarget { body });
        }
    }
    Ok(result)
}

fn source_constraints(
    nif: &NifFile,
    body_targets: &HashMap<usize, usize>,
    units: f32,
) -> Result<Vec<SourceConstraint>, LegacyCreatureRagdollError> {
    let mut result = Vec::new();
    for constraint_id in nif.find_blocks("bhkConstraint") {
        let constraint = &nif.blocks[constraint_id];
        let info = required_struct(constraint, "Constraint Info")?;
        let body_a = struct_ref(info, "Entity A").ok_or_else(|| {
            LegacyCreatureRagdollError::MissingField {
                block: constraint_id,
                field: "Constraint Info.Entity A".to_string(),
            }
        })?;
        let body_b = struct_ref(info, "Entity B").ok_or_else(|| {
            LegacyCreatureRagdollError::MissingField {
                block: constraint_id,
                field: "Constraint Info.Entity B".to_string(),
            }
        })?;
        if !body_targets.contains_key(&body_a) || !body_targets.contains_key(&body_b) {
            continue;
        }
        let mut normalized;
        let constraint = if nif.header.bs_version == 11 {
            normalized = constraint.clone();
            complete_oblivion_constraint_axes(&mut normalized.fields, constraint.block_id)?;
            &normalized
        } else { constraint };
        let kind = match constraint.type_name.as_str() {
            "bhkLimitedHingeConstraint" => parse_limited_hinge(constraint, units)?,
            "bhkHingeConstraint" => parse_hinge(constraint, units)?,
            "bhkPrismaticConstraint" => parse_prismatic(constraint, units)?,
            "bhkBreakableConstraint" => parse_breakable(constraint, units)?,
            "bhkMalleableConstraint" => parse_malleable(constraint, units)?,
            "bhkRagdollConstraint" => parse_ragdoll_constraint(constraint, units)?,
            unsupported => {
                return Err(LegacyCreatureRagdollError::UnsupportedConstraint {
                    constraint: constraint_id,
                    kind: unsupported.to_string(),
                });
            }
        };
        result.push(SourceConstraint {
            block_id: constraint_id,
            body_a,
            body_b,
            kind,
        });
    }
    Ok(result)
}

fn connected_components(
    bodies: &HashSet<usize>,
    constraints: &[SourceConstraint],
) -> Vec<HashSet<usize>> {
    let mut adjacency = HashMap::<usize, Vec<usize>>::new();
    for constraint in constraints {
        adjacency
            .entry(constraint.body_a)
            .or_default()
            .push(constraint.body_b);
        adjacency
            .entry(constraint.body_b)
            .or_default()
            .push(constraint.body_a);
    }
    let mut remaining = bodies.clone();
    let mut components = Vec::new();
    while let Some(start) = remaining.iter().next().copied() {
        let mut component = HashSet::new();
        let mut stack = vec![start];
        while let Some(body) = stack.pop() {
            if !component.insert(body) {
                continue;
            }
            remaining.remove(&body);
            stack.extend(adjacency.get(&body).into_iter().flatten().copied());
        }
        components.push(component);
    }
    components
}

fn body_tree(
    bodies: &HashSet<usize>,
    constraints: &[SourceConstraint],
) -> Result<(usize, HashMap<usize, usize>, Vec<usize>), LegacyCreatureRagdollError> {
    if constraints.len() + 1 != bodies.len() {
        return Err(LegacyCreatureRagdollError::NonTree {
            reason: format!(
                "{} bodies require {} edges, found {}",
                bodies.len(),
                bodies.len().saturating_sub(1),
                constraints.len()
            ),
        });
    }
    let mut parents = HashMap::new();
    let mut children = HashMap::<usize, Vec<usize>>::new();
    for constraint in constraints {
        if parents
            .insert(constraint.body_a, constraint.body_b)
            .is_some()
        {
            return Err(LegacyCreatureRagdollError::NonTree {
                reason: format!("body {} has multiple parents", constraint.body_a),
            });
        }
        children
            .entry(constraint.body_b)
            .or_default()
            .push(constraint.body_a);
    }
    let roots = bodies
        .iter()
        .filter(|body| !parents.contains_key(body))
        .copied()
        .collect::<Vec<_>>();
    if roots.len() != 1 {
        return Err(LegacyCreatureRagdollError::NonTree {
            reason: format!("expected one root, found {}", roots.len()),
        });
    }
    for values in children.values_mut() {
        values.sort_unstable();
    }
    let mut order = Vec::with_capacity(bodies.len());
    let mut stack = vec![roots[0]];
    while let Some(body) = stack.pop() {
        if order.contains(&body) {
            return Err(LegacyCreatureRagdollError::NonTree {
                reason: format!("cycle reaches body {body}"),
            });
        }
        order.push(body);
        if let Some(body_children) = children.get(&body) {
            stack.extend(body_children.iter().rev().copied());
        }
    }
    if order.len() != bodies.len() {
        return Err(LegacyCreatureRagdollError::NonTree {
            reason: "directed closure is disconnected".to_string(),
        });
    }
    Ok((roots[0], parents, order))
}

fn allocate_filter_ids(
    body_order: &[usize],
    parent_of_body: &HashMap<usize, usize>,
) -> Result<HashMap<usize, u32>, LegacyCreatureRagdollError> {
    let parent_bodies = parent_of_body.values().copied().collect::<HashSet<_>>();
    let mut next_parent_id = 1u32;
    Ok(body_order
        .iter()
        .map(|body| {
            let id = if parent_bodies.contains(body) {
                let id = next_parent_id;
                // The group filter has 31 non-zero IDs. Past that, IDs repeat 31 bodies apart in tree order, so a child also skips
                // collision with one distant parent.
                next_parent_id = next_parent_id % 31 + 1;
                id
            } else {
                0
            };
            (*body, id)
        })
        .collect())
}

fn animation_root(start: usize, nif: &NifFile, parents: &HashMap<usize, usize>) -> usize {
    let mut root = start;
    while let Some(parent) = parents.get(&root).copied() {
        if nif.blocks[parent].type_name == "BSFadeNode" {
            // Must match conv_anims::skeleton::extract_nif_skeleton, which builds the recipe's animation skeleton: a fade root with
            // several named NiNode children is a bone there, so it is one here too.
            let named_node_children = ref_array(nif.blocks[parent].get_field("Children"))
                .into_iter()
                .filter(|child| {
                    nif.blocks[*child].type_name == "NiNode"
                        && matches!(nif.blocks[*child].get_field("Name"), Some(NifValue::String(name)) if !name.trim().is_empty())
                })
                .count();
            if named_node_children > 1 {
                root = parent;
            }
            break;
        }
        root = parent;
    }
    root
}

fn animation_skeleton(
    nif: &NifFile,
    root: usize,
    node_ids: &HashSet<usize>,
    body_targets: &HashMap<usize, usize>,
    body_ids: &HashSet<usize>,
    drop_unbodied_duplicate_names: bool,
) -> Result<(RigSkeletonIr, HashMap<usize, Transform>), LegacyCreatureRagdollError> {
    let mut bones = Vec::<RigBoneIr>::new();
    let mut indices = HashMap::new();
    let mut world = HashMap::new();
    let mut names = HashMap::<String, (usize, bool)>::new();
    let mut stack = vec![(root, None, Transform::identity())];
    while let Some((node, parent, parent_world)) = stack.pop() {
        let block = &nif.blocks[node];
        let name = bone_name(block)?;
        let local = node_local_transform(block)?;
        let node_world = parent_world.combine(local);
        let children = ref_array(block.get_field("Children"))
            .into_iter()
            .filter(|child| node_ids.contains(child) && nif.blocks[*child].type_name == "NiNode")
            .collect::<Vec<_>>();
        if let Some(&(first, first_is_leaf)) = names.get(&name) {
            let original = &bones[first];
            // Some skeletons repeat helper names. No body rides that branch, so the first node stands for the name.
            let identical_leaf = first_is_leaf && children.is_empty() && original.parent == parent && original.reference_pose == local.qs();
            if drop_unbodied_duplicate_names && !identical_leaf && !subtree_has_body(nif, node, node_ids, body_targets) {
                continue;
            }
            if !first_is_leaf || !children.is_empty()
                || original.parent != parent || original.reference_pose != local.qs()
            {
                return Err(LegacyCreatureRagdollError::InvalidBoneName { node });
            }
            indices.insert(node, first);
            world.insert(node, node_world);
            continue;
        }
        let index = bones.len();
        names.insert(name.clone(), (index, children.is_empty()));
        indices.insert(node, index);
        world.insert(node, node_world);
        bones.push(RigBoneIr {
            name,
            parent,
            reference_pose: local.qs(),
            lock_translation: false,
        });
        for child in children.into_iter().rev() {
            stack.push((child, Some(index), node_world));
        }
    }
    for body in body_ids {
        let target = body_targets[body];
        if !indices.contains_key(&target) {
            return Err(LegacyCreatureRagdollError::TargetOutsideAnimationRoot {
                node: target,
                root,
            });
        }
    }
    Ok((
        RigSkeletonIr {
            name: format!("{}_Animation", bone_name(&nif.blocks[root])?),
            bones,
        },
        world,
    ))
}

fn subtree_has_body(
    nif: &NifFile,
    node: usize,
    node_ids: &HashSet<usize>,
    body_targets: &HashMap<usize, usize>,
) -> bool {
    body_targets.values().any(|target| *target == node)
        || ref_array(nif.blocks[node].get_field("Children"))
            .into_iter()
            .filter(|child| node_ids.contains(child))
            .any(|child| subtree_has_body(nif, child, node_ids, body_targets))
}

fn parse_body(
    nif: &NifFile,
    body_id: usize,
    ragdoll_bone: &str,
    name: &str,
    world: Transform,
    collision_filter_info: u32,
    units: f32,
) -> Result<RigidBodyIr, LegacyCreatureRagdollError> {
    let body = &nif.blocks[body_id];
    let shape_id = required_ref(nif, body, "Shape")?;
    let shape = parse_shape(nif, body_id, shape_id, units)?;
    let info = required_struct(body, "Rigid Body Info")?;
    let mass = required_float(info, "Mass", body_id)?;
    let center = required_vec3(info, "Center", body_id)?;
    let inertia = required_matrix33(info, "Inertia Tensor", body_id)?;
    let largest_diagonal = inertia[0][0]
        .abs()
        .max(inertia[1][1].abs())
        .max(inertia[2][2].abs())
        .max(1.0);
    for (row, values) in inertia.iter().enumerate() {
        for (column, value) in values.iter().enumerate() {
            if row != column && value.abs() > largest_diagonal * 1.0e-4 {
                return Err(LegacyCreatureRagdollError::OffDiagonalInertia {
                    body: body_id,
                    row,
                    column,
                });
            }
        }
    }
    let inertia_scale = units.powi(2);
    Ok(RigidBodyIr {
        name: name.to_string(),
        ragdoll_bone: ragdoll_bone.to_string(),
        shape,
        world_from_body: world.qs(),
        mass_properties: MassPropertiesIr {
            mass,
            center_of_mass: scale3(center, units),
            inertia_diagonal: [
                inertia[0][0] * inertia_scale,
                inertia[1][1] * inertia_scale,
                inertia[2][2] * inertia_scale,
            ],
        },
        friction: required_float(info, "Friction", body_id)?,
        restitution: required_float(info, "Restitution", body_id)?,
        linear_damping: required_float(info, "Linear Damping", body_id)?,
        angular_damping: required_float(info, "Angular Damping", body_id)?,
        collision_filter_info,
        biped_part: source_biped_part(body),
    })
}

fn parse_shape(
    nif: &NifFile,
    body_id: usize,
    shape_id: usize,
    units: f32,
) -> Result<RagdollShapeIr, LegacyCreatureRagdollError> {
    parse_shape_recursive(nif, body_id, shape_id, units, &mut HashSet::new())
}

fn parse_shape_recursive(
    nif: &NifFile,
    body_id: usize,
    shape_id: usize,
    units: f32,
    visited: &mut HashSet<usize>,
) -> Result<RagdollShapeIr, LegacyCreatureRagdollError> {
    if !visited.insert(shape_id) {
        return Err(LegacyCreatureRagdollError::UnsupportedCompoundShape {
            body: body_id,
            shape: "cyclic compound shape".to_string(),
        });
    }
    let shape = &nif.blocks[shape_id];
    let factor = units;
    let parsed = match shape.type_name.as_str() {
        "bhkCapsuleShape" => {
            let vertex_a = required_block_vec3(shape, "First Point")?;
            let vertex_b = required_block_vec3(shape, "Second Point")?;
            let radius_a = required_block_float(shape, "Radius 1")?;
            let radius_b = required_block_float(shape, "Radius 2")?;
            if (radius_a - radius_b).abs() > radius_a.abs().max(radius_b.abs()).max(1.0) * 1.0e-4 {
                return Err(LegacyCreatureRagdollError::UnsupportedShape {
                    body: body_id,
                    shape: "tapered bhkCapsuleShape".to_string(),
                });
            }
            Ok(RagdollShapeIr::Capsule {
                vertex_a: scale3(vertex_a, factor),
                vertex_b: scale3(vertex_b, factor),
                radius: 0.5 * (radius_a + radius_b) * factor,
            })
        }
        "bhkSphereShape" => Ok(RagdollShapeIr::Sphere {
            center: [0.0; 3],
            radius: required_block_float(shape, "Radius")? * factor,
        }),
        "bhkBoxShape" => Ok(RagdollShapeIr::Box {
            half_extents: scale3(required_block_vec3(shape, "Dimensions")?, factor),
            convex_radius: 0.0,
        }),
        "bhkConvexVerticesShape" => {
            let vertices = vec4_array(shape.get_field("Vertices"))
                .ok_or_else(|| LegacyCreatureRagdollError::MissingField {
                    block: shape_id,
                    field: "Vertices".to_string(),
                })?
                .into_iter()
                .map(|value| scale3([value[0], value[1], value[2]], factor))
                .collect();
            let planes = vec4_array(shape.get_field("Normals"))
                .ok_or_else(|| LegacyCreatureRagdollError::MissingField {
                    block: shape_id,
                    field: "Normals".to_string(),
                })?
                .into_iter()
                .map(|value| [value[0], value[1], value[2], value[3] * factor])
                .collect();
            Ok(RagdollShapeIr::ConvexHull(ConvexHullIr {
                vertices,
                planes,
                convex_radius: optional_block_float(shape, "Radius").unwrap_or(0.0) * factor,
            }))
        }
        "bhkListShape" | "bhkConvexListShape" => {
            let child_ids = ref_array(shape.get_field("Sub Shapes"));
            if child_ids.is_empty() {
                return Err(LegacyCreatureRagdollError::UnsupportedCompoundShape {
                    body: body_id,
                    shape: format!("empty {}", shape.type_name),
                });
            }
            let filters = match shape.get_field("Filters") {
                Some(NifValue::Array(values)) => values,
                _ => {
                    return Err(LegacyCreatureRagdollError::MissingField {
                        block: shape_id,
                        field: "Filters".to_string(),
                    });
                }
            };
            if filters.len() != child_ids.len() || !filters.iter().all(zero_collision_filter) {
                return Err(LegacyCreatureRagdollError::UnsupportedCompoundShape {
                    body: body_id,
                    shape: format!("{} with nonzero child filters", shape.type_name),
                });
            }
            let mut children = Vec::with_capacity(child_ids.len());
            for child_id in child_ids {
                if child_id >= nif.blocks.len() {
                    return Err(LegacyCreatureRagdollError::InvalidReference {
                        block: shape_id,
                        field: "Sub Shapes".to_string(),
                        target: child_id as i32,
                    });
                }
                children.push(parse_shape_recursive(nif, body_id, child_id, units, visited)?);
            }
            Ok(RagdollShapeIr::Compound { children })
        }
        unsupported => Err(LegacyCreatureRagdollError::UnsupportedShape {
            body: body_id,
            shape: unsupported.to_string(),
        }),
    };
    visited.remove(&shape_id);
    parsed
}

fn constraint_frames_mut(kind: &mut ConstraintKindIr) -> (&mut QsTransformIr, &mut QsTransformIr) {
    match kind {
        ConstraintKindIr::LimitedHinge(LimitedHingeIr { frame_a, frame_b, .. })
        | ConstraintKindIr::Hinge(HingeIr { frame_a, frame_b })
        | ConstraintKindIr::Prismatic(PrismaticIr { frame_a, frame_b, .. })
        | ConstraintKindIr::Ragdoll(RagdollLimitsIr { frame_a, frame_b, .. })
        | ConstraintKindIr::Fixed { frame_a, frame_b } => (frame_a, frame_b),
        ConstraintKindIr::Breakable { inner, .. } | ConstraintKindIr::Malleable { inner, .. } => constraint_frames_mut(inner),
    }
}

fn zero_collision_filter(value: &NifValue) -> bool {
    let NifValue::Struct(fields) = value else {
        return false;
    };
    ["Layer", "Flags", "Group"].iter().all(|name| {
        struct_get(fields, name)
            .map(NifValue::as_i64)
            .is_some_and(|value| value == 0)
    })
}

fn parse_limited_hinge(block: &NifBlock, units: f32) -> Result<ConstraintKindIr, LegacyCreatureRagdollError> {
    let fields = required_struct(block, "Constraint")?;
    Ok(ConstraintKindIr::LimitedHinge(parse_limited_hinge_fields(
        block.block_id,
        fields,
        units,
    )?))
}

fn parse_limited_hinge_fields(
    block_id: usize,
    fields: &IndexMap<String, NifValue>,
    units: f32,
) -> Result<LimitedHingeIr, LegacyCreatureRagdollError> {
    Ok(LimitedHingeIr {
        frame_a: constraint_frame(
            block_id,
            "A",
            required_vec3(fields, "Axis A", block_id)?,
            required_vec3(fields, "Perp Axis In A1", block_id)?,
            required_vec3(fields, "Perp Axis In A2", block_id)?,
            required_vec3(fields, "Pivot A", block_id)?,
            units,
        )?,
        frame_b: constraint_frame(
            block_id,
            "B",
            required_vec3(fields, "Axis B", block_id)?,
            required_vec3(fields, "Perp Axis In B1", block_id)?,
            required_vec3(fields, "Perp Axis In B2", block_id)?,
            required_vec3(fields, "Pivot B", block_id)?,
            units,
        )?,
        min_angle: required_float(fields, "Min Angle", block_id)?,
        max_angle: required_float(fields, "Max Angle", block_id)?,
        max_friction_torque: required_float(fields, "Max Friction", block_id)?,
    })
}

fn parse_hinge(block: &NifBlock, units: f32) -> Result<ConstraintKindIr, LegacyCreatureRagdollError> {
    let fields = required_struct(block, "Constraint")?;
    parse_hinge_fields(block.block_id, fields, units)
}

fn parse_hinge_fields(
    block_id: usize,
    fields: &IndexMap<String, NifValue>,
    units: f32,
) -> Result<ConstraintKindIr, LegacyCreatureRagdollError> {
    Ok(ConstraintKindIr::Hinge(HingeIr {
        frame_a: constraint_frame(
            block_id,
            "A",
            required_vec3(fields, "Axis A", block_id)?,
            required_vec3(fields, "Perp Axis In A1", block_id)?,
            required_vec3(fields, "Perp Axis In A2", block_id)?,
            required_vec3(fields, "Pivot A", block_id)?,
            units,
        )?,
        frame_b: constraint_frame(
            block_id,
            "B",
            required_vec3(fields, "Axis B", block_id)?,
            required_vec3(fields, "Perp Axis In B1", block_id)?,
            required_vec3(fields, "Perp Axis In B2", block_id)?,
            required_vec3(fields, "Pivot B", block_id)?,
            units,
        )?,
    }))
}

fn parse_prismatic(block: &NifBlock, units: f32) -> Result<ConstraintKindIr, LegacyCreatureRagdollError> {
    let fields = required_struct(block, "Constraint")?;
    parse_prismatic_fields(block.block_id, fields, units)
}

fn parse_prismatic_fields(
    block_id: usize,
    fields: &IndexMap<String, NifValue>,
    units: f32,
) -> Result<ConstraintKindIr, LegacyCreatureRagdollError> {
    Ok(ConstraintKindIr::Prismatic(PrismaticIr {
        frame_a: constraint_frame(
            block_id,
            "A",
            required_vec3(fields, "Sliding A", block_id)?,
            required_vec3(fields, "Rotation A", block_id)?,
            required_vec3(fields, "Plane A", block_id)?,
            required_vec3(fields, "Pivot A", block_id)?,
            units,
        )?,
        frame_b: constraint_frame(
            block_id,
            "B",
            required_vec3(fields, "Sliding B", block_id)?,
            required_vec3(fields, "Rotation B", block_id)?,
            required_vec3(fields, "Plane B", block_id)?,
            required_vec3(fields, "Pivot B", block_id)?,
            units,
        )?,
        min_distance: required_float(fields, "Min Distance", block_id)?
            * units,
        max_distance: required_float(fields, "Max Distance", block_id)?
            * units,
        max_friction_force: required_float(fields, "Friction", block_id)?,
    }))
}

fn parse_breakable(block: &NifBlock, units: f32) -> Result<ConstraintKindIr, LegacyCreatureRagdollError> {
    let fields = required_struct(block, "Constraint Data")?;
    let constraint_type = struct_get(fields, "Type").map(NifValue::as_i64);
    let remove_when_broken = block.get_field("Remove When Broken").map(NifValue::as_i64);
    if constraint_type != Some(2) || remove_when_broken != Some(0) {
        return Err(LegacyCreatureRagdollError::UnsupportedConstraint {
            constraint: block.block_id,
            kind: "bhkBreakableConstraint semantics".to_string(),
        });
    }
    let limited_hinge = match struct_get(fields, "Limited Hinge") {
        Some(NifValue::Struct(fields)) => fields,
        _ => {
            return Err(LegacyCreatureRagdollError::MissingField {
                block: block.block_id,
                field: "Constraint Data.Limited Hinge".to_string(),
            });
        }
    };
    Ok(ConstraintKindIr::Breakable {
        inner: Box::new(ConstraintKindIr::LimitedHinge(parse_limited_hinge_fields(
            block.block_id,
            limited_hinge,
            units,
        )?)),
        threshold: required_block_float(block, "Threshold")?,
    })
}

fn parse_ragdoll_constraint(
    block: &NifBlock,
    units: f32,
) -> Result<ConstraintKindIr, LegacyCreatureRagdollError> {
    let fields = required_struct(block, "Constraint")?;
    parse_ragdoll_fields(block.block_id, fields, units)
}

fn complete_oblivion_constraint_axes(fields: &mut IndexMap<String, NifValue>, block_id: usize) -> Result<(), LegacyCreatureRagdollError> {
    for value in fields.values_mut() {
        if let NifValue::Struct(nested) = value { complete_oblivion_constraint_axes(nested, block_id)?; }
    }
    for (missing, left, right) in [("Motor A", "Twist A", "Plane A"), ("Motor B", "Twist B", "Plane B"),
        ("Perp Axis In B1", "Perp Axis In B2", "Axis B")] {
        if !fields.contains_key(missing) && fields.contains_key(left) && fields.contains_key(right) {
            let axis = cross(required_vec3(fields, left, block_id)?, required_vec3(fields, right, block_id)?);
            let mut value = IndexMap::new();
            for (name, component) in ["x", "y", "z"].into_iter().zip(axis) { value.insert(name.into(), NifValue::Float(f64::from(component))); }
            value.insert("w".into(), NifValue::Float(0.0));
            fields.insert(missing.into(), NifValue::Struct(value));
        }
    }
    Ok(())
}

fn parse_ragdoll_fields(
    block_id: usize,
    fields: &IndexMap<String, NifValue>,
    units: f32,
) -> Result<ConstraintKindIr, LegacyCreatureRagdollError> {
    Ok(ConstraintKindIr::Ragdoll(RagdollLimitsIr {
        frame_a: constraint_frame(
            block_id,
            "A",
            required_vec3(fields, "Twist A", block_id)?,
            required_vec3(fields, "Plane A", block_id)?,
            required_vec3(fields, "Motor A", block_id)?,
            required_vec3(fields, "Pivot A", block_id)?,
            units,
        )?,
        frame_b: constraint_frame(
            block_id,
            "B",
            required_vec3(fields, "Twist B", block_id)?,
            required_vec3(fields, "Plane B", block_id)?,
            required_vec3(fields, "Motor B", block_id)?,
            required_vec3(fields, "Pivot B", block_id)?,
            units,
        )?,
        cone_limit: required_float(fields, "Cone Max Angle", block_id)?,
        plane_min: required_float(fields, "Plane Min Angle", block_id)?,
        plane_max: required_float(fields, "Plane Max Angle", block_id)?,
        twist_min: required_float(fields, "Twist Min Angle", block_id)?,
        twist_max: required_float(fields, "Twist Max Angle", block_id)?,
        max_friction_torque: required_float(fields, "Max Friction", block_id)?,
    }))
}

fn parse_malleable(block: &NifBlock, units: f32) -> Result<ConstraintKindIr, LegacyCreatureRagdollError> {
    let fields = required_struct(block, "Constraint")?;
    let constraint_type = struct_get(fields, "Type").map(NifValue::as_i64);
    let name = match constraint_type {
        Some(1) => "Hinge",
        Some(2) => "Limited Hinge",
        Some(6) => "Prismatic",
        Some(7) => "Ragdoll",
        _ => return Err(LegacyCreatureRagdollError::UnsupportedConstraint {
            constraint: block.block_id,
            kind: format!("bhkMalleableConstraint inner type {constraint_type:?}"),
        }),
    };
    let Some(NifValue::Struct(inner)) = struct_get(fields, name) else {
        return Err(LegacyCreatureRagdollError::MissingField {
            block: block.block_id,
            field: format!("Constraint.{name}"),
        });
    };
    let inner = match constraint_type {
        Some(1) => parse_hinge_fields(block.block_id, inner, units)?,
        Some(2) => ConstraintKindIr::LimitedHinge(parse_limited_hinge_fields(block.block_id, inner, units)?),
        Some(6) => parse_prismatic_fields(block.block_id, inner, units)?,
        Some(7) => parse_ragdoll_fields(block.block_id, inner, units)?,
        _ => unreachable!(),
    };
    Ok(ConstraintKindIr::Malleable {
        inner: Box::new(inner),
        strength: required_float(fields, "Strength", block.block_id)?,
    })
}

fn constraint_frame(
    constraint: usize,
    frame: &str,
    axis: [f32; 3],
    perpendicular: [f32; 3],
    source_third: [f32; 3],
    pivot: [f32; 3],
    units: f32,
) -> Result<QsTransformIr, LegacyCreatureRagdollError> {
    let x =
        normalize3(axis).ok_or_else(|| LegacyCreatureRagdollError::DegenerateConstraintFrame {
            constraint,
            frame: frame.to_string(),
        })?;
    let projected = sub(perpendicular, scale3(x, dot(x, perpendicular)));
    let mut y = normalize3(projected).ok_or_else(|| {
        LegacyCreatureRagdollError::DegenerateConstraintFrame {
            constraint,
            frame: frame.to_string(),
        }
    })?;
    let mut z = normalize3(cross(x, y)).ok_or_else(|| {
        LegacyCreatureRagdollError::DegenerateConstraintFrame {
            constraint,
            frame: frame.to_string(),
        }
    })?;
    if dot(z, source_third) < 0.0 {
        y = scale3(y, -1.0);
        z = scale3(z, -1.0);
    }
    let matrix = [[x[0], y[0], z[0]], [x[1], y[1], z[1]], [x[2], y[2], z[2]]];
    Ok(QsTransformIr {
        translation: scale3(pivot, units),
        rotation: quaternion_from_matrix(matrix),
        scale: [1.0; 3],
    })
}

fn node_local_transform(block: &NifBlock) -> Result<Transform, LegacyCreatureRagdollError> {
    let translation = block
        .get_field("Translation")
        .and_then(vec3)
        .unwrap_or([0.0; 3]);
    let matrix = block.get_field("Rotation").and_then(matrix33).unwrap_or([
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
    ]);
    let scale = block.get_field("Scale").and_then(float).unwrap_or(1.0);
    finite_transform(
        block.block_id,
        translation,
        quaternion_from_matrix(matrix),
        scale,
    )
}

fn body_local_transform(block: &NifBlock, units: f32) -> Result<Transform, LegacyCreatureRagdollError> {
    let info = required_struct(block, "Rigid Body Info")?;
    let translation = scale3(
        required_vec3(info, "Translation", block.block_id)?,
        units,
    );
    let rotation = struct_get(info, "Rotation")
        .and_then(quaternion)
        .and_then(normalize_quaternion)
        .ok_or_else(|| LegacyCreatureRagdollError::InvalidValue {
            path: format!(
                "blocks[{}].Rigid Body Info.Rotation",
                block.block_id
            ),
        })?;
    finite_transform(block.block_id, translation, rotation, 1.0)
}

fn finite_transform(
    block: usize,
    translation: [f32; 3],
    rotation: [f32; 4],
    scale: f32,
) -> Result<Transform, LegacyCreatureRagdollError> {
    if translation
        .iter()
        .chain(rotation.iter())
        .any(|value| !value.is_finite())
        || !scale.is_finite()
        || scale <= 0.0
    {
        return Err(LegacyCreatureRagdollError::InvalidValue {
            path: format!("blocks[{block}].transform"),
        });
    }
    Ok(Transform {
        translation,
        rotation,
        scale,
    })
}

/// The part number in the low five bits of a legacy `bhkRigidBody` filter's "Flags and Part Number" byte.
fn source_biped_part(body: &NifBlock) -> Option<u32> {
    match body.get_field("Havok Filter") {
        Some(NifValue::Struct(filter)) => struct_get(filter, "Flags").and_then(float).map(|flags| flags as u32 & 0x1F),
        _ => None,
    }
}

fn hkp_group_filter_info(body_id: u32, parent_id: u32) -> u32 {
    (body_id << 5) | (parent_id << 10) | (1 << 16)
}

fn source_name(nif: &NifFile) -> String {
    nif.path
        .as_deref()
        .and_then(|path| path.parent())
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("LegacyCreature")
        .to_string()
}

fn bone_name(block: &NifBlock) -> Result<String, LegacyCreatureRagdollError> {
    match block.get_field("Name") {
        Some(NifValue::String(name)) if !name.is_empty() => Ok(name.clone()),
        _ => Err(LegacyCreatureRagdollError::InvalidBoneName {
            node: block.block_id,
        }),
    }
}

fn required_ref(
    nif: &NifFile,
    block: &NifBlock,
    field: &str,
) -> Result<usize, LegacyCreatureRagdollError> {
    let raw = block.get_field(field).and_then(reference).ok_or_else(|| {
        LegacyCreatureRagdollError::MissingField {
            block: block.block_id,
            field: field.to_string(),
        }
    })?;
    if raw < 0 || raw as usize >= nif.blocks.len() {
        return Err(LegacyCreatureRagdollError::InvalidReference {
            block: block.block_id,
            field: field.to_string(),
            target: raw,
        });
    }
    Ok(raw as usize)
}

fn required_struct<'a>(
    block: &'a NifBlock,
    field: &str,
) -> Result<&'a IndexMap<String, NifValue>, LegacyCreatureRagdollError> {
    match block.get_field(field) {
        Some(NifValue::Struct(fields)) => Ok(fields),
        _ => Err(LegacyCreatureRagdollError::MissingField {
            block: block.block_id,
            field: field.to_string(),
        }),
    }
}

fn required_float(
    fields: &IndexMap<String, NifValue>,
    field: &str,
    block: usize,
) -> Result<f32, LegacyCreatureRagdollError> {
    struct_get(fields, field)
        .and_then(float)
        .filter(|value| value.is_finite())
        .ok_or_else(|| LegacyCreatureRagdollError::InvalidValue {
            path: format!("blocks[{block}].{field}"),
        })
}

fn required_vec3(
    fields: &IndexMap<String, NifValue>,
    field: &str,
    block: usize,
) -> Result<[f32; 3], LegacyCreatureRagdollError> {
    struct_get(fields, field)
        .and_then(vec3)
        .filter(|value| value.iter().all(|component| component.is_finite()))
        .ok_or_else(|| LegacyCreatureRagdollError::InvalidValue {
            path: format!("blocks[{block}].{field}"),
        })
}

fn required_matrix33(
    fields: &IndexMap<String, NifValue>,
    field: &str,
    block: usize,
) -> Result<[[f32; 3]; 3], LegacyCreatureRagdollError> {
    struct_get(fields, field)
        .and_then(matrix33)
        .filter(|value| {
            value
                .iter()
                .flatten()
                .all(|component| component.is_finite())
        })
        .ok_or_else(|| LegacyCreatureRagdollError::InvalidValue {
            path: format!("blocks[{block}].{field}"),
        })
}

fn required_block_float(block: &NifBlock, field: &str) -> Result<f32, LegacyCreatureRagdollError> {
    optional_block_float(block, field).ok_or_else(|| LegacyCreatureRagdollError::InvalidValue {
        path: format!("blocks[{}].{field}", block.block_id),
    })
}

fn optional_block_float(block: &NifBlock, field: &str) -> Option<f32> {
    block
        .get_field(field)
        .and_then(float)
        .filter(|value| value.is_finite())
}

fn required_block_vec3(
    block: &NifBlock,
    field: &str,
) -> Result<[f32; 3], LegacyCreatureRagdollError> {
    block
        .get_field(field)
        .and_then(vec3)
        .filter(|value| value.iter().all(|component| component.is_finite()))
        .ok_or_else(|| LegacyCreatureRagdollError::InvalidValue {
            path: format!("blocks[{}].{field}", block.block_id),
        })
}

fn struct_get<'a>(fields: &'a IndexMap<String, NifValue>, name: &str) -> Option<&'a NifValue> {
    fields.get(name).or_else(|| {
        fields
            .iter()
            .find(|(key, _)| key.split(':').next() == Some(name))
            .map(|(_, value)| value)
    })
}

fn struct_ref(fields: &IndexMap<String, NifValue>, name: &str) -> Option<usize> {
    let value = struct_get(fields, name).and_then(reference)?;
    (value >= 0).then_some(value as usize)
}

fn ref_array(value: Option<&NifValue>) -> Vec<usize> {
    match value {
        Some(NifValue::Array(values)) => values
            .iter()
            .filter_map(reference)
            .filter(|value| *value >= 0)
            .map(|value| value as usize)
            .collect(),
        _ => Vec::new(),
    }
}

fn reference(value: &NifValue) -> Option<i32> {
    match value {
        NifValue::Ref(value) => Some(*value),
        NifValue::Int(value) => i32::try_from(*value).ok(),
        NifValue::UInt(value) => i32::try_from(*value).ok(),
        _ => None,
    }
}

fn float(value: &NifValue) -> Option<f32> {
    match value {
        NifValue::Float(value) => Some(*value as f32),
        NifValue::Int(value) => Some(*value as f32),
        NifValue::UInt(value) => Some(*value as f32),
        _ => None,
    }
}

fn vec3(value: &NifValue) -> Option<[f32; 3]> {
    match value {
        NifValue::Vec3(value) => Some(*value),
        NifValue::Vec4(value) | NifValue::Color4(value) => Some([value[0], value[1], value[2]]),
        NifValue::Struct(fields) => Some([
            float(struct_get(fields, "x")?)?,
            float(struct_get(fields, "y")?)?,
            float(struct_get(fields, "z")?)?,
        ]),
        _ => None,
    }
}

fn quaternion(value: &NifValue) -> Option<[f32; 4]> {
    match value {
        NifValue::Quaternion(value) | NifValue::Vec4(value) => Some(*value),
        NifValue::Struct(fields) => Some([
            float(struct_get(fields, "x")?)?,
            float(struct_get(fields, "y")?)?,
            float(struct_get(fields, "z")?)?,
            float(struct_get(fields, "w")?)?,
        ]),
        _ => None,
    }
}

fn matrix33(value: &NifValue) -> Option<[[f32; 3]; 3]> {
    match value {
        NifValue::Matrix33(value) => Some(*value),
        NifValue::Struct(fields) => Some([
            [
                float(struct_get(fields, "m11")?)?,
                float(struct_get(fields, "m21")?)?,
                float(struct_get(fields, "m31")?)?,
            ],
            [
                float(struct_get(fields, "m12")?)?,
                float(struct_get(fields, "m22")?)?,
                float(struct_get(fields, "m32")?)?,
            ],
            [
                float(struct_get(fields, "m13")?)?,
                float(struct_get(fields, "m23")?)?,
                float(struct_get(fields, "m33")?)?,
            ],
        ]),
        _ => None,
    }
}

fn vec4_array(value: Option<&NifValue>) -> Option<Vec<[f32; 4]>> {
    let NifValue::Array(values) = value? else {
        return None;
    };
    values.iter().map(vec4).collect()
}

fn vec4(value: &NifValue) -> Option<[f32; 4]> {
    match value {
        NifValue::Vec4(value) | NifValue::Color4(value) | NifValue::Quaternion(value) => {
            Some(*value)
        }
        NifValue::Struct(fields) => Some([
            float(struct_get(fields, "x")?)?,
            float(struct_get(fields, "y")?)?,
            float(struct_get(fields, "z")?)?,
            float(struct_get(fields, "w")?)?,
        ]),
        _ => None,
    }
}

fn quaternion_from_matrix(matrix: [[f32; 3]; 3]) -> [f32; 4] {
    let trace = matrix[0][0] + matrix[1][1] + matrix[2][2];
    let result = if trace > 0.0 {
        let scale = (trace + 1.0).sqrt() * 2.0;
        [
            (matrix[2][1] - matrix[1][2]) / scale,
            (matrix[0][2] - matrix[2][0]) / scale,
            (matrix[1][0] - matrix[0][1]) / scale,
            0.25 * scale,
        ]
    } else if matrix[0][0] > matrix[1][1] && matrix[0][0] > matrix[2][2] {
        let scale = (1.0 + matrix[0][0] - matrix[1][1] - matrix[2][2]).sqrt() * 2.0;
        [
            0.25 * scale,
            (matrix[0][1] + matrix[1][0]) / scale,
            (matrix[0][2] + matrix[2][0]) / scale,
            (matrix[2][1] - matrix[1][2]) / scale,
        ]
    } else if matrix[1][1] > matrix[2][2] {
        let scale = (1.0 + matrix[1][1] - matrix[0][0] - matrix[2][2]).sqrt() * 2.0;
        [
            (matrix[0][1] + matrix[1][0]) / scale,
            0.25 * scale,
            (matrix[1][2] + matrix[2][1]) / scale,
            (matrix[0][2] - matrix[2][0]) / scale,
        ]
    } else {
        let scale = (1.0 + matrix[2][2] - matrix[0][0] - matrix[1][1]).sqrt() * 2.0;
        [
            (matrix[0][2] + matrix[2][0]) / scale,
            (matrix[1][2] + matrix[2][1]) / scale,
            0.25 * scale,
            (matrix[1][0] - matrix[0][1]) / scale,
        ]
    };
    normalize_quaternion(result).unwrap_or([0.0, 0.0, 0.0, 1.0])
}

fn normalize_quaternion(value: [f32; 4]) -> Option<[f32; 4]> {
    let length = value
        .iter()
        .map(|component| component * component)
        .sum::<f32>()
        .sqrt();
    (length.is_finite() && length > f32::EPSILON).then(|| value.map(|component| component / length))
}

fn quat_mul(left: [f32; 4], right: [f32; 4]) -> [f32; 4] {
    [
        left[3] * right[0] + left[0] * right[3] + left[1] * right[2] - left[2] * right[1],
        left[3] * right[1] - left[0] * right[2] + left[1] * right[3] + left[2] * right[0],
        left[3] * right[2] + left[0] * right[1] - left[1] * right[0] + left[2] * right[3],
        left[3] * right[3] - left[0] * right[0] - left[1] * right[1] - left[2] * right[2],
    ]
}

fn quat_conjugate(value: [f32; 4]) -> [f32; 4] {
    [-value[0], -value[1], -value[2], value[3]]
}

fn rotate(quaternion: [f32; 4], point: [f32; 3]) -> [f32; 3] {
    let vector = [quaternion[0], quaternion[1], quaternion[2]];
    let uv = cross(vector, point);
    let uuv = cross(vector, uv);
    add(
        point,
        add(scale3(uv, 2.0 * quaternion[3]), scale3(uuv, 2.0)),
    )
}

fn add(left: [f32; 3], right: [f32; 3]) -> [f32; 3] {
    [left[0] + right[0], left[1] + right[1], left[2] + right[2]]
}

fn sub(left: [f32; 3], right: [f32; 3]) -> [f32; 3] {
    [left[0] - right[0], left[1] - right[1], left[2] - right[2]]
}

fn scale3(value: [f32; 3], scale: f32) -> [f32; 3] {
    [value[0] * scale, value[1] * scale, value[2] * scale]
}

fn dot(left: [f32; 3], right: [f32; 3]) -> f32 {
    left[0] * right[0] + left[1] * right[1] + left[2] * right[2]
}

fn normalize3(value: [f32; 3]) -> Option<[f32; 3]> {
    let length = dot(value, value).sqrt();
    (length.is_finite() && length > f32::EPSILON).then(|| scale3(value, length.recip()))
}

/// Every Skyrim or FO3/FNV prop constraint link as (source rigid body A, source rigid body B, FO4 constraint). Frames are
/// in FO4 Havok units and sit in each body's node frame (a bhkRigidBodyT offset is folded in). Ball-and-socket links
/// become ragdoll constraints with no limits.
pub(crate) fn skyrim_prop_constraints(
    nif: &NifFile,
    units: f32,
) -> Result<Vec<(usize, usize, ConstraintKindIr)>, LegacyCreatureRagdollError> {
    let entities = |info: &IndexMap<String, NifValue>, block: usize| {
        match (struct_ref(info, "Entity A"), struct_ref(info, "Entity B")) {
            (Some(a), Some(b)) => Ok((a, b)),
            _ => Err(LegacyCreatureRagdollError::MissingField { block, field: "Constraint Info.Entity A/B".into() }),
        }
    };
    let mut links = Vec::new();
    for block in &nif.blocks {
        let id = block.block_id;
        match block.type_name.as_str() {
            "bhkBallSocketConstraintChain" => {
                let info = required_struct(block, "Constraint Chain Info")?;
                let chained = ref_array(struct_get(info, "Chained Entities"));
                let Some(NifValue::Array(pivots)) = block.get_field("Pivots") else {
                    return Err(LegacyCreatureRagdollError::MissingField { block: id, field: "Pivots".into() });
                };
                if pivots.len() + 1 != chained.len() {
                    return Err(LegacyCreatureRagdollError::InvalidValue { path: format!("blocks[{id}].Pivots") });
                }
                for (link, pivot) in pivots.iter().enumerate() {
                    let NifValue::Struct(fields) = pivot else {
                        return Err(LegacyCreatureRagdollError::InvalidValue { path: format!("blocks[{id}].Pivots[{link}]") });
                    };
                    links.push((chained[link], chained[link + 1], free_ball_socket(fields, id, units)?));
                }
            }
            "bhkBallAndSocketConstraint" => {
                let (a, b) = entities(required_struct(block, "Constraint Info")?, id)?;
                links.push((a, b, free_ball_socket(required_struct(block, "Constraint")?, id, units)?));
            }
            "bhkBreakableConstraint" => {
                let (a, b) = entities(required_struct(block, "Constraint Info")?, id)?;
                let data = required_struct(block, "Constraint Data")?;
                let kind = match (struct_get(data, "Type").map(NifValue::as_i64), struct_get(data, "Ball and Socket")) {
                    (Some(0), Some(NifValue::Struct(fields))) => ConstraintKindIr::Breakable {
                        inner: Box::new(free_ball_socket(fields, id, units)?),
                        threshold: required_block_float(block, "Threshold")?,
                    },
                    _ => parse_breakable(block, units)?,
                };
                links.push((a, b, kind));
            }
            "bhkLimitedHingeConstraint" | "bhkHingeConstraint" | "bhkPrismaticConstraint" | "bhkMalleableConstraint"
            | "bhkRagdollConstraint" => {
                let (a, b) = entities(required_struct(block, "Constraint Info")?, id)?;
                let kind = match block.type_name.as_str() {
                    "bhkLimitedHingeConstraint" => parse_limited_hinge(block, units)?,
                    "bhkHingeConstraint" => parse_hinge(block, units)?,
                    "bhkPrismaticConstraint" => parse_prismatic(block, units)?,
                    "bhkMalleableConstraint" => parse_malleable(block, units)?,
                    _ => parse_ragdoll_constraint(block, units)?,
                };
                links.push((a, b, kind));
            }
            name if name.contains("Constraint") => {
                return Err(LegacyCreatureRagdollError::UnsupportedConstraint { constraint: id, kind: name.to_string() });
            }
            _ => {}
        }
    }
    for (a, b, kind) in &mut links {
        let (frame_a, frame_b) = constraint_frames_mut(kind);
        for (body, frame) in [(*a, frame_a), (*b, frame_b)] {
            let body = nif.blocks.get(body).ok_or(LegacyCreatureRagdollError::InvalidReference {
                block: body,
                field: "Entity".into(),
                target: body as i32,
            })?;
            if body.type_name == "bhkRigidBodyT" {
                *frame = body_local_transform(body, units)?.combine(Transform::from_qs(frame)).qs();
            }
        }
    }
    Ok(links)
}

fn free_ball_socket(
    fields: &IndexMap<String, NifValue>,
    block: usize,
    units: f32,
) -> Result<ConstraintKindIr, LegacyCreatureRagdollError> {
    let frame = |name: &str| -> Result<QsTransformIr, LegacyCreatureRagdollError> {
        Ok(QsTransformIr { translation: scale3(required_vec3(fields, name, block)?, units), rotation: [0.0, 0.0, 0.0, 1.0], scale: [1.0; 3] })
    };
    use std::f32::consts::{FRAC_PI_2, PI};
    Ok(ConstraintKindIr::Ragdoll(RagdollLimitsIr {
        frame_a: frame("Pivot A")?,
        frame_b: frame("Pivot B")?,
        cone_limit: PI,
        plane_min: -FRAC_PI_2,
        plane_max: FRAC_PI_2,
        twist_min: -PI,
        twist_max: PI,
        max_friction_torque: 0.0,
    }))
}

/// A node's scene-root transform in game units, as (translation, rotation quaternion, uniform scale).
pub(crate) fn node_world_transform(nif: &NifFile, node: usize) -> Result<([f32; 3], [f32; 4], f32), LegacyCreatureRagdollError> {
    let parents = nif.parent_map();
    let mut chain = vec![node];
    while let Some(parent) = parents.get(chain.last().unwrap()).copied() {
        if chain.contains(&parent) {
            return Err(LegacyCreatureRagdollError::NodeCycle { node: parent });
        }
        chain.push(parent);
    }
    let mut world = Transform::identity();
    for id in chain.into_iter().rev() {
        world = world.combine(node_local_transform(&nif.blocks[id])?);
    }
    Ok((world.translation, world.rotation, world.scale))
}

#[cfg(test)]
mod malleable_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn duplicate_leaf_fixture() -> (NifFile, usize, HashSet<usize>) {
        let mut nif = NifFile::new("fnv");
        nif.blocks[0].set_field("Name", NifValue::String("Root".to_string()));
        let mut children = Vec::new();
        for (kind, name) in [
            ("NiNode", "Bip01 Head"),
            ("NiNode", "Bip01 Head"),
            ("BSValueNode", "AddOnNode35"),
            ("BSValueNode", "AddOnNode35"),
        ] {
            let node = nif.add_block(kind, None);
            nif.blocks[node].set_field("Name", NifValue::String(name.to_string()));
            children.push(node);
        }
        nif.blocks[0].set_field("Children", NifValue::Array(
            children.iter().map(|node| NifValue::Ref(*node as i32)).collect(),
        ));
        let alias = children[1];
        let nodes = (0..nif.blocks.len()).collect();
        (nif, alias, nodes)
    }

    #[test]
    fn ragdoll_animation_skeleton_coalesces_exact_leaf_aliases_and_excludes_addon_nodes() {
        let (nif, alias, nodes) = duplicate_leaf_fixture();
        let (skeleton, world) = animation_skeleton(
            &nif, 0, &nodes, &HashMap::from([(999, alias)]), &HashSet::from([999]), false,
        ).unwrap();
        assert_eq!(skeleton.bones.len(), 2);
        assert_eq!(skeleton.bones[1].name, "Bip01 Head");
        assert!(world.contains_key(&alias));
    }

    #[test]
    fn oblivion_constraint_axes_complete_the_older_havok_frames() {
        let mut fields = IndexMap::new();
        for (name, vector) in [("Twist A", [1.0, 0.0, 0.0]), ("Plane A", [0.0, 1.0, 0.0]),
            ("Perp Axis In B2", [0.0, 0.0, 1.0]), ("Axis B", [1.0, 0.0, 0.0])] {
            fields.insert(name.into(), NifValue::Vec3(vector));
        }
        complete_oblivion_constraint_axes(&mut fields, 0).unwrap();
        assert_eq!(required_vec3(&fields, "Motor A", 0).unwrap(), [0.0, 0.0, 1.0]);
        assert_eq!(required_vec3(&fields, "Perp Axis In B1", 0).unwrap(), [0.0, 1.0, 0.0]);
        fields.insert("Motor A".into(), NifValue::Vec3([0.0, 0.0, -1.0]));
        complete_oblivion_constraint_axes(&mut fields, 0).unwrap();
        assert_eq!(required_vec3(&fields, "Motor A", 0).unwrap(), [0.0, 0.0, -1.0]);
    }

    #[test]
    fn saved_controller_is_a_sibling_of_the_existing_skeleton_root() {
        let mut nif = NifFile::new("fo4");
        let skeleton = nif.add_block("NiNode", None);
        nif.blocks[skeleton].set_field("Name", NifValue::String("Root".into()));
        nif.blocks[0].set_field("Children", NifValue::Array(vec![NifValue::Ref(skeleton as i32)]));
        nif.blocks[0].set_field("Num Children", NifValue::UInt(1));
        install_fo4_creature_controller_collision(&mut nif, 2.0, 0.5, [0.0, 0.0, 1.0]).unwrap();

        let saved = NifFile::from_bytes(&nif.to_bytes().unwrap(), None).unwrap();
        let controller = unique_named_node(&saved, "CharacterController").unwrap();
        assert_eq!(saved.blocks[0].get_field("Children"), Some(&NifValue::Array(vec![
            NifValue::Ref(skeleton as i32), NifValue::Ref(controller as i32),
        ])));
        let collision = saved.blocks[controller].get_field("Collision Object").and_then(reference).unwrap();
        assert_eq!(saved.blocks[collision as usize].type_name, "bhkNPCollisionObject");
    }

    #[test]
    fn controller_capsule_is_a_vanilla_layer_30_character_controller_body() {
        let mut nif = NifFile::new("fo4");
        nif.blocks[0].set_field("Children", NifValue::Array(Vec::new()));
        install_fo4_creature_controller_collision(&mut nif, 2.0, 0.5, [0.0, 0.0, 1.0]).unwrap();
        let system = nif.blocks.iter().find(|block| block.type_name == "bhkPhysicsSystem").unwrap();
        let Some(NifValue::Struct(fields)) = system.get_field("Binary Data") else { panic!("no blob") };
        let Some(NifValue::Bytes(blob)) = fields.get("Data") else { panic!("no blob bytes") };
        let file = havok_native::hkx::HkxFile::read(blob).unwrap();
        let body = file.objects().iter().flat_map(|object| &object.members).find(|member| member.name == "bodyCinfos")
            .and_then(|member| match &member.value { HkxValue::Array(bodies) => bodies.first(), _ => None })
            .and_then(|body| body.as_object_members()).unwrap();
        let value = |name: &str| match &body.iter().find(|member| member.name == name).unwrap().value {
            HkxValue::U32(v) => *v,
            HkxValue::I32(v) => *v as u32,
            other => panic!("{name} {other:?}"),
        };
        assert_eq!((value("collisionFilterInfo"), value("flags")), (30, 0x10));
    }

    #[test]
    fn saved_controller_supports_foot_and_center_origins() {
        for radius in [0.5, 1.0] {
            for bottom in [-1.0, 0.0, -0.25] {
                let mut nif = NifFile::new("fo4");
                nif.blocks[0].set_field("Children", NifValue::Array(Vec::new()));
                install_fo4_creature_controller_with_origin(&mut nif, 2.0, radius, [0.0, 2.0, 0.0], bottom + 1.0).unwrap();
                let saved = NifFile::from_bytes(&nif.to_bytes().unwrap(), None).unwrap();
                let node = unique_named_node(&saved, "CharacterController").unwrap();
                assert_eq!(node_local_transform(&saved.blocks[node]).unwrap().translation, [0.0; 3]);
                let system = saved.blocks.iter().find(|block| block.type_name == "bhkPhysicsSystem").unwrap();
                let blob = crate::cloth::byte_array_to_bytes(system.get_field("Binary Data").unwrap()).unwrap();
                let file = havok_native::hkx::HkxFile::read(&blob).unwrap();
                let shape = file.objects().iter().find(|object| object.class_name.ends_with("Shape")).unwrap();
                assert!(bottom == -1.0 || shape.class_name == "hknpCapsuleShape", "{} off the origin", shape.class_name);
                let value = |name: &str| &shape.members.iter().find(|member| member.name == name).unwrap().value;
                let HkxValue::F32(rounding) = value("convexRadius") else { panic!("no radius") };
                let HkxValue::Array(vertices) = value("vertices") else { panic!("no hull") };
                let (low, high) = vertices.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(low, high), vertex| {
                    let HkxValue::F32List(v) = vertex else { panic!("no vertex") };
                    (low.min(v[1] - rounding), high.max(v[1] + rounding))
                });
                assert!((low - bottom).abs() < 1e-6 && (high - (bottom + 2.0)).abs() < 1e-6, "{low}..{high}");
            }
        }
    }

    #[test]
    fn installed_ragdoll_sets_bsx_havok_bit() {
        let mut nif = NifFile::new("fo4");
        let bsx = nif.add_block("BSXFlags", None);
        nif.blocks[bsx].set_field("Name", NifValue::String("BSX".to_string()));
        nif.blocks[bsx].set_field("Integer Data", NifValue::UInt(196));
        nif.blocks[0].set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(bsx as i32)]));
        nif.blocks[0].set_field("Num Extra Data List", NifValue::UInt(1));
        let mut children = Vec::new();
        for name in ["Pelvis", "Spine"] {
            let node = nif.add_block("NiNode", None);
            nif.blocks[node].set_field("Name", NifValue::String(name.to_string()));
            children.push(NifValue::Ref(node as i32));
        }
        nif.blocks[0].set_field("Children", NifValue::Array(children));
        let identity = QsTransformIr { translation: [0.0; 3], rotation: [0.0, 0.0, 0.0, 1.0], scale: [1.0; 3] };
        let bone = |name: &str, parent| RigBoneIr { name: name.to_string(), parent, reference_pose: identity.clone(), lock_translation: false };
        let skeleton = |name: &str| RigSkeletonIr { name: name.to_string(), bones: vec![bone("Pelvis", None), bone("Spine", Some(0))] };
        let body = |name: &str| RigidBodyIr {
            name: format!("{name}_body"),
            ragdoll_bone: name.to_string(),
            shape: RagdollShapeIr::Box { half_extents: [5.0; 3], convex_radius: 0.0 },
            world_from_body: identity.clone(),
            mass_properties: MassPropertiesIr { mass: 5.0, center_of_mass: [0.0; 3], inertia_diagonal: [1.0; 3] },
            friction: 0.5,
            restitution: 0.0,
            linear_damping: 0.1,
            angular_damping: 0.1,
            collision_filter_info: 0,
            biped_part: None,
        };
        let ir = CreatureRagdollIr {
            name: "Test".to_string(),
            animation_skeleton: skeleton("Anim"),
            ragdoll_skeleton: skeleton("Ragdoll"),
            bodies: vec![body("Pelvis"), body("Spine")],
            constraints: vec![ConstraintIr {
                name: "c".to_string(),
                body_a: "Pelvis_body".to_string(),
                body_b: "Spine_body".to_string(),
                kind: ConstraintKindIr::Hinge(HingeIr { frame_a: identity.clone(), frame_b: identity.clone() }),
            }],
            mappings: ["Pelvis", "Spine"]
                .map(|name| BoneMappingIr { ragdoll_bone: name.to_string(), animation_bone: name.to_string(), ragdoll_from_animation: identity.clone() })
                .into(),
        };
        let ir = havok_native::convert::creature_ragdoll::lower_primitive_shapes_to_fo4_convex_hulls(&ir, 8).unwrap();
        assert_eq!(install_fo4_creature_ragdoll_collision(&mut nif, &ir).unwrap(), 2);
        assert!(matches!(nif.blocks[bsx].get_field("Integer Data"), Some(NifValue::UInt(198))));
    }

    #[test]
    fn rigid_body_t_offsets_move_into_the_shape_so_bodies_sit_on_their_bones() {
        let Some(extracted) = std::env::var_os("FNV_EXTRACTED_DIR") else {
            return;
        };
        let nif = NifFile::load(std::path::Path::new(&extracted).join("meshes/creatures/sentrybot/skeleton.nif")).unwrap();
        let ir = extract_fnv_fo3_creature_ragdoll(&nif).unwrap();
        for mapping in &ir.mappings {
            assert!(mapping.ragdoll_from_animation.translation.iter().all(|v| v.abs() < 1e-3), "{} body off its bone", mapping.animation_bone);
        }
        let head = ir.bodies.iter().find(|body| body.ragdoll_bone == "Bip01 Head").unwrap();
        let RagdollShapeIr::Sphere { center, .. } = head.shape else { panic!("head shape {:?}", head.shape) };
        assert!((center[0].powi(2) + center[1].powi(2) + center[2].powi(2)).sqrt() > 10.0, "head offset {center:?}");
    }

    /// A NIF rotation's rows are the rotated basis vectors: m11..m13 = (0, 1, 0) turns the parent's +x onto +y.
    #[test]
    fn node_world_transform_rotates_children_by_the_nif_row_basis() {
        let mut nif = NifFile::new("fnv");
        let child = nif.add_block("NiNode", None);
        nif.blocks[child].set_field("Translation", NifValue::Vec3([10.0, 0.0, 0.0]));
        let rotation = [("m12", 1.0), ("m21", -1.0), ("m33", 1.0), ("m11", 0.0), ("m13", 0.0), ("m22", 0.0), ("m23", 0.0), ("m31", 0.0), ("m32", 0.0)];
        nif.blocks[0].set_field("Rotation", NifValue::Struct(rotation.map(|(k, v)| (k.to_string(), NifValue::Float(v))).into_iter().collect()));
        nif.blocks[0].set_field("Translation", NifValue::Vec3([1.0, 2.0, 3.0]));
        nif.blocks[0].set_field("Children", NifValue::Array(vec![NifValue::Ref(child as i32)]));
        let (translation, _, _) = node_world_transform(&nif, child).unwrap();
        assert!(sub(translation, [1.0, 12.0, 3.0]).iter().all(|v| v.abs() < 1e-4), "{translation:?}");
    }

    /// Every joint's two frames meet and the head body sits on the source head. The 1.3-unit slack is the source spine sitting
    /// that far from the pose its ragdoll was authored in.
    #[test]
    fn fo3_super_mutant_ragdoll_joints_meet_on_the_source_skeleton() {
        let Some(extracted) = std::env::var_os("FO3_EXTRACTED_DIR") else {
            return;
        };
        let nif = NifFile::load(std::path::Path::new(&extracted).join("meshes/creatures/smspinebreaker/skeleton.nif")).unwrap();
        let ir = extract_fnv_fo3_creature_ragdoll(&nif).unwrap();
        let world = |name: &str| Transform::from_qs(&ir.bodies.iter().find(|body| body.name == name).unwrap().world_from_body);
        for constraint in &ir.constraints {
            let mut kind = constraint.kind.clone();
            let (frame_a, frame_b) = constraint_frames_mut(&mut kind);
            let gap = sub(world(&constraint.body_a).apply(frame_a.translation), world(&constraint.body_b).apply(frame_b.translation));
            assert!(gap.iter().all(|v| v.abs() < 1.5), "{}: pivots {gap:?} game units apart", constraint.name);
        }
        let head = world("Bip01 Head_body").translation;
        assert!(sub(head, [0.0, 8.4, 154.7]).iter().all(|v| v.abs() < 1.5), "head body at {head:?}");
    }
}
