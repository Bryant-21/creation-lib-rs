use havok_native::math::cross;
use std::collections::HashSet;

use havok_native::collision::BuildOptions;
use havok_native::collision::compound::{CompoundChild, CompoundChildKind};
use havok_native::collision::multi_body::{
    BodyMeta, BodyMotionType, MultiBodyShape, build_fo4_multi_body_collision,
};

use crate::legacy_stairs::{ChildMaterials, LegacyMaterial, SplitBody};
use crate::model::{NifBlock, NifFile, NifValue};
use crate::operations::nif_file_ext::Transform;

const FO4_STATIC_LAYER: u8 = 1;
const FO4_ANIMSTATIC_LAYER: u8 = 2;
const SOURCE_TRAP_LAYER: u8 = 14;
const SOURCE_BOX_MOTION: u64 = 4;
const SOURCE_FIXED_MOTION: u64 = 7;
const SOURCE_BOX_STABILIZED_MOTION: u64 = 5;
const SOURCE_KEYFRAMED_MOTION: u64 = 6;
const DEFAULT_COLLISION_RADIUS: f32 = 0.01;

#[derive(Debug, Default)]
pub(crate) struct SkyrimCollisionReport {
    pub converted: usize,
    pub stripped: usize,
    pub warnings: Vec<String>,
}

/// Skyrim skeleton ragdoll (`bhkBlendCollisionObject` bodies + constraints) -> the FO4 embedded `bhkRagdollSystem`
/// the FNV/FO3 creature path installs. A ragdoll that does not reconstruct leaves the skeleton without one.
pub(crate) fn bridge_skeleton_ragdoll(nif: &mut NifFile) -> SkyrimCollisionReport {
    let blend_ids = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "bhkBlendCollisionObject")
        .map(|block| block.block_id)
        .collect::<Vec<_>>();
    if blend_ids.is_empty() {
        return SkyrimCollisionReport::default();
    }
    // The header is already retargeted to FO4 here; the blocks are still the Skyrim ones.
    let lowered = crate::creature_ragdoll::extract_skyrim_blocks_ragdoll(nif)
        .map_err(|error| error.to_string())
        .and_then(|ir| {
            havok_native::convert::creature_ragdoll::lower_primitive_shapes_to_fo4_convex_hulls(&ir, 12)
                .map_err(|error| error.to_string())
        });

    let mut remove = HashSet::new();
    for id in &blend_ids {
        if let Some(target) = nif.get_block(*id).and_then(|block| ref_field(block, "Target"))
            && let Some(node) = nif.blocks.get_mut(target)
        {
            node.set_field("Collision Object", NifValue::Ref(-1));
        }
        collect_collision_subtree(nif, *id, &mut remove);
    }
    // Constraint blocks hang off their rigid bodies, so the subtree walk already took them.
    nif.remove_blocks(&remove.into_iter().collect::<Vec<_>>());

    let mut report = SkyrimCollisionReport::default();
    match lowered.and_then(|ir| {
        crate::creature_ragdoll::install_fo4_creature_ragdoll_collision(nif, &ir).map_err(|error| error.to_string())
    }) {
        Ok(_) => report.converted = blend_ids.len(),
        Err(reason) => {
            report.stripped = blend_ids.len();
            report.warnings.push(format!(
                "Skyrim skeleton ragdoll ({} bodies) did not convert to an FO4 ragdoll ({reason}); stripped",
                blend_ids.len()
            ));
        }
    }
    report
}

/// Skyrim and FO3/FNV constrained props (rope chains, swinging traps, signs) -> one FO4 `bhkPhysicsSystem` per
/// articulated assembly: fixed anchors static, moving parts dynamic, constraints carried over; an assembly that
/// does not translate is left to the caller's static path. `unit_scale` converts Havok units into FO4's.
/// `one_system` puts the loose moving bodies into the assemblies' system too: dismemberment reads bodies from the
/// FIRST system by `Body ID`, and a `Body ID` of 1 in a one-body system crashes in `hkString::strLen`.
pub(crate) fn bridge_constrained_assemblies(nif: &mut NifFile, unit_scale: f32, one_system: bool) -> SkyrimCollisionReport {
    let mut report = SkyrimCollisionReport::default();
    if !nif.blocks.iter().any(|block| block.type_name.contains("Constraint")) {
        return report;
    }
    let links = match crate::creature_ragdoll::skyrim_prop_constraints(nif, unit_scale) {
        Ok(links) => links,
        Err(error) => {
            report.warnings.push(format!("Constrained assembly not converted ({error})"));
            return report;
        }
    };
    // Rigid bodies of plain bhkCollisionObjects; skeleton ragdolls (blend objects) go through their own bridge.
    let mut owner = std::collections::HashMap::new();
    for block in nif.blocks.iter().filter(|block| block.type_name == "bhkCollisionObject") {
        if let (Some(target), Some(body)) = (ref_field(block, "Target"), ref_field(block, "Body")) {
            owner.insert(body, (block.block_id, target));
        }
    }
    let links = links.into_iter().filter(|(a, b, _)| owner.contains_key(a) && owner.contains_key(b)).collect::<Vec<_>>();
    let mut components: Vec<Vec<usize>> = Vec::new();
    for (a, b, _) in &links {
        let found = components.iter().position(|bodies| bodies.contains(a));
        let other = components.iter().position(|bodies| bodies.contains(b));
        match (found, other) {
            (Some(x), Some(y)) if x != y => {
                let merged = components.remove(x.max(y));
                components[x.min(y)].extend(merged);
            }
            (Some(_), Some(_)) => {}
            (Some(x), None) => components[x].push(*b),
            (None, Some(y)) => components[y].push(*a),
            (None, None) => components.push(vec![*a, *b]),
        }
    }

    let build = |bodies: &[usize]| {
        let component_links = links
            .iter()
            .filter(|(a, _, _)| bodies.contains(a))
            .map(|(a, b, kind)| {
                let index = |body: &usize| bodies.iter().position(|candidate| candidate == body).unwrap() as u32;
                (index(a), index(b), kind.clone())
            })
            .collect::<Vec<_>>();
        build_assembly(nif, bodies, &owner, &component_links, unit_scale)
    };
    let mut built = Vec::new();
    if one_system && !components.is_empty() {
        let constrained = components.iter().flatten().copied().collect::<HashSet<_>>();
        let mut loose = owner
            .keys()
            .filter(|body| !constrained.contains(body))
            // The legacy per-body path's rule: massive bodies on STATIC, ANIMSTATIC and NONCOLLIDABLE stay static there.
            .filter(|body| {
                collision_policy(&nif.blocks[**body])
                    .is_ok_and(|policy| policy.dynamic_mass.is_some() && !matches!(policy.layer, 1 | 2 | 15))
            })
            .copied()
            .collect::<Vec<_>>();
        if components.len() + loose.len() > 1 {
            loose.sort_unstable();
            let joined = components.iter().flatten().copied().chain(loose).collect::<Vec<_>>();
            match build(&joined) {
                Ok(blob) => built.push((joined, Ok(blob))),
                Err(reason) => report.warnings.push(format!(
                    "{} moving bodies did not build as one FO4 system ({reason}); each assembly built alone",
                    joined.len()
                )),
            }
        }
    }
    if built.is_empty() {
        built = components.into_iter().map(|bodies| {
            let result = build(&bodies);
            (bodies, result)
        }).collect();
    }

    let mut remove = HashSet::new();
    let mut installs = Vec::new();
    for (bodies, result) in built {
        match result {
            Ok(blob) => {
                for body in &bodies {
                    let (collision, target) = owner[body];
                    nif.blocks[target].set_field("Collision Object", NifValue::Ref(-1));
                    collect_collision_subtree(nif, collision, &mut remove);
                }
                installs.push((bodies.iter().map(|body| owner[body].1).collect::<Vec<_>>(), blob));
            }
            Err(reason) => report.warnings.push(format!(
                "Constrained assembly of {} bodies not converted ({reason}); left to the static path",
                bodies.len()
            )),
        }
    }
    if installs.is_empty() {
        return report;
    }
    let removed = remove.iter().copied().collect::<Vec<_>>();
    nif.remove_blocks(&removed);
    for (targets, blob) in installs {
        let mut physics_fields = indexmap::IndexMap::new();
        physics_fields.insert("Binary Data".to_string(), crate::cloth::bytes_to_byte_array(&blob));
        let physics_id = nif.add_block("bhkPhysicsSystem", Some(physics_fields));
        for (body_id, target) in targets.iter().enumerate() {
            let target = remapped_id(*target, &remove);
            let mut fields = indexmap::IndexMap::new();
            fields.insert("Flags".to_string(), NifValue::UInt(0x80));
            fields.insert("Target".to_string(), NifValue::Ref(target as i32));
            fields.insert("Data".to_string(), NifValue::Ref(physics_id as i32));
            fields.insert("Body ID".to_string(), NifValue::UInt(body_id as u64));
            let collision_id = nif.add_block("bhkNPCollisionObject", Some(fields));
            nif.blocks[target].set_field("Collision Object", NifValue::Ref(collision_id as i32));
        }
        report.converted += targets.len();
    }
    report
}

const FO4_HAVOK_SCALE: f32 = 69.991_25;
const BODY_FLAGS_DYNAMIC: i64 = 128;

fn build_assembly(
    nif: &NifFile,
    bodies: &[usize],
    owner: &std::collections::HashMap<usize, (usize, usize)>,
    links: &[(u32, u32, havok_native::convert::creature_ragdoll::ConstraintKindIr)],
    unit_scale: f32,
) -> Result<Vec<u8>, String> {
    let mut shapes = Vec::with_capacity(bodies.len());
    let mut metas = Vec::with_capacity(bodies.len());
    let mut first_policy = None;
    for body_id in bodies {
        let body = &nif.blocks[*body_id];
        let policy = collision_policy(body)?;
        first_policy.get_or_insert(policy);
        let shape_id = ref_field(body, "Shape").ok_or("rigid body has no shape")?;
        let transform = if body.type_name == "bhkRigidBodyT" { legacy_body_transform(body) } else { identity_matrix() };
        let is_static = policy.motion_type == BodyMotionType::Static && policy.dynamic_mass.is_none();
        shapes.push(fo4_buildable_shape(decode_static_shape(nif, shape_id, transform, unit_scale)?, is_static)?);
        let (translation, rotation, scale) = crate::creature_ragdoll::node_world_transform(nif, owner[body_id].1)
            .map_err(|error| error.to_string())?;
        if (scale - 1.0).abs() > 1e-3 {
            return Err(format!("node {} is scaled {scale}", owner[body_id].1));
        }
        metas.push(BodyMeta {
            layer: policy.layer,
            motion_type: policy.motion_type,
            body_flags: policy.dynamic_mass.map(|_| BODY_FLAGS_DYNAMIC).or(policy.body_flags),
            body_mass: policy.dynamic_mass,
            dynamic: Some(policy.dynamic_mass.is_some()),
            position: [
                translation[0] / FO4_HAVOK_SCALE,
                translation[1] / FO4_HAVOK_SCALE,
                translation[2] / FO4_HAVOK_SCALE,
                0.0,
            ],
            orientation: rotation,
            ..BodyMeta::default()
        });
    }
    let constraints = havok_native::convert::creature_ragdoll::graft_fo4_constraints(links).map_err(|error| error.to_string())?;
    let first = first_policy.ok_or("empty assembly")?;
    let options = BuildOptions {
        friction: first.friction,
        restitution: first.restitution,
        layer: first.layer,
        mass: first.dynamic_mass.unwrap_or(0.0),
        convex_radius: DEFAULT_COLLISION_RADIUS,
        materials: Vec::new(),
        user_data: None,
        body_props_raw: None,
        mass_distribution: None,
    };
    let blob = havok_native::collision::multi_body::build_fo4_multi_body_collision_with_constraints(
        &shapes,
        &options,
        None,
        Some(&metas),
        Some(&constraints),
    )
    .map_err(|error| error.to_string())?;
    havok_native::api::havok_collision_summary(&blob).map_err(|error| format!("FO4 collision validation failed: {error}"))?;
    Ok(blob)
}

/// Vanilla FO4 trigger and water volumes are static bodies on the source layer with body flags 0x10, the hknp
/// counterpart of a Skyrim `bhkSimpleShapePhantom`.
const FO4_TRIGGER_BODY_FLAGS: i64 = 0x10;
/// Their material raises the trigger events (`OnTriggerEnter`): ENABLE_TRIGGER_MODIFIER and trigger type 2.
const FO4_TRIGGER_MATERIAL_FLAGS: i64 = 1 << 21;
const FO4_TRIGGER_TYPE: u8 = 2;
const FO4_WATER_LAYER: u8 = 11;
const SOURCE_DYNAMIC_MOTIONS: [u64; 6] = [1, 2, 3, 4, 5, 8];

#[derive(Clone, Copy)]
struct BodyPolicy {
    layer: u8,
    motion_type: BodyMotionType,
    body_flags: Option<i64>,
    dynamic_mass: Option<f32>,
    friction: f32,
    restitution: f32,
}

impl BodyPolicy {
    fn fixed(layer: u8, motion_type: BodyMotionType) -> Self {
        Self { layer, motion_type, body_flags: None, dynamic_mass: None, friction: 0.5, restitution: 0.4 }
    }
}

struct CollisionPlan {
    parent_id: usize,
    source_collision_id: usize,
    bodies: Vec<SplitBody>,
    policy: BodyPolicy,
}

pub(crate) fn bridge_static_collision(nif: &mut NifFile) -> SkyrimCollisionReport {
    let collision_ids = nif
        .blocks
        .iter()
        .filter(|block| matches!(block.type_name.as_str(), "bhkCollisionObject" | "bhkSPCollisionObject"))
        .map(|block| block.block_id)
        .collect::<Vec<_>>();
    if collision_ids.is_empty() {
        return SkyrimCollisionReport::default();
    }

    let constrained = constrained_bodies(nif);
    let parents = nif.parent_map();
    let mut report = SkyrimCollisionReport::default();
    let mut plans = Vec::new();
    let mut remove = HashSet::new();
    for collision_id in collision_ids {
        let Some(collision) = nif.get_block(collision_id) else {
            continue;
        };
        let parent_id = match ref_field(collision, "Target") {
            Some(id) if nif.get_block(id).is_some() => id,
            _ => {
                report.warnings.push(format!(
                    "Skyrim collision block {collision_id}: missing target; stripped"
                ));
                collect_collision_subtree(nif, collision_id, &mut remove);
                report.stripped += 1;
                continue;
            }
        };
        let body_id = match ref_field(collision, "Body") {
            Some(id) => id,
            None => {
                report.warnings.push(format!(
                    "Skyrim collision block {collision_id}: missing rigid body; stripped"
                ));
                collect_collision_subtree(nif, collision_id, &mut remove);
                report.stripped += 1;
                continue;
            }
        };
        let Some(body) = nif.get_block(body_id) else {
            report.warnings.push(format!(
                "Skyrim collision block {collision_id}: rigid body {body_id} is missing; stripped"
            ));
            collect_collision_subtree(nif, collision_id, &mut remove);
            report.stripped += 1;
            continue;
        };
        // A constrained anchor that never moves (tripwire pegs, sign brackets) is plain static collision; the swinging or
        // dangling bodies need the constraint solver this bridge does not build.
        let policy = collision_policy(body).and_then(|policy| {
            let moves = policy.dynamic_mass.is_some() || policy.motion_type == BodyMotionType::Keyframed;
            if moves && constrained.contains(&body_id) {
                Err("constrained moving rigid bodies are outside the static bridge".to_string())
            } else {
                Ok(policy)
            }
        });
        let policy = match policy {
            Ok(policy) => policy,
            Err(reason) => {
                report.warnings.push(format!(
                    "Skyrim collision block {collision_id}: {reason}; stripped"
                ));
                collect_collision_subtree(nif, collision_id, &mut remove);
                report.stripped += 1;
                continue;
            }
        };
        let Some(shape_id) = ref_field(body, "Shape") else {
            report.warnings.push(format!(
                "Skyrim collision block {collision_id}: rigid body has no shape; stripped"
            ));
            collect_collision_subtree(nif, collision_id, &mut remove);
            report.stripped += 1;
            continue;
        };
        let transform = match body.type_name.as_str() {
            "bhkRigidBodyT" => legacy_body_transform(body),
            "bhkSimpleShapePhantom" => matrix44(body.get_field("Transform")).unwrap_or_else(identity_matrix),
            _ => identity_matrix(),
        };
        // shortcut: keyframed and dynamic bodies stay one body without a surface; split them too if moving
        // Skyrim platforms with steps turn up unclimbable.
        let walkable = policy.motion_type == BodyMotionType::Static
            && policy.dynamic_mass.is_none()
            && policy.body_flags.is_none()
            && !crate::fo76_collision::is_non_physical_volume_layer(policy.layer);
        let decoded = if walkable {
            let rotation = nif.world_transform_in(&parents, parent_id).rotation;
            let up = [rotation[2][0] as f32, rotation[2][1] as f32, rotation[2][2] as f32];
            let can_host_child = nif.blocks[parent_id].get_field("Children").is_some();
            decode_walkable_shape(nif, shape_id, transform, up, can_host_child)
        } else {
            decode_static_shape(nif, shape_id, transform, 1.0).map(|shape| vec![(shape, None, false)])
        };
        match decoded {
            Ok(bodies) => plans.push(CollisionPlan {
                parent_id,
                source_collision_id: collision_id,
                bodies,
                policy,
            }),
            Err(reason) => {
                report.warnings.push(format!(
                    "Skyrim collision block {collision_id}: {reason}; stripped"
                ));
                report.stripped += 1;
            }
        }
        collect_collision_subtree(nif, collision_id, &mut remove);
    }
    install_plans(nif, plans, &remove, "Skyrim", &mut report);
    report
}

/// FO3/FNV Havok phantoms (`bhkSPCollisionObject` -> `bhkSimpleShapePhantom`) as FO4 trigger bodies, built as
/// [`bridge_static_collision`] builds Skyrim's (trip volumes, trigger boxes, gas traps, placeable water). Phantoms
/// off the volume and water layers and shapeless ones stay for the legacy strip.
pub(crate) fn bridge_legacy_phantoms(nif: &mut NifFile, unit_scale: f32) -> SkyrimCollisionReport {
    let mut report = SkyrimCollisionReport::default();
    let mut plans = Vec::new();
    let mut remove = HashSet::new();
    for collision in nif.blocks.iter().filter(|block| block.type_name == "bhkSPCollisionObject") {
        let Some(body) = ref_field(collision, "Body").and_then(|id| nif.get_block(id)).filter(|body| body.type_name == "bhkSimpleShapePhantom") else {
            continue;
        };
        let (Some(parent_id), Ok(policy), Some(shape_id)) =
            (ref_field(collision, "Target").filter(|id| nif.get_block(*id).is_some()), collision_policy(body), ref_field(body, "Shape"))
        else {
            continue;
        };
        if !(crate::fo76_collision::is_non_physical_volume_layer(policy.layer) || policy.layer == FO4_WATER_LAYER) {
            continue;
        }
        let transform = matrix44(body.get_field("Transform")).unwrap_or_else(identity_matrix);
        match decode_static_shape(nif, shape_id, transform, unit_scale) {
            // shortcut: a concave phantom (3 FO3 placeable pools) stays stripped; split it into convex bodies if those pools need wading.
            Ok(MultiBodyShape::Compound { .. } | MultiBodyShape::CompressedMesh { .. } | MultiBodyShape::RawCompressedMesh { .. }) => {
                report.warnings.push(format!("Legacy phantom {}: concave trigger volume; stripped", collision.block_id));
            }
            Ok(shape) => {
                plans.push(CollisionPlan { parent_id, source_collision_id: collision.block_id, bodies: vec![(shape, None, false)], policy });
                collect_collision_subtree(nif, collision.block_id, &mut remove);
            }
            Err(reason) => report.warnings.push(format!("Legacy phantom {}: {reason}; stripped", collision.block_id)),
        }
    }
    install_plans(nif, plans, &remove, "Legacy phantom", &mut report);
    report
}

fn install_plans(nif: &mut NifFile, plans: Vec<CollisionPlan>, remove: &HashSet<usize>, source: &str, report: &mut SkyrimCollisionReport) {
    for plan in &plans {
        if let Some(parent) = nif.blocks.get_mut(plan.parent_id) {
            parent.set_field("Collision Object", NifValue::Ref(-1));
        }
    }
    let removed_ids = remove.iter().copied().collect::<Vec<_>>();
    let remapped_parents = plans
        .iter()
        .map(|plan| remapped_id(plan.parent_id, remove))
        .collect::<Vec<_>>();
    nif.remove_blocks(&removed_ids);

    for (plan, parent_id) in plans.into_iter().zip(remapped_parents) {
        match install_collision_bodies(nif, parent_id, plan.bodies, plan.policy) {
            Ok(()) => report.converted += 1,
            Err(reason) => {
                report.warnings.push(format!(
                    "{source} collision block {}: FO4 build failed ({reason}); stripped",
                    plan.source_collision_id
                ));
                report.stripped += 1;
            }
        }
    }
}

fn collision_policy(body: &NifBlock) -> Result<BodyPolicy, String> {
    if body.type_name == "bhkSimpleShapePhantom" {
        let layer = source_collision_layer(body).ok_or("phantom has no collision layer")?;
        return Ok(BodyPolicy {
            body_flags: Some(FO4_TRIGGER_BODY_FLAGS),
            ..BodyPolicy::fixed(layer, BodyMotionType::Static)
        });
    }
    if !matches!(body.type_name.as_str(), "bhkRigidBody" | "bhkRigidBodyT") {
        return Err(format!(
            "unsupported animated/dynamic body type {}",
            body.type_name
        ));
    }
    let info = struct_field(
        body.fields
            .get("Rigid Body Info:2010")
            .or_else(|| body.get_field("Rigid Body Info")),
    )
    .ok_or_else(|| "missing Skyrim rigid-body info".to_string())?;
    let motion = numeric(info.get("Motion System")).unwrap_or(u64::MAX);
    let mass = float(info.get("Mass")).unwrap_or(1.0);
    // Only Skyrim's trap scripts take their hits from the model's collision; FO3/FNV bodies use this policy too.
    let skyrim_trap = struct_field(body.get_field("Havok Filter")).is_some_and(|filter| numeric(filter.get("Layer:SK")) == Some(SOURCE_TRAP_LAYER.into()));
    if (skyrim_trap || source_collision_layer(body) == Some(FO4_ANIMSTATIC_LAYER))
        && matches!(
            motion,
            SOURCE_BOX_MOTION
                | SOURCE_BOX_STABILIZED_MOTION
                | SOURCE_KEYFRAMED_MOTION
                | SOURCE_FIXED_MOTION
        )
        && mass.abs() <= f32::EPSILON
    {
        // FO4 reports no contact of a trap body to its script, only who enters a trigger volume.
        if skyrim_trap {
            return Ok(BodyPolicy {
                body_flags: Some(FO4_TRIGGER_BODY_FLAGS),
                ..BodyPolicy::fixed(crate::fo76_collision::FO4_TRIGGER_LAYER, BodyMotionType::Keyframed)
            });
        }
        return Ok(BodyPolicy::fixed(FO4_ANIMSTATIC_LAYER, BodyMotionType::Keyframed));
    }
    let is_dynamic_motion = SOURCE_DYNAMIC_MOTIONS.contains(&motion);
    if mass.is_finite() && mass > f32::EPSILON && is_dynamic_motion {
        // Skyrim and FO4 share the collision layer numbering (CLUTTER 4, WEAPON 5, PROPS 10, DEBRIS 19/20).
        let layer = source_collision_layer(body).ok_or("dynamic rigid body has no collision layer")?;
        return Ok(BodyPolicy {
            dynamic_mass: Some(mass),
            friction: float(info.get("Friction")).filter(|value| value.is_finite()).unwrap_or(0.5),
            restitution: float(info.get("Restitution")).filter(|value| value.is_finite()).unwrap_or(0.4),
            ..BodyPolicy::fixed(layer, BodyMotionType::Static)
        });
    }
    // A zero-mass body Havok cannot move, whatever its motion system says.
    if !(motion == SOURCE_FIXED_MOTION || is_dynamic_motion) || mass.abs() > f32::EPSILON {
        return Err(format!(
            "non-static rigid body (motion={motion}, mass={mass}) is outside the static bridge"
        ));
    }
    Ok(BodyPolicy::fixed(fixed_body_layer(body), BodyMotionType::Static))
}

/// The FO4 layer a massless source body keeps, so a plant on NONCOLLIDABLE (15) stays one the player walks through.
/// Skyrim and FO3/FNV number their layers like FO4 through TRANSPARENT_SMALL_ANIM (28), Oblivion through PORTAL (18);
/// past that, and on UNIDENTIFIED, the body is plain STATIC.
pub(crate) fn fixed_body_layer(body: &NifBlock) -> u8 {
    struct_field(body.get_field("Havok Filter"))
        .and_then(|filter| {
            [("Layer:SK", 28), ("Layer:FO", 28), ("Layer:OB", 18)]
                .into_iter()
                .find_map(|(name, shared)| numeric(filter.get(name)).filter(|layer| (1..=shared).contains(layer)))
        })
        .map_or(FO4_STATIC_LAYER, |layer| layer as u8)
}

/// Bodies a constraint ties to another body: the source rigid body's own `Constraints` plus every entity a constraint names.
fn constrained_bodies(nif: &NifFile) -> HashSet<usize> {
    let mut bodies = HashSet::new();
    for block in &nif.blocks {
        if matches!(block.type_name.as_str(), "bhkRigidBody" | "bhkRigidBodyT")
            && numeric(block.get_field("Num Constraints")).unwrap_or(0) != 0
        {
            bodies.insert(block.block_id);
        }
        if block.type_name.contains("Constraint") {
            for value in block.fields.values() {
                collect_refs(value, &mut bodies);
            }
        }
    }
    bodies.retain(|id| {
        nif.get_block(*id)
            .is_some_and(|block| matches!(block.type_name.as_str(), "bhkRigidBody" | "bhkRigidBodyT"))
    });
    bodies
}

fn collect_refs(value: &NifValue, output: &mut HashSet<usize>) {
    match value {
        NifValue::Ref(id) if *id >= 0 => {
            output.insert(*id as usize);
        }
        NifValue::Array(values) => values.iter().for_each(|value| collect_refs(value, output)),
        NifValue::Struct(fields) => fields.values().for_each(|value| collect_refs(value, output)),
        _ => {}
    }
}

fn source_collision_layer(body: &NifBlock) -> Option<u8> {
    let filter = struct_field(body.get_field("Havok Filter"))?;
    ["Layer:SK", "Layer:FO", "Layer"]
        .into_iter()
        .find_map(|name| numeric(filter.get(name)))
        .and_then(|layer| u8::try_from(layer).ok())
}

fn decode_static_shape(
    nif: &NifFile,
    shape_id: usize,
    transform: [[f32; 4]; 4],
    unit_scale: f32,
) -> Result<MultiBodyShape, String> {
    let children = decode_children_tagged(
        nif,
        shape_id,
        transform,
        &mut HashSet::new(),
        FO4_HAVOK_SCALE * unit_scale,
        None,
        &mut Vec::new(),
    )?;
    if children.is_empty() {
        return Err("collision shape decoded to no geometry".to_string());
    }
    Ok(scale_shape(shape_from_children(children), unit_scale))
}

/// [`decode_static_shape`] for a fixed body characters walk on: faces a FO4 character needs stairs on move into
/// their own body (see [`crate::legacy_stairs::split_stairs`]). `up` is world up in the collision node's space.
fn decode_walkable_shape(
    nif: &NifFile,
    shape_id: usize,
    transform: [[f32; 4]; 4],
    up: [f32; 3],
    can_host_child: bool,
) -> Result<Vec<SplitBody>, String> {
    let mut materials = Vec::new();
    let children = decode_children_tagged(
        nif,
        shape_id,
        transform,
        &mut HashSet::new(),
        FO4_HAVOK_SCALE,
        None,
        &mut materials,
    )?;
    if children.is_empty() {
        return Err("collision shape decoded to no geometry".to_string());
    }
    Ok(crate::legacy_stairs::split_stairs(shape_from_children(children), &materials, up, can_host_child))
}

/// Decodes a Gamebryo-era (FO3/FNV/Oblivion) rigid body into an FO4 shape. `unit_scale` converts the source's
/// Havok units into FO4's; the walker has already transformed every vertex, so scaling the finished geometry equals
/// scaling each length. Returns the bodies as [`decode_walkable_shape`] does.
pub(crate) fn decode_legacy_static_shape(
    nif: &NifFile,
    body_id: usize,
    unit_scale: f32,
    visible: &VisibleFacets,
    world: &Transform,
    can_host_child: bool,
) -> Result<Vec<SplitBody>, String> {
    let body = nif
        .get_block(body_id)
        .ok_or_else(|| format!("rigid body block {body_id} is missing"))?;
    let shape_id =
        ref_field(body, "Shape").ok_or_else(|| format!("rigid body {body_id} has no shape"))?;
    // Only `bhkRigidBodyT` bakes its own translation/rotation into the shape;
    // plain `bhkRigidBody` leaves the shape in parent space.
    let transform = if body.type_name == "bhkRigidBodyT" {
        legacy_body_transform(body)
    } else {
        identity_matrix()
    };
    let mut materials = Vec::new();
    let children = decode_children_tagged(
        nif,
        shape_id,
        transform,
        &mut HashSet::new(),
        FO4_HAVOK_SCALE * unit_scale,
        None,
        &mut materials,
    )?;
    if children.is_empty() {
        return Err("collision shape decoded to no geometry".to_string());
    }
    let placement = Transform { translation: world.translation.map(|value| value / f64::from(FO4_HAVOK_SCALE)), ..*world };
    let shape = orient_mesh_shape(scale_shape(shape_from_children(children), unit_scale), visible, &placement);
    let up = world.rotation[2].map(|value| value as f32);
    Ok(crate::legacy_stairs::split_stairs(shape, &materials, up, can_host_child))
}

/// FO4 drives an attached model from a dynamic body only when the body hangs on the model's root: on a child node
/// the root gets a `bhkNPCollisionProxyObject`, which crashes once the model hangs on an actor. The root's body, or
/// else the model's only body, moves onto the root with its node's placement and the `tes_shield::insert_root_basis`
/// turn baked in.
pub(crate) fn seat_body_on_root(nif: &mut NifFile, basis: [f32; 4], offset: [f32; 3]) -> bool {
    let Some(root) = nif.header.footer_roots.first().and_then(|root| usize::try_from(*root).ok()).filter(|root| *root < nif.blocks.len()) else {
        return false;
    };
    let holders: Vec<usize> = nif.blocks.iter().filter(|block| ref_field(block, "Collision Object").is_some()).map(|block| block.block_id).collect();
    let node = match holders[..] {
        _ if holders.contains(&root) => root,
        [only] => only,
        _ => return false,
    };
    let Some(collision) = ref_field(&nif.blocks[node], "Collision Object") else { return false };
    let Some(body_id) = nif.get_block(collision).and_then(|collision| ref_field(collision, "Body")) else { return false };
    let parents = nif.parent_map();
    let mut chain = Vec::new();
    let mut at = node;
    while at != root {
        chain.push(at);
        let Some(&parent) = parents.get(&at) else { return false };
        at = parent;
    }
    let stored = crate::skyrim_weapon::quat_matrix(basis);
    let mut placement = Transform { rotation: [[0.0; 3]; 3], translation: offset.map(f64::from), scale: 1.0 };
    for (i, row) in stored.iter().enumerate() {
        for (j, cell) in row.iter().enumerate() {
            placement.rotation[i][j] = f64::from(*cell);
        }
    }
    for id in chain.into_iter().rev() {
        placement = placement.compose(&Transform::from_block(&nif.blocks[id]));
    }
    if (placement.scale - 1.0).abs() > 1.0e-4 {
        return false;
    }
    let Some(body) = nif.blocks.get_mut(body_id) else { return false };
    if !matches!(body.type_name.as_str(), "bhkRigidBody" | "bhkRigidBodyT") {
        return false;
    }
    let transformed = body.type_name == "bhkRigidBodyT";
    let Some(key) = ["Rigid Body Info:2010", "Rigid Body Info:550_660", "Rigid Body Info"].into_iter().find(|key| body.fields.contains_key(*key)) else {
        return false;
    };
    let Some(NifValue::Struct(info)) = body.fields.get_mut(key) else {
        return false;
    };
    let (translation, rotation) = if transformed {
        (vec3(info.get("Translation")).unwrap_or([0.0; 3]), quaternion(info.get("Rotation")).and_then(normalize_quaternion).unwrap_or([0.0, 0.0, 0.0, 1.0]))
    } else {
        ([0.0; 3], [0.0, 0.0, 0.0, 1.0])
    };
    let orientation = crate::operations::collision::matrix_to_quaternion_xyzw(&placement.rotation).map(|value| value as f32);
    let to_havok = 1.0 / FO4_HAVOK_SCALE;
    let turned = rotate_quaternion(translation, orientation);
    let translation: [f32; 3] = std::array::from_fn(|axis| turned[axis] + placement.translation[axis] as f32 * to_havok);
    info.insert("Translation".into(), NifValue::Vec4([translation[0], translation[1], translation[2], 0.0]));
    info.insert("Rotation".into(), NifValue::Quaternion(quaternion_product(orientation, rotation)));
    body.type_name = "bhkRigidBodyT".into();
    if node != root {
        nif.blocks[node].set_field("Collision Object", NifValue::Ref(-1));
        nif.blocks[root].set_field("Collision Object", NifValue::Ref(collision as i32));
        nif.blocks[collision].set_field("Target", NifValue::Ref(root as i32));
    }
    true
}

/// `a` after `b`, both `[x, y, z, w]`.
pub(crate) fn quaternion_product(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let [ax, ay, az, aw] = a;
    let [bx, by, bz, bw] = b;
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

fn legacy_body_transform(body: &NifBlock) -> [[f32; 4]; 4] {
    let Some(info) = struct_field(
        body.fields
            .get("Rigid Body Info:2010")
            .or_else(|| body.fields.get("Rigid Body Info:550_660"))
            .or_else(|| body.get_field("Rigid Body Info")),
    ) else {
        return identity_matrix();
    };
    let rotation = quaternion(info.get("Rotation"))
        .and_then(normalize_quaternion)
        .unwrap_or([0.0, 0.0, 0.0, 1.0]);
    let translation = vec3(info.get("Translation"))
        .filter(|value| value.iter().all(|component| component.is_finite()))
        .unwrap_or([0.0; 3]);
    let mut matrix = identity_matrix();
    for (column, axis) in [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
        .into_iter()
        .enumerate()
    {
        let rotated = rotate_quaternion(axis, rotation);
        for row in 0..3 {
            matrix[row][column] = rotated[row];
        }
    }
    for row in 0..3 {
        matrix[row][3] = translation[row];
    }
    matrix
}

pub(crate) fn shape_from_children(children: Vec<CompoundChild>) -> MultiBodyShape {
    if children.len() == 1 {
        let child = children.into_iter().next().expect("single child");
        return match child.kind {
            CompoundChildKind::Polytope { vertices } => MultiBodyShape::Polytope { vertices },
            CompoundChildKind::SourcePolytope { shape } => MultiBodyShape::SourcePolytope { shape },
            CompoundChildKind::CompressedMesh {
                vertices,
                triangles,
            } => MultiBodyShape::CompressedMesh {
                vertices,
                triangles,
            },
        };
    }
    MultiBodyShape::Compound { children }
}

#[derive(Clone, Copy)]
pub(crate) struct VisibleFacet {
    pub corners: [[f32; 3]; 3],
    pub normal: [f32; 3],
}

/// Coarse uniform grid over the render mesh, so orienting a collision shape avoids a brute-force nearest-facet scan.
pub(crate) struct VisibleFacets {
    facets: Vec<VisibleFacet>,
    /// Every cell a facet's bounds overlap holds it, so a point's own cell has each facet passing through it.
    cells: std::collections::HashMap<[i32; 3], Vec<u32>>,
    /// Facets spanning more than `MAX_FACET_CELLS` cells, checked on every query.
    large: Vec<u32>,
    cell_size: f32,
}

impl VisibleFacets {
    const MAX_FACET_CELLS: i64 = 64;

    pub(crate) fn new(facets: Vec<VisibleFacet>) -> Self {
        // ~1 world metre in FO4 Havok units.
        let cell_size = 1.0f32;
        let mut cells: std::collections::HashMap<[i32; 3], Vec<u32>> = Default::default();
        let mut large = Vec::new();
        for (index, facet) in facets.iter().enumerate() {
            let index = index as u32;
            let [a, b, c] = facet.corners;
            let low = Self::cell_of(std::array::from_fn(|axis| a[axis].min(b[axis]).min(c[axis])), cell_size);
            let high = Self::cell_of(std::array::from_fn(|axis| a[axis].max(b[axis]).max(c[axis])), cell_size);
            let span: i64 = (0..3).map(|axis| i64::from(high[axis]) - i64::from(low[axis]) + 1).product();
            if span > Self::MAX_FACET_CELLS {
                large.push(index);
                continue;
            }
            for x in low[0]..=high[0] {
                for y in low[1]..=high[1] {
                    for z in low[2]..=high[2] {
                        cells.entry([x, y, z]).or_default().push(index);
                    }
                }
            }
        }
        Self { facets, cells, large, cell_size }
    }

    fn cell_of(point: [f32; 3], size: f32) -> [i32; 3] {
        point.map(|value| (value / size).floor() as i32)
    }

    /// The render facet whose surface is nearest `point`, searching outward a few rings. Measured to the surface, not
    /// the facet's centroid: a floor plate's centroid can sit far off beside a collision triangle that lies on it,
    /// which turns the floor face-down.
    fn nearest(&self, point: [f32; 3]) -> Option<VisibleFacet> {
        let consider = |best: &mut Option<(f32, u32)>, candidates: &[u32]| {
            for &index in candidates {
                let delta = subtract(closest_on_triangle(point, self.facets[index as usize].corners), point);
                let distance = dot(delta, delta);
                if best.is_none_or(|(current, _)| distance < current) {
                    *best = Some((distance, index));
                }
            }
        };
        let mut best = None;
        consider(&mut best, &self.large);
        let origin = Self::cell_of(point, self.cell_size);
        for radius in 0i32..4 {
            for dx in -radius..=radius {
                for dy in -radius..=radius {
                    for dz in -radius..=radius {
                        if radius > 0
                            && dx.abs() != radius
                            && dy.abs() != radius
                            && dz.abs() != radius
                        {
                            continue;
                        }
                        let cell = [origin[0] + dx, origin[1] + dy, origin[2] + dz];
                        consider(&mut best, self.cells.get(&cell).map_or(&[][..], Vec::as_slice));
                    }
                }
            }
            // A facet first met in the next ring is at least `radius` cells away.
            let reach = radius as f32 * self.cell_size;
            if best.is_some_and(|(distance, _)| distance <= reach * reach) {
                break;
            }
        }
        best.map(|(_, index)| self.facets[index as usize])
    }

    /// Whether a facet facing up lies straight below or above `point`, within `below` and `above`.
    fn floor_at(&self, point: [f32; 3], below: f32, above: f32) -> bool {
        let floor = |&index: &u32| {
            let VisibleFacet { corners: [a, b, c], normal } = self.facets[index as usize];
            if normal[2] <= 0.6 * dot(normal, normal).sqrt() {
                return false;
            }
            let side = |p: [f32; 3], q: [f32; 3]| (q[0] - p[0]) * (point[1] - p[1]) - (q[1] - p[1]) * (point[0] - p[0]);
            let height = a[2] - (normal[0] * (point[0] - a[0]) + normal[1] * (point[1] - a[1])) / normal[2] - point[2];
            side(a, b) >= 0.0 && side(b, c) >= 0.0 && side(c, a) >= 0.0 && (-below..=above).contains(&height)
        };
        let [x, y, low] = Self::cell_of([point[0], point[1], point[2] - below], self.cell_size);
        let high = Self::cell_of([point[0], point[1], point[2] + above], self.cell_size)[2];
        self.large.iter().any(floor) || (low..=high).any(|z| self.cells.get(&[x, y, z]).is_some_and(|cell| cell.iter().any(floor)))
    }
}

/// Closest point on triangle `[a, b, c]` to `p` (Ericson, Real-Time Collision Detection 5.1.5).
fn closest_on_triangle(p: [f32; 3], [a, b, c]: [[f32; 3]; 3]) -> [f32; 3] {
    let (ab, ac, ap) = (subtract(b, a), subtract(c, a), subtract(p, a));
    let (d1, d2) = (dot(ab, ap), dot(ac, ap));
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }
    let bp = subtract(p, b);
    let (d3, d4) = (dot(ab, bp), dot(ac, bp));
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        return add(a, scale(ab, d1 / (d1 - d3)));
    }
    let cp = subtract(p, c);
    let (d5, d6) = (dot(ab, cp), dot(ac, cp));
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        return add(a, scale(ac, d2 / (d2 - d6)));
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && d4 - d3 >= 0.0 && d5 - d6 >= 0.0 {
        return add(b, scale(subtract(c, b), (d4 - d3) / ((d4 - d3) + (d5 - d6))));
    }
    let denom = 1.0 / (va + vb + vc);
    add(a, add(scale(ab, vb * denom), scale(ac, vc * denom)))
}

/// Gives a decoded collision mesh a consistent, outward-facing winding. Gamebryo-era mesh collision collides on
/// both faces, so FO3/FNV content has no consistent winding, and FO4's hknp rejects back-face contacts (a wrongly
/// wound triangle is a hole). Each connected component is flood-filled to a self-consistent winding, then its sign
/// is picked by a vote of its area against the nearest render-mesh facets. `placement` takes `vertices` to the facets' space.
fn orient_mesh_triangles(
    vertices: &[[f32; 3]],
    triangles: Vec<[u32; 3]>,
    visible: &VisibleFacets,
    placement: &Transform,
) -> Vec<[u32; 3]> {
    use std::collections::HashMap;

    let mut welded: HashMap<[i64; 3], u32> = HashMap::new();
    let mut canonical = Vec::with_capacity(vertices.len());
    for vertex in vertices {
        let key = vertex.map(|value| (value * 1000.0).round() as i64);
        let next = welded.len() as u32;
        canonical.push(*welded.entry(key).or_insert(next));
    }

    let kept: Vec<[u32; 3]> = triangles
        .into_iter()
        .filter(|t| {
            let [a, b, c] = [
                canonical[t[0] as usize],
                canonical[t[1] as usize],
                canonical[t[2] as usize],
            ];
            a != b && b != c && a != c
        })
        .collect();
    if kept.is_empty() {
        return kept;
    }

    let welded_of = |t: &[u32; 3]| {
        [
            canonical[t[0] as usize],
            canonical[t[1] as usize],
            canonical[t[2] as usize],
        ]
    };
    let mut edge_owners: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
    for (index, triangle) in kept.iter().enumerate() {
        let [a, b, c] = welded_of(triangle);
        for (u, v) in [(a, b), (b, c), (c, a)] {
            edge_owners
                .entry((u.min(v), u.max(v)))
                .or_default()
                .push(index);
        }
    }

    // Flood-fill: a shared edge must be traversed in opposite directions by its
    // two triangles, otherwise the neighbour is flipped.
    let mut flipped = vec![false; kept.len()];
    let mut assigned = vec![false; kept.len()];
    let mut components: Vec<Vec<usize>> = Vec::new();
    for seed in 0..kept.len() {
        if assigned[seed] {
            continue;
        }
        assigned[seed] = true;
        let mut component = vec![seed];
        let mut queue = std::collections::VecDeque::from([seed]);
        while let Some(index) = queue.pop_front() {
            let [a, b, c] = welded_of(&kept[index]);
            let directed = if flipped[index] {
                [(a, c), (c, b), (b, a)]
            } else {
                [(a, b), (b, c), (c, a)]
            };
            for (u, v) in directed {
                let key = (u.min(v), u.max(v));
                let Some(owners) = edge_owners.get(&key) else {
                    continue;
                };
                if owners.len() != 2 {
                    continue; // boundary or non-manifold: no orientation constraint
                }
                let other = if owners[0] == index {
                    owners[1]
                } else {
                    owners[0]
                };
                if assigned[other] {
                    continue;
                }
                let [oa, ob, oc] = welded_of(&kept[other]);
                let same_direction = [(oa, ob), (ob, oc), (oc, oa)].contains(&(u, v));
                flipped[other] = same_direction;
                assigned[other] = true;
                component.push(other);
                queue.push_back(other);
            }
        }
        components.push(component);
    }

    let oriented = |index: usize| -> [u32; 3] {
        let t = kept[index];
        if flipped[index] {
            [t[0], t[2], t[1]]
        } else {
            t
        }
    };

    // How far the triangles' area faces the way the render mesh does there, -1 to 1. Read at four points of each
    // triangle: a floor of two large triangles must not be turned by the pipe its centroid happens to lie beside.
    let agreement = |indices: &[usize]| -> Option<f64> {
        let (mut vote, mut area) = (0.0f64, 0.0f64);
        for index in indices.iter().copied().step_by((indices.len() / 64).max(1)) {
            let corners = oriented(index).map(|corner| placement.apply(vertices[corner as usize].map(f64::from)).map(|value| value as f32));
            let [a, b, c] = corners;
            let normal = cross(subtract(b, a), subtract(c, a));
            for point in sample_points(corners) {
                let Some(facet) = visible.nearest(point) else {
                    continue;
                };
                let length = dot(facet.normal, facet.normal).sqrt();
                if length > 0.0 {
                    vote += f64::from(dot(normal, facet.normal) / length);
                    area += f64::from(dot(normal, normal).sqrt());
                }
            }
        }
        (area > 0.0).then(|| vote / area)
    };
    let mut result = Vec::with_capacity(kept.len());
    for component in components {
        let flip_component = match agreement(&component) {
            Some(share) => share < 0.0,
            // Without render-mesh evidence, enclose the component's own volume (correct for closed shells).
            None => {
                component
                    .iter()
                    .map(|index| {
                        let t = oriented(*index);
                        let (a, b, c) = (
                            vertices[t[0] as usize],
                            vertices[t[1] as usize],
                            vertices[t[2] as usize],
                        );
                        (a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
                            + a[2] * (b[0] * c[1] - b[1] * c[0])) as f64
                    })
                    .sum::<f64>()
                    < 0.0
            }
        };
        for index in component {
            let t = oriented(index);
            result.push(if flip_component { [t[0], t[2], t[1]] } else { t });
        }
    }
    turn_floors_up(&mut result, vertices, visible, placement);
    result
}

/// Turns up the floors that [`orient_mesh_triangles`]' vote left face-down, which the player falls through: a shell of one
/// layer (a shack) has no winding that suits both its floor and its roof, and a plank's top and underside are equally near.
/// A floor is a triangle under or just above a visible floor, with no other triangle there that faces up.
fn turn_floors_up(triangles: &mut [[u32; 3]], vertices: &[[f32; 3]], visible: &VisibleFacets, placement: &Transform) {
    // How far a floor's collision may lie from its render mesh, and the step the player takes to another floor.
    const NEAR: f32 = 35.0 / FO4_HAVOK_SCALE;
    const STEP_DOWN: f32 = 8.0 / FO4_HAVOK_SCALE;
    const STEP_UP: f32 = 48.0 / FO4_HAVOK_SCALE;

    let facets: Vec<VisibleFacet> = triangles
        .iter()
        .map(|triangle| {
            let corners = triangle.map(|corner| placement.apply(vertices[corner as usize].map(f64::from)).map(|value| value as f32));
            VisibleFacet { corners, normal: cross(subtract(corners[1], corners[0]), subtract(corners[2], corners[0])) }
        })
        .collect();
    let held = VisibleFacets::new(facets.clone());
    for (triangle, VisibleFacet { corners, normal }) in triangles.iter_mut().zip(facets) {
        if normal[2] >= -0.6 * dot(normal, normal).sqrt() {
            continue;
        }
        let open = sample_points(corners).filter(|&point| visible.floor_at(point, NEAR, NEAR) && !held.floor_at(point, STEP_DOWN, STEP_UP));
        if open.count() > 2 {
            triangle.swap(1, 2);
        }
    }
}

/// Four points spread over a triangle.
fn sample_points([a, b, c]: [[f32; 3]; 3]) -> impl Iterator<Item = [f32; 3]> {
    let centroid = scale(add(add(a, b), c), 1.0 / 3.0);
    [centroid, scale(add(centroid, a), 0.5), scale(add(centroid, b), 0.5), scale(add(centroid, c), 0.5)].into_iter()
}

/// Applies [`orient_mesh_triangles`] to every mesh in a shape and drops triangles the FO4 compressed-mesh builder
/// would reject: one degenerate sliver fails the build and silently drops an asset's whole collision.
pub(crate) fn orient_mesh_shape(shape: MultiBodyShape, visible: &VisibleFacets, placement: &Transform) -> MultiBodyShape {
    fn clean(
        vertices: &[[f32; 3]],
        triangles: Vec<[u32; 3]>,
        visible: &VisibleFacets,
        placement: &Transform,
    ) -> Vec<[u32; 3]> {
        let usable = triangles
            .into_iter()
            .filter(|triangle| {
                havok_native::collision::compressed_mesh::compressed_triangle_is_safe(
                    vertices, triangle,
                )
            })
            .collect();
        orient_mesh_triangles(vertices, usable, visible, placement)
    }
    match shape {
        MultiBodyShape::CompressedMesh {
            vertices,
            triangles,
        } => {
            let triangles = clean(&vertices, triangles, visible, placement);
            MultiBodyShape::CompressedMesh {
                vertices,
                triangles,
            }
        }
        MultiBodyShape::Compound { children } => MultiBodyShape::Compound {
            children: children
                .into_iter()
                .map(|child| CompoundChild {
                    transform: child.transform,
                    kind: match child.kind {
                        CompoundChildKind::CompressedMesh {
                            vertices,
                            triangles,
                        } => {
                            let triangles = clean(&vertices, triangles, visible, placement);
                            CompoundChildKind::CompressedMesh {
                                vertices,
                                triangles,
                            }
                        }
                        other => other,
                    },
                })
                .collect(),
        },
        other => other,
    }
}

/// A decoded shape's vertices in body space; kinds the source decode never makes have none.
pub(crate) fn shape_vertices(shape: &MultiBodyShape) -> Vec<[f32; 3]> {
    match shape {
        MultiBodyShape::Polytope { vertices } | MultiBodyShape::CompressedMesh { vertices, .. } => {
            vertices.clone()
        }
        MultiBodyShape::SourcePolytope { shape } => shape.vertices.clone(),
        MultiBodyShape::Compound { children } => children
            .iter()
            .flat_map(|child| {
                let vertices = match &child.kind {
                    CompoundChildKind::Polytope { vertices }
                    | CompoundChildKind::CompressedMesh { vertices, .. } => vertices,
                    CompoundChildKind::SourcePolytope { shape } => &shape.vertices,
                };
                vertices.iter().map(|vertex| transform_point(child.transform, *vertex))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn scale_shape(shape: MultiBodyShape, factor: f32) -> MultiBodyShape {
    if (factor - 1.0).abs() < f32::EPSILON {
        return shape;
    }
    let apply = |vertices: Vec<[f32; 3]>| -> Vec<[f32; 3]> {
        vertices
            .into_iter()
            .map(|vertex| vertex.map(|value| value * factor))
            .collect()
    };
    match shape {
        MultiBodyShape::Polytope { vertices } => MultiBodyShape::Polytope {
            vertices: apply(vertices),
        },
        MultiBodyShape::CompressedMesh {
            vertices,
            triangles,
        } => MultiBodyShape::CompressedMesh {
            vertices: apply(vertices),
            triangles,
        },
        MultiBodyShape::Compound { children } => MultiBodyShape::Compound {
            children: children
                .into_iter()
                .map(|child| CompoundChild {
                    transform: child.transform,
                    kind: match child.kind {
                        CompoundChildKind::Polytope { vertices } => CompoundChildKind::Polytope {
                            vertices: apply(vertices),
                        },
                        CompoundChildKind::CompressedMesh {
                            vertices,
                            triangles,
                        } => CompoundChildKind::CompressedMesh {
                            vertices: apply(vertices),
                            triangles,
                        },
                        other => other,
                    },
                })
                .collect(),
        },
        other => other,
    }
}

#[cfg(test)]
fn decode_children(
    nif: &NifFile,
    shape_id: usize,
    transform: [[f32; 4]; 4],
    visited: &mut HashSet<usize>,
) -> Result<Vec<CompoundChild>, String> {
    decode_children_tagged(nif, shape_id, transform, visited, FO4_HAVOK_SCALE, None, &mut Vec::new())
}

/// [`decode_children`] that also pushes each child's source Havok materials onto `materials`, one entry per child;
/// containers pass their own material down as the default. `havok_scale` is the source's game units per Havok unit.
fn decode_children_tagged(
    nif: &NifFile,
    shape_id: usize,
    transform: [[f32; 4]; 4],
    visited: &mut HashSet<usize>,
    havok_scale: f32,
    inherited: Option<LegacyMaterial>,
    materials: &mut Vec<ChildMaterials>,
) -> Result<Vec<CompoundChild>, String> {
    if !visited.insert(shape_id) {
        return Err(format!("collision shape cycle at block {shape_id}"));
    }
    let shape = nif
        .get_block(shape_id)
        .ok_or_else(|| format!("collision shape block {shape_id} is missing"))?;
    let material = LegacyMaterial::read(shape.get_field("Material")).or(inherited);
    let leaf_materials = match shape.type_name.as_str() {
        "bhkListShape" | "bhkConvexListShape" | "bhkTransformShape" | "bhkConvexTransformShape"
        | "bhkMoppBvTreeShape" => None,
        "bhkPackedNiTriStripsShape" => Some(packed_tri_strips_materials(nif, shape, material)),
        "bhkCompressedMeshShape" => Some(compressed_mesh_materials(nif, shape, material)),
        _ => Some(ChildMaterials::Uniform(material)),
    };
    let result = match shape.type_name.as_str() {
        "bhkConvexVerticesShape" => {
            let vertices = vec4_array(shape.get_field("Vertices"));
            polytope_child(vertices, transform, shape_id)
        }
        "bhkBoxShape" => {
            let half = vec3(shape.get_field("Dimensions"))
                .ok_or_else(|| format!("bhkBoxShape {shape_id} has no dimensions"))?;
            polytope_child(box_vertices(half), transform, shape_id)
        }
        "bhkSphereShape" => {
            let radius = float(shape.get_field("Radius"))
                .filter(|value| value.is_finite() && *value > 0.0)
                .ok_or_else(|| format!("bhkSphereShape {shape_id} has invalid radius"))?;
            polytope_child(sphere_vertices(radius), transform, shape_id)
        }
        "bhkCapsuleShape" => {
            let a = vec3(shape.get_field("First Point"))
                .ok_or_else(|| format!("bhkCapsuleShape {shape_id} has no first point"))?;
            let b = vec3(shape.get_field("Second Point"))
                .ok_or_else(|| format!("bhkCapsuleShape {shape_id} has no second point"))?;
            let radius = [
                float(shape.get_field("Radius")),
                float(shape.get_field("Radius 1")),
                float(shape.get_field("Radius 2")),
            ]
            .into_iter()
            .flatten()
            .filter(|value| value.is_finite() && *value > 0.0)
            .fold(0.0f32, f32::max);
            if radius <= 0.0 {
                return Err(format!("bhkCapsuleShape {shape_id} has invalid radius"));
            }
            polytope_child(capsule_vertices(a, b, radius), transform, shape_id)
        }
        "bhkListShape" | "bhkConvexListShape" => {
            let refs = ref_array(shape.get_field("Sub Shapes"));
            if refs.is_empty() {
                return Err(format!("{} {shape_id} is empty", shape.type_name));
            }
            let mut children = Vec::new();
            for child_id in refs {
                children.extend(decode_children_tagged(
                    nif,
                    child_id,
                    transform,
                    visited,
                    havok_scale,
                    material,
                    materials,
                )?);
            }
            Ok(children)
        }
        "bhkTransformShape" | "bhkConvexTransformShape" => {
            let child_id = ref_field(shape, "Shape")
                .ok_or_else(|| format!("{} {shape_id} has no child", shape.type_name))?;
            let local = matrix44(shape.get_field("Transform")).unwrap_or_else(identity_matrix);
            decode_children_tagged(
                nif,
                child_id,
                multiply_matrix(transform, local),
                visited,
                havok_scale,
                material,
                materials,
            )
        }
        "bhkMoppBvTreeShape" => {
            let child_id = ref_field(shape, "Shape")
                .ok_or_else(|| format!("bhkMoppBvTreeShape {shape_id} has no child"))?;
            let child = nif
                .get_block(child_id)
                .ok_or_else(|| format!("MOPP child block {child_id} is missing"))?;
            // FO4's hknp has no MOPP equivalent: the BV tree is rebuilt by the `hknpCompressedMeshShape` cooker, so the source
            // MOPP code is discarded and only the wrapped triangles are carried over.
            if !matches!(
                child.type_name.as_str(),
                "bhkCompressedMeshShape"
                    | "bhkPackedNiTriStripsShape"
                    | "bhkNiTriStripsShape"
                    | "bhkListShape"
            ) {
                return Err(format!(
                    "unsupported Skyrim MOPP child {} at block {child_id}",
                    child.type_name
                ));
            }
            decode_children_tagged(nif, child_id, transform, visited, havok_scale, material, materials)
        }
        "bhkCompressedMeshShape" => compressed_mesh_child(nif, shape, transform, shape_id),
        "bhkPackedNiTriStripsShape" => packed_tri_strips_child(nif, shape, transform, shape_id),
        "bhkNiTriStripsShape" => ni_tri_strips_child(nif, shape, transform, shape_id, havok_scale),
        unsupported => Err(format!(
            "unsupported Skyrim static collision shape {unsupported} at block {shape_id}"
        )),
    };
    visited.remove(&shape_id);
    if let (Ok(_), Some(leaf_materials)) = (&result, leaf_materials) {
        materials.push(leaf_materials);
    }
    result
}

/// Oblivion keeps the sub-shapes on the shape, FO3/FNV on its data block; each owns the next
/// `Num Vertices` vertices.
fn packed_tri_strips_materials(
    nif: &NifFile,
    shape: &NifBlock,
    fallback: Option<LegacyMaterial>,
) -> ChildMaterials {
    let data = ref_field(shape, "Data").and_then(|id| nif.get_block(id));
    let sub_shapes = match shape.get_field("Sub Shapes") {
        Some(NifValue::Array(items)) if !items.is_empty() => items,
        _ => match data.and_then(|data| data.get_field("Sub Shapes")) {
            Some(NifValue::Array(items)) => items,
            _ => return ChildMaterials::Uniform(fallback),
        },
    };
    let runs: Vec<(usize, Option<LegacyMaterial>)> = sub_shapes
        .iter()
        .filter_map(struct_value)
        .map(|fields| {
            let count = numeric(fields.get("Num Vertices")).unwrap_or(0) as usize;
            (count, LegacyMaterial::read(fields.get("Material")).or(fallback))
        })
        .collect();
    match runs.first() {
        None => ChildMaterials::Uniform(fallback),
        Some(&(_, first)) if runs.iter().all(|&(_, material)| material == first) => {
            ChildMaterials::Uniform(first)
        }
        Some(_) => {
            let vertex_count = match data.and_then(|data| data.get_field("Vertices")) {
                Some(NifValue::Array(vertices)) => vertices.len(),
                _ => 0,
            };
            let mut per_vertex = Vec::with_capacity(vertex_count);
            for (count, material) in runs {
                let count = count.min(vertex_count - per_vertex.len());
                per_vertex.extend(std::iter::repeat_n(material, count));
            }
            ChildMaterials::PerVertex(per_vertex)
        }
    }
}

/// Skyrim names a `Chunk Materials` entry per chunk and per big triangle; [`decode_compressed_mesh_data`]
/// lays out the big vertices first, then each chunk's run.
// shortcut: a big vertex takes the material of the last big triangle starting at it; track big
// triangles per triangle if ones of different surfaces turn up sharing a first corner.
fn compressed_mesh_materials(
    nif: &NifFile,
    shape: &NifBlock,
    fallback: Option<LegacyMaterial>,
) -> ChildMaterials {
    let Some(data) = ref_field(shape, "Data").and_then(|id| nif.get_block(id)) else {
        return ChildMaterials::Uniform(fallback);
    };
    let items = |name: &str| match data.get_field(name) {
        Some(NifValue::Array(items)) => items.as_slice(),
        _ => &[],
    };
    let table: Vec<Option<LegacyMaterial>> = items("Chunk Materials")
        .iter()
        .map(|entry| {
            struct_value(entry)
                .and_then(|fields| numeric(fields.get("Material")))
                .and_then(|crc| u32::try_from(crc).ok())
                .map(LegacyMaterial::Skyrim)
        })
        .collect();
    let material = |fields: &indexmap::IndexMap<String, NifValue>, index: &str| {
        numeric(fields.get(index))
            .and_then(|index| table.get(usize::try_from(index).ok()?).copied().flatten())
            .or(fallback)
    };
    let mut per_vertex = vec![fallback; items("Big Verts").len()];
    for fields in items("Big Tris").iter().filter_map(struct_value) {
        let first = fields
            .get("Triangle")
            .and_then(|triangle| strict_triangle(triangle, "Big Tris").ok());
        if let Some(slot) = first.and_then(|[first, _, _]| per_vertex.get_mut(first as usize)) {
            *slot = material(fields, "Material");
        }
    }
    let chunks = items("Chunks");
    for chunk in chunks.iter().filter_map(struct_value) {
        let source = numeric(chunk.get("Reference"))
            .filter(|&reference| reference != u64::from(u16::MAX))
            .and_then(|reference| chunks.get(usize::try_from(reference).ok()?))
            .and_then(struct_value)
            .unwrap_or(chunk);
        let count = match source.get("Vertices") {
            Some(NifValue::Array(vertices)) => vertices.len(),
            _ => 0,
        };
        per_vertex.extend(std::iter::repeat_n(material(chunk, "Material Index"), count));
    }
    ChildMaterials::PerVertex(per_vertex)
}

fn compressed_mesh_child(
    nif: &NifFile,
    shape: &NifBlock,
    transform: [[f32; 4]; 4],
    shape_id: usize,
) -> Result<Vec<CompoundChild>, String> {
    let data_id = ref_field(shape, "Data")
        .ok_or_else(|| format!("bhkCompressedMeshShape {shape_id} has no data"))?;
    let data = nif
        .get_block(data_id)
        .filter(|block| block.type_name == "bhkCompressedMeshShapeData")
        .ok_or_else(|| format!("compressed mesh data block {data_id} is missing or invalid"))?;
    let shape_scale = vec3(shape.get_field("Scale"))
        .filter(|scale| scale.iter().all(|value| value.is_finite()))
        .ok_or_else(|| format!("bhkCompressedMeshShape {shape_id} has an invalid scale"))?;
    let (mut vertices, triangles) = decode_compressed_mesh_data(data)?;
    for vertex in &mut vertices {
        *vertex = transform_point(
            transform,
            [
                vertex[0] * shape_scale[0],
                vertex[1] * shape_scale[1],
                vertex[2] * shape_scale[2],
            ],
        );
    }
    Ok(vec![CompoundChild {
        transform: identity_matrix(),
        kind: CompoundChildKind::CompressedMesh {
            vertices,
            triangles,
        },
    }])
}

/// Decodes a Gamebryo-era `bhkPackedNiTriStripsShape` into the same triangle soup the Skyrim compressed-mesh path
/// produces. Vertices stay in the source's Havok units; callers rescale the finished shape.
fn packed_tri_strips_child(
    nif: &NifFile,
    shape: &NifBlock,
    transform: [[f32; 4]; 4],
    shape_id: usize,
) -> Result<Vec<CompoundChild>, String> {
    let data_id = ref_field(shape, "Data")
        .ok_or_else(|| format!("bhkPackedNiTriStripsShape {shape_id} has no data"))?;
    let data = nif
        .get_block(data_id)
        .filter(|block| block.type_name == "hkPackedNiTriStripsData")
        .ok_or_else(|| format!("packed tri strips data block {data_id} is missing or invalid"))?;
    if numeric(data.get_field("Compressed")).unwrap_or(0) != 0 {
        return Err(format!(
            "packed tri strips data block {data_id} uses compressed vertices"
        ));
    }
    // `Scale` is a Vec4; a zero or non-finite component means unscaled, as the legacy runtime treats it.
    let shape_scale = vec3(shape.get_field("Scale"))
        .unwrap_or([1.0; 3])
        .map(|value| {
            if value.is_finite() && value.abs() > f32::EPSILON {
                value
            } else {
                1.0
            }
        });

    let raw_vertices = compressed_array(data.get_field("Vertices"), "Vertices")?;
    let mut vertices = Vec::with_capacity(raw_vertices.len());
    for (index, value) in raw_vertices.iter().enumerate() {
        let vertex = finite_vec3(value)
            .ok_or_else(|| format!("packed tri strips vertex {index} is invalid"))?;
        vertices.push(transform_point(
            transform,
            [
                vertex[0] * shape_scale[0],
                vertex[1] * shape_scale[1],
                vertex[2] * shape_scale[2],
            ],
        ));
    }

    let raw_triangles = compressed_array(data.get_field("Triangles"), "Triangles")?;
    let mut triangles = Vec::with_capacity(raw_triangles.len());
    for (index, value) in raw_triangles.iter().enumerate() {
        let fields = struct_value(value)
            .ok_or_else(|| format!("packed tri strips triangle {index} is invalid"))?;
        let triangle = strict_triangle(fields.get("Triangle").unwrap_or(value), "Triangles")?;
        validate_local_triangle(triangle, vertices.len(), "Triangles")?;
        triangles.push(triangle);
    }

    if vertices.len() < 3 || triangles.is_empty() {
        return Err(format!(
            "bhkPackedNiTriStripsShape {shape_id} decoded to no triangle geometry"
        ));
    }
    Ok(vec![CompoundChild {
        transform: identity_matrix(),
        kind: CompoundChildKind::CompressedMesh {
            vertices,
            triangles,
        },
    }])
}

/// Decodes a Gamebryo-era `bhkNiTriStripsShape`, which references ordinary `NiTriStripsData` blocks in game units,
/// so `havok_scale` brings them into the source's Havok units.
fn ni_tri_strips_child(
    nif: &NifFile,
    shape: &NifBlock,
    transform: [[f32; 4]; 4],
    shape_id: usize,
    havok_scale: f32,
) -> Result<Vec<CompoundChild>, String> {
    let data_ids = ref_array(shape.get_field("Strips Data"));
    if data_ids.is_empty() {
        return Err(format!("bhkNiTriStripsShape {shape_id} has no strips data"));
    }
    let shape_scale = vec3(shape.get_field("Scale"))
        .unwrap_or([1.0; 3])
        .map(|value| {
            if value.is_finite() && value.abs() > f32::EPSILON {
                value / havok_scale
            } else {
                1.0 / havok_scale
            }
        });

    let mut vertices: Vec<[f32; 3]> = Vec::new();
    let mut triangles: Vec<[u32; 3]> = Vec::new();
    for data_id in data_ids {
        let Some(data) = nif
            .get_block(data_id)
            .filter(|block| block.type_name == "NiTriStripsData")
        else {
            continue;
        };
        let base = u32::try_from(vertices.len())
            .map_err(|_| "bhkNiTriStripsShape has too many vertices".to_string())?;
        let raw_vertices = compressed_array(data.get_field("Vertices"), "Vertices")?;
        for value in raw_vertices {
            let vertex = finite_vec3(value)
                .ok_or_else(|| format!("bhkNiTriStripsShape {shape_id} has an invalid vertex"))?;
            vertices.push(transform_point(
                transform,
                [
                    vertex[0] * shape_scale[0],
                    vertex[1] * shape_scale[1],
                    vertex[2] * shape_scale[2],
                ],
            ));
        }

        let local_count = raw_vertices.len();
        for strip in strip_point_lists(data) {
            for index in 0..strip.len().saturating_sub(2) {
                let triangle = if index % 2 == 0 {
                    [strip[index], strip[index + 1], strip[index + 2]]
                } else {
                    [strip[index], strip[index + 2], strip[index + 1]]
                };
                // Strips use degenerate triangles to stitch runs together.
                if triangle[0] == triangle[1]
                    || triangle[1] == triangle[2]
                    || triangle[0] == triangle[2]
                {
                    continue;
                }
                if triangle.iter().any(|index| *index as usize >= local_count) {
                    return Err(format!(
                        "bhkNiTriStripsShape {shape_id} has an out-of-range strip index"
                    ));
                }
                triangles.push(offset_triangle(base, triangle, shape_id)?);
            }
        }
    }

    if vertices.len() < 3 || triangles.is_empty() {
        return Err(format!(
            "bhkNiTriStripsShape {shape_id} decoded to no triangle geometry"
        ));
    }
    Ok(vec![CompoundChild {
        transform: identity_matrix(),
        kind: CompoundChildKind::CompressedMesh {
            vertices,
            triangles,
        },
    }])
}

/// `Points` is either an array-of-arrays or one flat run sliced by `Strip Lengths`.
fn strip_point_lists(data: &NifBlock) -> Vec<Vec<u32>> {
    let Some(NifValue::Array(items)) = data.get_field("Points") else {
        return Vec::new();
    };
    if items.iter().all(|item| matches!(item, NifValue::Array(_))) {
        return items
            .iter()
            .map(|item| match item {
                NifValue::Array(points) => points
                    .iter()
                    .filter_map(|point| {
                        numeric(Some(point)).and_then(|value| u32::try_from(value).ok())
                    })
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
    }
    let flat: Vec<u32> = items
        .iter()
        .filter_map(|point| numeric(Some(point)).and_then(|value| u32::try_from(value).ok()))
        .collect();
    let lengths = match data.get_field("Strip Lengths") {
        Some(NifValue::Array(values)) => values
            .iter()
            .filter_map(|value| numeric(Some(value)).map(|value| value as usize))
            .collect::<Vec<_>>(),
        _ => vec![flat.len()],
    };
    let mut offset = 0usize;
    lengths
        .into_iter()
        .map(|length| {
            let end = offset.saturating_add(length).min(flat.len());
            let strip = flat[offset..end].to_vec();
            offset = end;
            strip
        })
        .collect()
}

pub fn decode_compressed_mesh_data(
    data: &NifBlock,
) -> Result<(Vec<[f32; 3]>, Vec<[u32; 3]>), String> {
    let big_vert_values = compressed_array(data.get_field("Big Verts"), "Big Verts")?;
    let mut vertices = Vec::with_capacity(big_vert_values.len());
    for (index, value) in big_vert_values.iter().enumerate() {
        vertices.push(
            finite_vec3(value)
                .ok_or_else(|| format!("compressed mesh Big Verts entry {index} is invalid"))?,
        );
    }
    let big_vertex_count = vertices.len();
    let mut triangles = Vec::new();
    for (index, value) in compressed_array(data.get_field("Big Tris"), "Big Tris")?
        .iter()
        .enumerate()
    {
        let fields = struct_value(value)
            .ok_or_else(|| format!("compressed mesh Big Tris entry {index} is invalid"))?;
        let triangle = strict_triangle(fields.get("Triangle").unwrap_or(value), "Big Tris")?;
        validate_local_triangle(triangle, big_vertex_count, "Big Tris")?;
        triangles.push(triangle);
    }
    let transforms = parse_chunk_transforms(data)?;
    let chunks = compressed_struct_array(data.get_field("Chunks"), "Chunks")?;

    for (chunk_index, chunk) in chunks.iter().enumerate() {
        let reference = required_numeric(chunk.get("Reference"), "chunk Reference")?;
        let source = if reference != u16::MAX as u64 {
            let reference_index = usize::try_from(reference).map_err(|_| {
                format!("compressed mesh chunk {chunk_index} reference is too large")
            })?;
            chunks.get(reference_index).copied().ok_or_else(|| {
                format!("compressed mesh chunk {chunk_index} references missing chunk {reference}")
            })?
        } else {
            *chunk
        };
        let offset = vec3(source.get("Offset"))
            .filter(|offset| offset.iter().all(|value| value.is_finite()))
            .ok_or_else(|| format!("compressed mesh chunk {chunk_index} has an invalid offset"))?;
        let transform_index = usize::try_from(required_numeric(
            chunk.get("Transform Index"),
            "chunk Transform Index",
        )?)
        .map_err(|_| format!("compressed mesh chunk {chunk_index} transform index is too large"))?;
        let (translation, rotation) = transforms.get(transform_index).copied().ok_or_else(|| {
            format!(
                "compressed mesh chunk {chunk_index} references missing transform {transform_index}"
            )
        })?;
        let base = u32::try_from(vertices.len())
            .map_err(|_| "compressed mesh has too many vertices".to_string())?;
        let chunk_vertices = compressed_array(source.get("Vertices"), "chunk Vertices")?;
        for (vertex_index, value) in chunk_vertices.iter().enumerate() {
            let encoded = finite_vec3(value).ok_or_else(|| {
                format!("compressed mesh chunk {chunk_index} vertex {vertex_index} is invalid")
            })?;
            let local = [
                encoded[0] / 1000.0 + offset[0],
                encoded[1] / 1000.0 + offset[1],
                encoded[2] / 1000.0 + offset[2],
            ];
            vertices.push(add(rotate_quaternion(local, rotation), translation));
        }

        let local_vertex_count = chunk_vertices.len();
        let indices = compressed_array(source.get("Indices"), "chunk Indices")?
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let local = required_u32(Some(value), "chunk index")?;
                if local as usize >= local_vertex_count {
                    return Err(format!(
                        "compressed mesh chunk {chunk_index} index {index} ({local}) exceeds local vertex count {local_vertex_count}"
                    ));
                }
                Ok(local)
            })
            .collect::<Result<Vec<_>, String>>()?;
        let strip_lengths = compressed_array(source.get("Strip Lengths"), "chunk Strip Lengths")?
            .iter()
            .map(|value| {
                usize::try_from(required_numeric(Some(value), "chunk strip length")?)
                    .map_err(|_| "compressed mesh chunk strip length is too large".to_string())
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut start = 0usize;
        for length in strip_lengths {
            let end = start.checked_add(length).ok_or_else(|| {
                format!("compressed mesh chunk {chunk_index} strip length overflow")
            })?;
            let strip = indices.get(start..end).ok_or_else(|| {
                format!("compressed mesh chunk {chunk_index} has a truncated strip")
            })?;
            for index in 0..strip.len().saturating_sub(2) {
                let triangle = if index % 2 == 0 {
                    [strip[index], strip[index + 1], strip[index + 2]]
                } else {
                    [strip[index], strip[index + 2], strip[index + 1]]
                };
                triangles.push(offset_triangle(base, triangle, chunk_index)?);
            }
            start = end;
        }
        let triangle_indices = &indices[start..];
        if triangle_indices.len() % 3 != 0 {
            return Err(format!(
                "compressed mesh chunk {chunk_index} has a truncated triangle list"
            ));
        }
        triangles.extend(
            triangle_indices
                .chunks_exact(3)
                .map(|tri| offset_triangle(base, [tri[0], tri[1], tri[2]], chunk_index))
                .collect::<Result<Vec<_>, String>>()?,
        );
    }

    if vertices.len() < 3 || triangles.is_empty() {
        return Err("compressed mesh decoded to no triangle geometry".to_string());
    }
    if triangles
        .iter()
        .flatten()
        .any(|index| *index as usize >= vertices.len())
    {
        return Err("compressed mesh contains an out-of-range triangle index".to_string());
    }
    Ok((vertices, triangles))
}

fn parse_chunk_transforms(data: &NifBlock) -> Result<Vec<([f32; 3], [f32; 4])>, String> {
    compressed_struct_array(data.get_field("Chunk Transforms"), "Chunk Transforms")?
        .into_iter()
        .enumerate()
        .map(|(index, fields)| {
            let translation = vec3(fields.get("Translation"))
                .filter(|value| value.iter().all(|component| component.is_finite()))
                .ok_or_else(|| {
                    format!("compressed mesh transform {index} has invalid translation")
                })?;
            let rotation = quaternion(fields.get("Rotation"))
                .and_then(normalize_quaternion)
                .ok_or_else(|| format!("compressed mesh transform {index} has invalid rotation"))?;
            Ok((translation, rotation))
        })
        .collect()
}

fn compressed_array<'a>(
    value: Option<&'a NifValue>,
    field_name: &str,
) -> Result<&'a [NifValue], String> {
    match value {
        Some(NifValue::Array(values)) => Ok(values),
        _ => Err(format!(
            "compressed mesh field {field_name} is not an array"
        )),
    }
}

fn compressed_struct_array<'a>(
    value: Option<&'a NifValue>,
    field_name: &str,
) -> Result<Vec<&'a indexmap::IndexMap<String, NifValue>>, String> {
    compressed_array(value, field_name)?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            struct_value(value).ok_or_else(|| {
                format!("compressed mesh field {field_name} entry {index} is not a struct")
            })
        })
        .collect()
}

fn strict_triangle(value: &NifValue, field_name: &str) -> Result<[u32; 3], String> {
    let fields = struct_value(value)
        .ok_or_else(|| format!("compressed mesh field {field_name} has an invalid triangle"))?;
    Ok([
        required_u32(fields.get("v1"), field_name)?,
        required_u32(fields.get("v2"), field_name)?,
        required_u32(fields.get("v3"), field_name)?,
    ])
}

fn validate_local_triangle(
    triangle: [u32; 3],
    vertex_count: usize,
    field_name: &str,
) -> Result<(), String> {
    if let Some(index) = triangle
        .into_iter()
        .find(|index| *index as usize >= vertex_count)
    {
        return Err(format!(
            "compressed mesh {field_name} index {index} exceeds local vertex count {vertex_count}"
        ));
    }
    Ok(())
}

fn offset_triangle(base: u32, triangle: [u32; 3], chunk_index: usize) -> Result<[u32; 3], String> {
    Ok([
        base.checked_add(triangle[0]).ok_or_else(|| {
            format!("compressed mesh chunk {chunk_index} triangle index overflow")
        })?,
        base.checked_add(triangle[1]).ok_or_else(|| {
            format!("compressed mesh chunk {chunk_index} triangle index overflow")
        })?,
        base.checked_add(triangle[2]).ok_or_else(|| {
            format!("compressed mesh chunk {chunk_index} triangle index overflow")
        })?,
    ])
}

fn required_numeric(value: Option<&NifValue>, field_name: &str) -> Result<u64, String> {
    numeric(value).ok_or_else(|| format!("compressed mesh field {field_name} is invalid"))
}

fn required_u32(value: Option<&NifValue>, field_name: &str) -> Result<u32, String> {
    u32::try_from(required_numeric(value, field_name)?)
        .map_err(|_| format!("compressed mesh field {field_name} exceeds u32"))
}

fn finite_vec3(value: &NifValue) -> Option<[f32; 3]> {
    vec3(Some(value)).filter(|vector| vector.iter().all(|component| component.is_finite()))
}

fn struct_value(value: &NifValue) -> Option<&indexmap::IndexMap<String, NifValue>> {
    match value {
        NifValue::Struct(fields) => Some(fields),
        _ => None,
    }
}

fn polytope_child(
    vertices: Vec<[f32; 3]>,
    transform: [[f32; 4]; 4],
    shape_id: usize,
) -> Result<Vec<CompoundChild>, String> {
    if vertices.len() < 4 || vertices.iter().flatten().any(|value| !value.is_finite()) {
        return Err(format!(
            "collision shape {shape_id} has fewer than four finite vertices"
        ));
    }
    Ok(vec![CompoundChild {
        transform: identity_matrix(),
        kind: CompoundChildKind::Polytope {
            vertices: vertices
                .into_iter()
                .map(|vertex| transform_point(transform, vertex))
                .collect(),
        },
    }])
}

/// Massless bodies, each with an optional FO4 MATT CRC, in one physics system on `parent_id`. A keyframed ANIMSTATIC
/// body rides its NiNode so an animated door's collision moves with it; bodies the keyframed builder rejects stay
/// static on `layer`.
pub(crate) fn install_fixed_collision(
    nif: &mut NifFile,
    parent_id: usize,
    bodies: Vec<SplitBody>,
    animstatic: bool,
    layer: u8,
) -> Result<(), String> {
    let fixed = BodyPolicy::fixed(layer, BodyMotionType::Static);
    if !animstatic {
        return install_collision_bodies(nif, parent_id, bodies, fixed);
    }
    let policy = BodyPolicy::fixed(FO4_ANIMSTATIC_LAYER, BodyMotionType::Keyframed);
    install_collision_bodies(nif, parent_id, bodies.clone(), policy)
        .or_else(|_| install_collision_bodies(nif, parent_id, bodies, fixed))
}

/// Thickness (Havok units, ~0.7 game units) given to a zero-thickness convex, which FO4's hull
/// builder rejects as coplanar.
const FLAT_CONVEX_MIN_EXTENT: f32 = 0.01;
/// One hknpCompressedMeshShape section, the most a compound mesh child can hold.
const COMPOUND_MESH_MAX_VERTICES: usize = 255;
const COMPOUND_MESH_MAX_TRIANGLES: usize = 128;

/// Rework shapes the FO4 builder would reject: flat convexes get a thin slab, and a static compound it cannot
/// serialize becomes a single multi-section compressed mesh.
pub(crate) fn fo4_buildable_shape(
    shape: MultiBodyShape,
    is_static: bool,
) -> Result<MultiBodyShape, String> {
    Ok(match shape {
        MultiBodyShape::Polytope { vertices } => MultiBodyShape::Polytope {
            vertices: thicken_flat_convex(vertices),
        },
        MultiBodyShape::Compound { children } if is_static && !compound_is_buildable(&children) => {
            merge_compound_to_mesh(children)?
        }
        MultiBodyShape::Compound { children } => MultiBodyShape::Compound {
            children: children
                .into_iter()
                .map(|child| CompoundChild {
                    transform: child.transform,
                    kind: match child.kind {
                        CompoundChildKind::Polytope { vertices } => CompoundChildKind::Polytope {
                            vertices: thicken_flat_convex(vertices),
                        },
                        other => other,
                    },
                })
                .collect(),
        },
        other => other,
    })
}

fn thicken_flat_convex(vertices: Vec<[f32; 3]>) -> Vec<[f32; 3]> {
    let vertices = cap_convex_vertices(vertices);
    if vertices.len() < 4
        || havok_native::collision::hull::compute_hull_topology_robust(&vertices).is_ok()
    {
        return vertices;
    }
    crate::fo76_collision::padded_convex_vertices(vertices, FLAT_CONVEX_MIN_EXTENT)
}

/// FO4 hull faces index vertices with a u8; Skyrim convexes can carry more. Farthest-point sampling keeps the
/// extremes, so the reduced hull stays inside the source and loses only facet detail.
fn cap_convex_vertices(vertices: Vec<[f32; 3]>) -> Vec<[f32; 3]> {
    if vertices.len() <= COMPOUND_MESH_MAX_VERTICES {
        return vertices;
    }
    let distance = |a: &[f32; 3], b: &[f32; 3]| (0..3).map(|axis| (a[axis] - b[axis]).powi(2)).sum::<f32>();
    let mut nearest = vec![f32::INFINITY; vertices.len()];
    let mut picked = Vec::with_capacity(COMPOUND_MESH_MAX_VERTICES);
    let mut next = 0;
    while picked.len() < COMPOUND_MESH_MAX_VERTICES {
        picked.push(vertices[next]);
        for (slot, vertex) in nearest.iter_mut().zip(&vertices) {
            *slot = slot.min(distance(vertex, &vertices[next]));
        }
        next = (0..vertices.len()).max_by(|a, b| nearest[*a].total_cmp(&nearest[*b])).unwrap();
    }
    picked
}

fn compound_is_buildable(children: &[CompoundChild]) -> bool {
    let is_mesh = |child: &CompoundChild| match &child.kind {
        CompoundChildKind::CompressedMesh {
            vertices,
            triangles,
        } => Some(
            vertices.len() <= COMPOUND_MESH_MAX_VERTICES
                && triangles.len() <= COMPOUND_MESH_MAX_TRIANGLES,
        ),
        _ => None,
    };
    children.iter().all(|child| is_mesh(child).is_none())
        || children.iter().all(|child| is_mesh(child) == Some(true))
}

fn merge_compound_to_mesh(children: Vec<CompoundChild>) -> Result<MultiBodyShape, String> {
    let mut vertices: Vec<[f32; 3]> = Vec::new();
    let mut triangles: Vec<[u32; 3]> = Vec::new();
    for child in children {
        let (child_vertices, child_triangles) = match child.kind {
            CompoundChildKind::CompressedMesh {
                vertices,
                triangles,
            } => (vertices, triangles),
            CompoundChildKind::Polytope { vertices } => {
                let hull = havok_native::collision::hull::compute_hull_topology_robust(
                    &thicken_flat_convex(vertices),
                )
                .map_err(|error| format!("compound convex child: {error}"))?;
                let triangles =
                    polytope_triangles(&hull.vertices, &hull.planes, &hull.faces, &hull.indices);
                (hull.vertices, triangles)
            }
            CompoundChildKind::SourcePolytope { shape } => {
                let triangles = polytope_triangles(
                    &shape.vertices,
                    &shape.planes,
                    &shape.faces,
                    &shape.indices,
                );
                (shape.vertices, triangles)
            }
        };
        let base = u32::try_from(vertices.len())
            .map_err(|_| "merged compound mesh vertex count exceeds u32".to_string())?;
        vertices.extend(
            child_vertices
                .into_iter()
                .map(|vertex| transform_point(child.transform, vertex)),
        );
        triangles.extend(
            child_triangles
                .into_iter()
                .map(|triangle| triangle.map(|index| index + base)),
        );
    }
    triangles.retain(|triangle| {
        havok_native::collision::compressed_mesh::compressed_triangle_is_safe(&vertices, triangle)
    });
    Ok(MultiBodyShape::CompressedMesh {
        vertices,
        triangles,
    })
}

fn polytope_triangles(
    vertices: &[[f32; 3]],
    planes: &[[f32; 4]],
    faces: &[(u16, u8, u8)],
    indices: &[u8],
) -> Vec<[u32; 3]> {
    let mut triangles = Vec::new();
    for (face_index, &(first, count, _)) in faces.iter().enumerate() {
        let Some(face) = indices.get(first as usize..first as usize + count as usize) else {
            continue;
        };
        let normal = planes
            .get(face_index)
            .map(|plane| [plane[0], plane[1], plane[2]])
            .unwrap_or([0.0; 3]);
        for k in 1..face.len().saturating_sub(1) {
            let triangle = [face[0], face[k], face[k + 1]].map(u32::from);
            if triangle
                .iter()
                .any(|&index| index as usize >= vertices.len())
            {
                continue;
            }
            let [a, b, c] = triangle.map(|index| vertices[index as usize]);
            let facing = cross(subtract(b, a), subtract(c, a));
            let alignment = facing[0] * normal[0] + facing[1] * normal[1] + facing[2] * normal[2];
            triangles.push(if alignment < 0.0 {
                [triangle[0], triangle[2], triangle[1]]
            } else {
                triangle
            });
        }
    }
    triangles
}

/// The first body goes on `parent_id`; a NiNode holds one collision object, so each further body (stairs split off
/// a static mesh, their STAIRHELPER ramps) gets a child node of its own, all in one physics system.
fn install_collision_bodies(
    nif: &mut NifFile,
    parent_id: usize,
    bodies: Vec<SplitBody>,
    policy: BodyPolicy,
) -> Result<(), String> {
    if nif.get_block(parent_id).is_none() {
        return Err(format!("parent block {parent_id} is missing"));
    }
    let is_static = policy.motion_type == BodyMotionType::Static && policy.dynamic_mass.is_none();
    let passable = crate::fo76_collision::is_non_physical_volume_layer(policy.layer);
    let mut owned = Vec::with_capacity(bodies.len());
    for (owner, (shape, material, helper)) in bodies.into_iter().enumerate() {
        // FO4 blocks on a triangle mesh whatever its layer, so a body characters pass through stays one convex volume.
        let shape = if passable
            && matches!(shape, MultiBodyShape::Compound { .. } | MultiBodyShape::CompressedMesh { .. })
        {
            MultiBodyShape::Polytope { vertices: shape_vertices(&shape) }
        } else {
            shape
        };
        owned.push((owner, fo4_buildable_shape(shape, is_static)?, material, helper));
    }
    owned.sort_by_key(|(_, shape, _, _)| {
        matches!(shape, MultiBodyShape::Polytope { .. } | MultiBodyShape::SourcePolytope { .. })
    });
    let mut owners = Vec::with_capacity(owned.len());
    let mut shapes = Vec::with_capacity(owned.len());
    let mut materials = Vec::with_capacity(owned.len());
    let mut helpers = Vec::with_capacity(owned.len());
    for (owner, shape, material, helper) in owned {
        owners.push(owner);
        shapes.push(shape);
        materials.push(material);
        helpers.push(helper);
    }
    let options = BuildOptions {
        friction: policy.friction,
        restitution: policy.restitution,
        layer: policy.layer,
        mass: policy.dynamic_mass.unwrap_or(0.0),
        convex_radius: DEFAULT_COLLISION_RADIUS,
        materials: Vec::new(),
        user_data: None,
        body_props_raw: None,
        mass_distribution: None,
    };
    let trigger = policy.body_flags == Some(FO4_TRIGGER_BODY_FLAGS);
    let metadata: Vec<BodyMeta> = helpers
        .iter()
        .map(|&helper| BodyMeta {
            layer: if helper { crate::legacy_stairs::FO4_STAIRHELPER_LAYER } else { policy.layer },
            motion_type: policy.motion_type,
            body_flags: policy.body_flags,
            material_flags: trigger.then_some(FO4_TRIGGER_MATERIAL_FLAGS),
            material_trigger_type: trigger.then_some(FO4_TRIGGER_TYPE),
            body_mass: policy.dynamic_mass,
            dynamic: Some(policy.dynamic_mass.is_some()),
            ..BodyMeta::default()
        })
        .collect();
    let blob = build_fo4_multi_body_collision(&shapes, &options, Some(&materials), Some(&metadata))
        .map_err(|error| error.to_string())?;
    let summary = havok_native::api::havok_collision_summary(&blob)
        .map_err(|error| format!("FO4 collision validation failed: {error}"))?;
    if summary.contains("\"n_vertices\":0") || summary.contains("\"n_instances\":0") {
        return Err("FO4 collision validation found an empty shape".to_string());
    }

    let mut physics_fields = indexmap::IndexMap::new();
    physics_fields.insert(
        "Binary Data".to_string(),
        crate::cloth::bytes_to_byte_array(&blob),
    );
    let physics_id = nif.add_block("bhkPhysicsSystem", Some(physics_fields));

    for (body_id, owner) in owners.into_iter().enumerate() {
        let target = match (owner, helpers[body_id]) {
            (0, _) => parent_id,
            (_, true) => add_collision_node(nif, parent_id, "StairHelper"),
            (_, false) => add_collision_node(nif, parent_id, "StairsCollision"),
        };
        let mut collision_fields = indexmap::IndexMap::new();
        collision_fields.insert("Flags".to_string(), NifValue::UInt(0x80));
        collision_fields.insert("Target".to_string(), NifValue::Ref(target as i32));
        collision_fields.insert("Data".to_string(), NifValue::Ref(physics_id as i32));
        collision_fields.insert("Body ID".to_string(), NifValue::UInt(body_id as u64));
        let collision_id = nif.add_block("bhkNPCollisionObject", Some(collision_fields));
        nif.blocks[target].set_field("Collision Object", NifValue::Ref(collision_id as i32));
    }
    Ok(())
}

fn add_collision_node(nif: &mut NifFile, parent_id: usize, name: &str) -> usize {
    let node = nif.add_block("NiNode", None);
    let block = &mut nif.blocks[node];
    block.set_field("Name", NifValue::String(name.into()));
    block.set_field("Flags", NifValue::UInt(14));
    block.set_field("Translation", NifValue::Vec3([0.0; 3]));
    block.set_field("Rotation", NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]));
    block.set_field("Scale", NifValue::Float(1.0));
    block.set_field("Controller", NifValue::Ref(-1));
    block.set_field("Collision Object", NifValue::Ref(-1));
    block.set_field("Num Children", NifValue::UInt(0));
    block.set_field("Children", NifValue::Array(vec![]));
    let parent = &mut nif.blocks[parent_id];
    let mut children = match parent.get_field("Children") {
        Some(NifValue::Array(children)) => children.clone(),
        _ => Vec::new(),
    };
    children.push(NifValue::Ref(node as i32));
    parent.set_field("Num Children", NifValue::UInt(children.len() as u64));
    parent.set_field("Children", NifValue::Array(children));
    node
}

fn collect_collision_subtree(nif: &NifFile, block_id: usize, output: &mut HashSet<usize>) {
    if !output.insert(block_id) {
        return;
    }
    let Some(block) = nif.get_block(block_id) else {
        return;
    };
    let fields: &[&str] = match block.type_name.as_str() {
        "bhkCollisionObject" | "bhkBlendCollisionObject" | "bhkSPCollisionObject" => &["Body"],
        "bhkRigidBody" | "bhkRigidBodyT" => &["Shape", "Constraints"],
        "bhkSimpleShapePhantom" => &["Shape"],
        "bhkListShape" => &["Sub Shapes"],
        "bhkTransformShape" | "bhkConvexTransformShape" | "bhkMoppBvTreeShape" => &["Shape"],
        "bhkCompressedMeshShape" => &["Data"],
        _ => &[],
    };
    for field in fields {
        if *field == "Constraints" {
            for child in ref_array(block.get_field(field)) {
                collect_collision_subtree(nif, child, output);
            }
        } else if *field == "Sub Shapes" {
            for child in ref_array(block.get_field(field)) {
                collect_collision_subtree(nif, child, output);
            }
        } else if let Some(child) = ref_field(block, field) {
            collect_collision_subtree(nif, child, output);
        }
    }
}

fn remapped_id(old_id: usize, removed: &HashSet<usize>) -> usize {
    old_id - removed.iter().filter(|id| **id < old_id).count()
}

fn box_vertices(half: [f32; 3]) -> Vec<[f32; 3]> {
    let [x, y, z] = half;
    vec![
        [-x, -y, -z],
        [x, -y, -z],
        [-x, y, -z],
        [x, y, -z],
        [-x, -y, z],
        [x, -y, z],
        [-x, y, z],
        [x, y, z],
    ]
}

fn sphere_vertices(radius: f32) -> Vec<[f32; 3]> {
    vec![
        [radius, 0.0, 0.0],
        [-radius, 0.0, 0.0],
        [0.0, radius, 0.0],
        [0.0, -radius, 0.0],
        [0.0, 0.0, radius],
        [0.0, 0.0, -radius],
    ]
}

fn capsule_vertices(a: [f32; 3], b: [f32; 3], radius: f32) -> Vec<[f32; 3]> {
    let axis = normalize(subtract(b, a)).unwrap_or([0.0, 0.0, 1.0]);
    let seed = if axis[2].abs() < 0.9 {
        [0.0, 0.0, 1.0]
    } else {
        [0.0, 1.0, 0.0]
    };
    let tangent = normalize(cross(axis, seed)).unwrap_or([1.0, 0.0, 0.0]);
    let bitangent = normalize(cross(axis, tangent)).unwrap_or([0.0, 1.0, 0.0]);
    let mut vertices = Vec::with_capacity(18);
    for center in [a, b] {
        for index in 0..8 {
            let angle = index as f32 * std::f32::consts::TAU / 8.0;
            vertices.push(add(
                center,
                add(
                    scale(tangent, radius * angle.cos()),
                    scale(bitangent, radius * angle.sin()),
                ),
            ));
        }
    }
    vertices.push(subtract(a, scale(axis, radius)));
    vertices.push(add(b, scale(axis, radius)));
    vertices
}

fn vec4_array(value: Option<&NifValue>) -> Vec<[f32; 3]> {
    match value {
        Some(NifValue::Array(values)) => values
            .iter()
            .filter_map(|value| vec3(Some(value)))
            .collect(),
        _ => Vec::new(),
    }
}

fn vec3(value: Option<&NifValue>) -> Option<[f32; 3]> {
    match value {
        Some(NifValue::Vec3(value)) => Some(*value),
        Some(NifValue::Vec4(value)) => Some([value[0], value[1], value[2]]),
        Some(NifValue::Struct(fields)) => Some([
            float(fields.get("x"))?,
            float(fields.get("y"))?,
            float(fields.get("z"))?,
        ]),
        _ => None,
    }
}

fn matrix44(value: Option<&NifValue>) -> Option<[[f32; 4]; 4]> {
    match value {
        Some(NifValue::Matrix44(value)) => Some(*value),
        Some(NifValue::Struct(fields)) => Some([
            [
                float(fields.get("m11"))?,
                float(fields.get("m12"))?,
                float(fields.get("m13"))?,
                float(fields.get("m14"))?,
            ],
            [
                float(fields.get("m21"))?,
                float(fields.get("m22"))?,
                float(fields.get("m23"))?,
                float(fields.get("m24"))?,
            ],
            [
                float(fields.get("m31"))?,
                float(fields.get("m32"))?,
                float(fields.get("m33"))?,
                float(fields.get("m34"))?,
            ],
            [
                float(fields.get("m41"))?,
                float(fields.get("m42"))?,
                float(fields.get("m43"))?,
                float(fields.get("m44"))?,
            ],
        ]),
        _ => None,
    }
}

fn quaternion(value: Option<&NifValue>) -> Option<[f32; 4]> {
    match value {
        Some(NifValue::Quaternion(value)) | Some(NifValue::Vec4(value)) => Some(*value),
        Some(NifValue::Struct(fields)) => Some([
            float(fields.get("x"))?,
            float(fields.get("y"))?,
            float(fields.get("z"))?,
            float(fields.get("w"))?,
        ]),
        _ => None,
    }
}

fn normalize_quaternion(value: [f32; 4]) -> Option<[f32; 4]> {
    if value.iter().any(|component| !component.is_finite()) {
        return None;
    }
    let length_squared = value
        .iter()
        .map(|component| component * component)
        .sum::<f32>();
    if length_squared <= f32::EPSILON {
        return None;
    }
    let inverse_length = length_squared.sqrt().recip();
    Some([
        value[0] * inverse_length,
        value[1] * inverse_length,
        value[2] * inverse_length,
        value[3] * inverse_length,
    ])
}

fn rotate_quaternion(point: [f32; 3], quaternion: [f32; 4]) -> [f32; 3] {
    let vector = [quaternion[0], quaternion[1], quaternion[2]];
    let uv = cross(vector, point);
    let uuv = cross(vector, uv);
    add(point, add(scale(uv, 2.0 * quaternion[3]), scale(uuv, 2.0)))
}

fn identity_matrix() -> [[f32; 4]; 4] {
    CompoundChild::identity_transform()
}

fn multiply_matrix(left: [[f32; 4]; 4], right: [[f32; 4]; 4]) -> [[f32; 4]; 4] {
    let mut output = [[0.0; 4]; 4];
    for row in 0..4 {
        for col in 0..4 {
            output[row][col] = (0..4)
                .map(|index| left[row][index] * right[index][col])
                .sum();
        }
    }
    output
}

fn transform_point(matrix: [[f32; 4]; 4], point: [f32; 3]) -> [f32; 3] {
    [
        matrix[0][0] * point[0] + matrix[0][1] * point[1] + matrix[0][2] * point[2] + matrix[0][3],
        matrix[1][0] * point[0] + matrix[1][1] * point[1] + matrix[1][2] * point[2] + matrix[1][3],
        matrix[2][0] * point[0] + matrix[2][1] * point[1] + matrix[2][2] * point[2] + matrix[2][3],
    ]
}

fn ref_field(block: &NifBlock, name: &str) -> Option<usize> {
    let value = block.get_field(name)?;
    let id = value.as_i64();
    (id >= 0).then_some(id as usize)
}

fn ref_array(value: Option<&NifValue>) -> Vec<usize> {
    match value {
        Some(NifValue::Array(values)) => values
            .iter()
            .filter_map(|value| {
                let id = value.as_i64();
                (id >= 0).then_some(id as usize)
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn struct_field(value: Option<&NifValue>) -> Option<&indexmap::IndexMap<String, NifValue>> {
    match value {
        Some(NifValue::Struct(fields)) => Some(fields),
        _ => None,
    }
}

fn numeric(value: Option<&NifValue>) -> Option<u64> {
    match value {
        Some(NifValue::UInt(value)) => Some(*value),
        Some(NifValue::Int(value)) if *value >= 0 => Some(*value as u64),
        _ => None,
    }
}

fn float(value: Option<&NifValue>) -> Option<f32> {
    match value {
        Some(NifValue::Float(value)) => Some(*value as f32),
        Some(NifValue::Int(value)) => Some(*value as f32),
        Some(NifValue::UInt(value)) => Some(*value as f32),
        _ => None,
    }
}

fn add(left: [f32; 3], right: [f32; 3]) -> [f32; 3] {
    [left[0] + right[0], left[1] + right[1], left[2] + right[2]]
}

fn subtract(left: [f32; 3], right: [f32; 3]) -> [f32; 3] {
    [left[0] - right[0], left[1] - right[1], left[2] - right[2]]
}

fn dot(left: [f32; 3], right: [f32; 3]) -> f32 {
    left[0] * right[0] + left[1] * right[1] + left[2] * right[2]
}

fn scale(value: [f32; 3], factor: f32) -> [f32; 3] {
    [value[0] * factor, value[1] * factor, value[2] * factor]
}

fn normalize(value: [f32; 3]) -> Option<[f32; 3]> {
    let length = (value[0] * value[0] + value[1] * value[1] + value[2] * value[2]).sqrt();
    (length > f32::EPSILON).then(|| scale(value, length.recip()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;

    fn fixed_body_info() -> NifValue {
        NifValue::Struct(IndexMap::from([
            (
                "Motion System".to_string(),
                NifValue::UInt(SOURCE_FIXED_MOTION),
            ),
            ("Mass".to_string(), NifValue::Float(0.0)),
        ]))
    }

    fn attach_fixed_collision(nif: &mut NifFile, shape_id: usize) {
        let body_id = nif.add_block(
            "bhkRigidBodyT",
            Some(IndexMap::from([
                ("Shape".to_string(), NifValue::Ref(shape_id as i32)),
                ("Rigid Body Info:2010".to_string(), fixed_body_info()),
                ("Num Constraints".to_string(), NifValue::UInt(0)),
            ])),
        );
        let collision_id = nif.add_block(
            "bhkCollisionObject",
            Some(IndexMap::from([
                ("Target".to_string(), NifValue::Ref(0)),
                ("Body".to_string(), NifValue::Ref(body_id as i32)),
            ])),
        );
        nif.blocks[0].set_field("Collision Object", NifValue::Ref(collision_id as i32));
    }

    fn physics_blob(nif: &NifFile) -> Vec<u8> {
        let physics = nif
            .blocks
            .iter()
            .find(|block| block.type_name == "bhkPhysicsSystem")
            .expect("physics system");
        crate::cloth::byte_array_to_bytes(physics.get_field("Binary Data").expect("binary data"))
            .expect("blob")
    }

    fn encoded_vertex(x: u64, y: u64, z: u64) -> NifValue {
        NifValue::Struct(IndexMap::from([
            ("x".to_string(), NifValue::UInt(x)),
            ("y".to_string(), NifValue::UInt(y)),
            ("z".to_string(), NifValue::UInt(z)),
        ]))
    }

    fn chunk_transform(translation: [f32; 4], rotation: [f32; 4]) -> NifValue {
        NifValue::Struct(IndexMap::from([
            ("Translation".to_string(), NifValue::Vec4(translation)),
            ("Rotation".to_string(), NifValue::Quaternion(rotation)),
        ]))
    }

    fn compressed_chunk(
        reference: u64,
        transform_index: u64,
        vertices: Vec<NifValue>,
        indices: Vec<NifValue>,
        strip_lengths: Vec<NifValue>,
    ) -> NifValue {
        NifValue::Struct(IndexMap::from([
            ("Offset".to_string(), NifValue::Vec4([0.0, 0.0, 0.0, 0.0])),
            ("Reference".to_string(), NifValue::UInt(reference)),
            (
                "Transform Index".to_string(),
                NifValue::UInt(transform_index),
            ),
            ("Vertices".to_string(), NifValue::Array(vertices)),
            ("Indices".to_string(), NifValue::Array(indices)),
            ("Strip Lengths".to_string(), NifValue::Array(strip_lengths)),
        ]))
    }

    fn compressed_data_fields(
        big_verts: Vec<NifValue>,
        big_tris: Vec<NifValue>,
        transforms: Vec<NifValue>,
        chunks: Vec<NifValue>,
    ) -> IndexMap<String, NifValue> {
        IndexMap::from([
            ("Big Verts".to_string(), NifValue::Array(big_verts)),
            ("Big Tris".to_string(), NifValue::Array(big_tris)),
            ("Chunk Transforms".to_string(), NifValue::Array(transforms)),
            ("Chunks".to_string(), NifValue::Array(chunks)),
        ])
    }

    fn big_triangle(v1: u64, v2: u64, v3: u64) -> NifValue {
        NifValue::Struct(IndexMap::from([(
            "Triangle".to_string(),
            NifValue::Struct(IndexMap::from([
                ("v1".to_string(), NifValue::UInt(v1)),
                ("v2".to_string(), NifValue::UInt(v2)),
                ("v3".to_string(), NifValue::UInt(v3)),
            ])),
        )]))
    }

    fn compressed_data_block(fields: IndexMap<String, NifValue>) -> NifBlock {
        let mut block = NifBlock::new(0, "bhkCompressedMeshShapeData");
        block.fields = fields;
        block
    }

    fn installed_summary(shape: MultiBodyShape) -> String {
        let mut nif = NifFile::new("fo4");
        let parent_id = nif.add_block("NiNode", None);
        install_fixed_collision(&mut nif, parent_id, vec![(shape, None, false)], false, FO4_STATIC_LAYER)
            .expect("install collision");
        let physics = nif
            .blocks
            .iter()
            .find(|block| block.type_name == "bhkPhysicsSystem")
            .expect("physics system");
        let bytes = crate::cloth::byte_array_to_bytes(physics.get_field("Binary Data").unwrap())
            .expect("blob");
        havok_native::api::havok_collision_summary(&bytes).expect("summary")
    }

    fn grid_mesh(size: u32, z: f32) -> CompoundChildKind {
        let vertices = (0..=size)
            .flat_map(|y| (0..=size).map(move |x| [x as f32 * 0.1, y as f32 * 0.1, z]))
            .collect();
        let row = size + 1;
        let triangles = (0..size)
            .flat_map(|y| {
                (0..size).flat_map(move |x| {
                    let i = y * row + x;
                    [[i, i + 1, i + row + 1], [i, i + row + 1, i + row]]
                })
            })
            .collect();
        CompoundChildKind::CompressedMesh {
            vertices,
            triangles,
        }
    }

    #[test]
    fn a_stairs_body_gets_its_own_node_in_the_parents_physics_system() {
        let CompoundChildKind::CompressedMesh { vertices, triangles } = grid_mesh(4, 0.0) else {
            unreachable!()
        };
        let metal_stairs = 0xC0EB_623D_u32;
        let mut nif = NifFile::new("fo4");
        let parent_id = nif.add_block("NiNode", None);
        let bodies = vec![
            (MultiBodyShape::Polytope { vertices: box_vertices([0.5, 0.5, 0.5]) }, None, false),
            (MultiBodyShape::CompressedMesh { vertices, triangles }, Some(metal_stairs), false),
            (MultiBodyShape::Polytope { vertices: box_vertices([0.5, 0.5, 0.1]) }, Some(metal_stairs), true),
        ];
        install_fixed_collision(&mut nif, parent_id, bodies, false, FO4_STATIC_LAYER).expect("install collision");

        let collisions: Vec<&NifBlock> =
            nif.blocks.iter().filter(|block| block.type_name == "bhkNPCollisionObject").collect();
        assert_eq!(collisions.len(), 3);
        assert!(collisions.iter().all(|block| ref_field(block, "Data") == ref_field(collisions[0], "Data")));
        let on = |node: usize| {
            let collision = collisions.iter().find(|block| ref_field(block, "Target") == Some(node)).unwrap();
            numeric(collision.get_field("Body ID"))
        };
        let (stairs_node, helper_node) = (named_node(&nif, "StairsCollision"), named_node(&nif, "StairHelper"));
        assert_eq!(ref_array(nif.blocks[parent_id].get_field("Children")), vec![stairs_node, helper_node]);
        assert_eq!((on(stairs_node), on(parent_id), on(helper_node)), (Some(0), Some(1), Some(2)));
        let summary: serde_json::Value = serde_json::from_str(
            &havok_native::api::havok_collision_summary(&physics_blob(&nif)).unwrap(),
        )
        .unwrap();
        assert_eq!(summary["bodies"][0]["material_crc"], metal_stairs);
        assert_eq!(summary["bodies"][0]["layer"], 1);
        assert_ne!(summary["bodies"][1]["material_crc"], metal_stairs);
        assert_eq!(summary["bodies"][1]["layer"], 1);
        assert_eq!(summary["bodies"][2]["layer"], u64::from(crate::legacy_stairs::FO4_STAIRHELPER_LAYER));
        assert!(crate::legacy_stairs::output_has_stairs(&nif));
    }

    const SKY_WOOD: u64 = 500_811_281;
    const SKY_STAIRS_WOOD: u64 = 1_461_712_277;
    const FO4_WOOD: u32 = 0x1DD9_C611;
    const FO4_WOOD_STAIRS: u32 = 0x7000_682E;

    /// A compressed mesh under a MOPP whose first chunk is the wood walkway and whose second climbs to it in two
    /// 18-unit steps from the ground. Quads are in thousandths of a Havok unit.
    fn walkway_stairs(chunk_materials: [u64; 2]) -> NifFile {
        let quad_chunk = |material_index: u64, quads: &[[[u64; 3]; 4]]| {
            let vertices = quads.iter().flatten().map(|&[x, y, z]| encoded_vertex(x, y, z)).collect();
            let indices = (0..quads.len() as u64)
                .flat_map(|quad| [0, 1, 2, 0, 2, 3].map(|corner| NifValue::UInt(4 * quad + corner)))
                .collect();
            let NifValue::Struct(mut chunk) = compressed_chunk(u16::MAX as u64, 0, vertices, indices, Vec::new())
            else {
                unreachable!()
            };
            chunk.insert("Material Index".to_string(), NifValue::UInt(material_index));
            NifValue::Struct(chunk)
        };
        let flat = |x0, x1, z| [[x0, 0, z], [x1, 0, z], [x1, 1000, z], [x0, 1000, z]];
        let riser = |x, z0, z1| [[x, 0, z0], [x, 1000, z0], [x, 1000, z1], [x, 0, z1]];
        let walkway = quad_chunk(0, &[flat(1750, 2750, 520)]);
        let flight = quad_chunk(
            1,
            &[flat(0, 700, 0), riser(700, 0, 260), flat(700, 1050, 260), riser(1050, 260, 520), flat(1050, 1750, 520)],
        );
        let mut fields = compressed_data_fields(
            Vec::new(),
            Vec::new(),
            vec![chunk_transform([0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0])],
            vec![walkway, flight],
        );
        fields.insert(
            "Chunk Materials".to_string(),
            NifValue::Array(
                chunk_materials
                    .map(|crc| NifValue::Struct(IndexMap::from([("Material".to_string(), NifValue::UInt(crc))])))
                    .to_vec(),
            ),
        );
        let mut nif = NifFile::new("skyrimse");
        let root = nif.add_block("NiNode", None);
        nif.blocks[root].set_field("Children", NifValue::Array(Vec::new()));
        let data_id = nif.add_block("bhkCompressedMeshShapeData", Some(fields));
        let compressed_id = nif.add_block(
            "bhkCompressedMeshShape",
            Some(IndexMap::from([
                ("Data".to_string(), NifValue::Ref(data_id as i32)),
                ("Scale".to_string(), NifValue::Vec4([1.0, 1.0, 1.0, 0.0])),
            ])),
        );
        let mopp_id = nif.add_block(
            "bhkMoppBvTreeShape",
            Some(IndexMap::from([("Shape".to_string(), NifValue::Ref(compressed_id as i32))])),
        );
        attach_fixed_collision(&mut nif, mopp_id);
        nif
    }

    fn walkway_bodies(chunk_materials: [u64; 2]) -> Vec<(u64, u64)> {
        let mut nif = walkway_stairs(chunk_materials);
        let report = bridge_static_collision(&mut nif);
        assert_eq!((report.converted, report.stripped), (1, 0), "{:?}", report.warnings);
        assert!(crate::legacy_stairs::output_has_stairs(&nif));
        let stairs_node = named_node(&nif, "StairsCollision");
        assert_eq!(ref_array(nif.blocks[0].get_field("Children")), vec![stairs_node]);
        summary_bodies(&nif, 0)
            .iter()
            .map(|body| (body["material_crc"].as_u64().unwrap(), body["layer"].as_u64().unwrap()))
            .collect()
    }

    #[test]
    fn skyrim_steps_without_a_stairs_material_are_found_by_their_shape() {
        let static_layer = 1;
        assert_eq!(
            walkway_bodies([SKY_WOOD, SKY_WOOD]),
            [(u64::from(FO4_WOOD), static_layer), (u64::from(FO4_WOOD_STAIRS), static_layer)]
        );
    }

    #[test]
    fn skyrim_stairs_on_a_layer_characters_pass_through_stay_one_body() {
        let mut nif = walkway_stairs([SKY_WOOD, SKY_STAIRS_WOOD]);
        let body = nif.find_blocks("bhkRigidBodyT")[0];
        let noncollidable = IndexMap::from([("Layer:SK".to_string(), NifValue::UInt(15))]);
        nif.blocks[body].set_field("Havok Filter", NifValue::Struct(noncollidable));
        let report = bridge_static_collision(&mut nif);
        assert_eq!((report.converted, report.stripped), (1, 0), "{:?}", report.warnings);
        assert_eq!(nif.find_blocks("bhkNPCollisionObject").len(), 1);
        assert_eq!(summary_bodies(&nif, 0)[0]["layer"], 15);
    }

    #[test]
    fn flat_convex_gets_thin_slab_keeping_its_footprint() {
        let pane = vec![
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 0.0, 2.0],
            [1.0, 0.0, 2.0],
        ];
        let MultiBodyShape::Polytope { vertices } =
            fo4_buildable_shape(MultiBodyShape::Polytope { vertices: pane }, true).unwrap()
        else {
            panic!("polytope expected");
        };
        let span = |axis: usize| {
            let values = vertices.iter().map(|v| v[axis]);
            values.clone().fold(f32::MIN, f32::max) - values.fold(f32::MAX, f32::min)
        };
        assert_eq!((span(0), span(2)), (1.0, 2.0));
        assert!(
            (span(1) - FLAT_CONVEX_MIN_EXTENT).abs() < 1e-6,
            "{}",
            span(1)
        );
        assert!(
            installed_summary(MultiBodyShape::Polytope { vertices })
                .contains("hknpConvexPolytopeShape")
        );
    }

    #[test]
    fn unbuildable_static_compounds_become_one_compressed_mesh() {
        let cube = CompoundChildKind::Polytope {
            vertices: box_vertices([0.5, 0.5, 0.5]),
        };
        let mixed = vec![
            CompoundChild {
                transform: identity_matrix(),
                kind: cube,
            },
            CompoundChild {
                transform: identity_matrix(),
                kind: grid_mesh(2, 1.0),
            },
        ];
        let oversized = vec![
            CompoundChild {
                transform: identity_matrix(),
                kind: grid_mesh(20, 0.0),
            },
            CompoundChild {
                transform: identity_matrix(),
                kind: grid_mesh(2, 1.0),
            },
        ];
        for children in [mixed, oversized] {
            let expected_triangles: usize = children
                .iter()
                .map(|child| match &child.kind {
                    CompoundChildKind::CompressedMesh { triangles, .. } => triangles.len(),
                    _ => 12,
                })
                .sum();
            let MultiBodyShape::CompressedMesh { triangles, .. } = fo4_buildable_shape(
                MultiBodyShape::Compound {
                    children: children.clone(),
                },
                true,
            )
            .unwrap() else {
                panic!("compressed mesh expected");
            };
            assert_eq!(triangles.len(), expected_triangles);
            assert!(
                installed_summary(MultiBodyShape::Compound { children })
                    .contains("hknpCompressedMeshShape")
            );
        }
    }

    #[test]
    fn static_box_bridge_builds_fo4_np_collision() {
        let mut nif = NifFile::new("skyrimse");
        let mut box_fields = IndexMap::new();
        box_fields.insert("Dimensions".to_string(), NifValue::Vec3([1.0, 2.0, 3.0]));
        let shape_id = nif.add_block("bhkBoxShape", Some(box_fields));

        let mut body_fields = IndexMap::new();
        body_fields.insert("Shape".to_string(), NifValue::Ref(shape_id as i32));
        body_fields.insert("Rigid Body Info:2010".to_string(), fixed_body_info());
        body_fields.insert("Num Constraints".to_string(), NifValue::UInt(0));
        let body_id = nif.add_block("bhkRigidBody", Some(body_fields));

        let mut collision_fields = IndexMap::new();
        collision_fields.insert("Target".to_string(), NifValue::Ref(0));
        collision_fields.insert("Body".to_string(), NifValue::Ref(body_id as i32));
        let collision_id = nif.add_block("bhkCollisionObject", Some(collision_fields));
        nif.blocks[0].set_field("Collision Object", NifValue::Ref(collision_id as i32));

        let report = bridge_static_collision(&mut nif);
        assert_eq!(report.converted, 1, "{:?}", report.warnings);
        assert_eq!(report.stripped, 0);
        assert!(
            nif.blocks
                .iter()
                .any(|block| block.type_name == "bhkNPCollisionObject")
        );
        let physics = nif
            .blocks
            .iter()
            .find(|block| block.type_name == "bhkPhysicsSystem")
            .expect("physics system");
        let bytes = crate::cloth::byte_array_to_bytes(
            physics.get_field("Binary Data").expect("binary data"),
        )
        .expect("blob");
        let summary = havok_native::api::havok_collision_summary(&bytes).expect("summary");
        assert!(summary.contains("hknpConvexPolytopeShape"));
    }

    #[test]
    fn animated_doors_and_trap_blades_build_keyframed_fo4_collision() {
        assert_animated_body_is_keyframed(FO4_ANIMSTATIC_LAYER, FO4_ANIMSTATIC_LAYER);
        assert_animated_body_is_keyframed(SOURCE_TRAP_LAYER, crate::fo76_collision::FO4_TRIGGER_LAYER);
    }

    fn assert_animated_body_is_keyframed(layer: u8, expected: u8) {
        let mut nif = NifFile::new("skyrimse");
        let shape_id = nif.add_block(
            "bhkBoxShape",
            Some(IndexMap::from([(
                "Dimensions".to_string(),
                NifValue::Vec3([1.0, 2.0, 3.0]),
            )])),
        );
        let mut info = match fixed_body_info() {
            NifValue::Struct(fields) => fields,
            _ => unreachable!(),
        };
        info.insert(
            "Translation".to_string(),
            NifValue::Vec4([4.0, 5.0, 6.0, 0.0]),
        );
        info.insert(
            "Rotation".to_string(),
            NifValue::Quaternion([0.0, 0.0, 0.0, 1.0]),
        );
        info.insert(
            "Motion System".to_string(),
            NifValue::UInt(SOURCE_BOX_MOTION),
        );
        let body_id = nif.add_block(
            "bhkRigidBodyT",
            Some(IndexMap::from([
                ("Shape".to_string(), NifValue::Ref(shape_id as i32)),
                (
                    "Havok Filter".to_string(),
                    NifValue::Struct(IndexMap::from([(
                        "Layer:SK".to_string(),
                        NifValue::UInt(layer.into()),
                    )])),
                ),
                ("Rigid Body Info:2010".to_string(), NifValue::Struct(info)),
                ("Num Constraints".to_string(), NifValue::UInt(0)),
            ])),
        );
        let collision_id = nif.add_block(
            "bhkCollisionObject",
            Some(IndexMap::from([
                ("Target".to_string(), NifValue::Ref(0)),
                ("Body".to_string(), NifValue::Ref(body_id as i32)),
            ])),
        );
        nif.blocks[0].set_field("Collision Object", NifValue::Ref(collision_id as i32));

        assert_eq!(
            transform_point(legacy_body_transform(&nif.blocks[body_id]), [0.0; 3]),
            [4.0, 5.0, 6.0]
        );
        let report = bridge_static_collision(&mut nif);

        assert_eq!(report.converted, 1, "{:?}", report.warnings);
        assert_eq!(report.stripped, 0, "{:?}", report.warnings);
        assert!(
            nif.blocks
                .iter()
                .any(|block| block.type_name == "bhkNPCollisionObject")
        );
        let summary: serde_json::Value = serde_json::from_str(
            &havok_native::api::havok_collision_summary(&physics_blob(&nif)).expect("summary"),
        )
        .expect("summary JSON");
        assert_eq!(summary["bodies"][0]["layer"], expected);
        assert_eq!(summary["bodies"][0]["motion_id"], 0);
    }

    #[test]
    fn dynamic_body_keeps_its_mass_instead_of_turning_static() {
        let mut nif = NifFile::new("skyrimse");
        let shape_id = nif.add_block("bhkSphereShape", None);
        nif.blocks[shape_id].set_field("Radius", NifValue::Float(1.0));
        let mut info = match fixed_body_info() {
            NifValue::Struct(fields) => fields,
            _ => unreachable!(),
        };
        info.insert("Motion System".to_string(), NifValue::UInt(1));
        info.insert("Mass".to_string(), NifValue::Float(2.0));
        let body_id = nif.add_block(
            "bhkRigidBodyT",
            Some(IndexMap::from([
                ("Shape".to_string(), NifValue::Ref(shape_id as i32)),
                ("Rigid Body Info:2010".to_string(), NifValue::Struct(info)),
                ("Num Constraints".to_string(), NifValue::UInt(0)),
            ])),
        );
        let collision_id = nif.add_block(
            "bhkCollisionObject",
            Some(IndexMap::from([
                ("Target".to_string(), NifValue::Ref(0)),
                ("Body".to_string(), NifValue::Ref(body_id as i32)),
            ])),
        );
        nif.blocks[0].set_field("Collision Object", NifValue::Ref(collision_id as i32));

        let report = bridge_static_collision(&mut nif);
        assert_eq!((report.converted, report.stripped), (1, 0), "{:?}", report.warnings);
        assert!(
            !nif.blocks
                .iter()
                .any(|block| block.type_name == "bhkCollisionObject")
        );
        let body = &summary_bodies(&nif, 0)[0];
        assert_ne!(body["motion_id"], i32::MAX);
        assert!((body["inverse_mass"].as_f64().unwrap() - 0.5).abs() < 1e-5, "{body}");
    }

    #[test]
    fn compressed_mesh_floor_builds_fo4_static_triangle_collision() {
        let mut nif = NifFile::new("skyrimse");
        let vertex = |x, y, z| {
            NifValue::Struct(IndexMap::from([
                ("x".to_string(), NifValue::UInt(x)),
                ("y".to_string(), NifValue::UInt(y)),
                ("z".to_string(), NifValue::UInt(z)),
            ]))
        };
        let data_id = nif.add_block(
            "bhkCompressedMeshShapeData",
            Some(IndexMap::from([
                ("Big Verts".to_string(), NifValue::Array(Vec::new())),
                ("Big Tris".to_string(), NifValue::Array(Vec::new())),
                (
                    "Chunk Transforms".to_string(),
                    NifValue::Array(vec![NifValue::Struct(IndexMap::from([
                        (
                            "Translation".to_string(),
                            NifValue::Vec4([0.0, 0.0, 0.0, 1.0]),
                        ),
                        (
                            "Rotation".to_string(),
                            NifValue::Quaternion([0.0, 0.0, 0.0, 1.0]),
                        ),
                    ]))]),
                ),
                (
                    "Chunks".to_string(),
                    NifValue::Array(vec![NifValue::Struct(IndexMap::from([
                        ("Offset".to_string(), NifValue::Vec4([-2.0, -2.0, 0.0, 0.0])),
                        ("Reference".to_string(), NifValue::UInt(u16::MAX as u64)),
                        ("Transform Index".to_string(), NifValue::UInt(0)),
                        (
                            "Vertices".to_string(),
                            NifValue::Array(vec![
                                vertex(0, 0, 0),
                                vertex(4000, 0, 0),
                                vertex(4000, 4000, 0),
                                vertex(0, 4000, 0),
                            ]),
                        ),
                        (
                            "Indices".to_string(),
                            NifValue::Array(
                                vec![0, 1, 2, 0, 2, 3]
                                    .into_iter()
                                    .map(NifValue::UInt)
                                    .collect(),
                            ),
                        ),
                        (
                            "Strip Lengths".to_string(),
                            NifValue::Array(vec![NifValue::UInt(3)]),
                        ),
                    ]))]),
                ),
            ])),
        );
        let compressed_id = nif.add_block(
            "bhkCompressedMeshShape",
            Some(IndexMap::from([
                ("Data".to_string(), NifValue::Ref(data_id as i32)),
                ("Scale".to_string(), NifValue::Vec4([1.0, 1.0, 1.0, 0.0])),
            ])),
        );
        let mopp_id = nif.add_block(
            "bhkMoppBvTreeShape",
            Some(IndexMap::from([(
                "Shape".to_string(),
                NifValue::Ref(compressed_id as i32),
            )])),
        );
        attach_fixed_collision(&mut nif, mopp_id);

        let report = bridge_static_collision(&mut nif);
        assert_eq!(report.converted, 1, "{:?}", report.warnings);
        assert_eq!(report.stripped, 0);
        let decoded = havok_native::collision::parse_fo4_compressed_mesh(&physics_blob(&nif))
            .expect("decode FO4 compressed mesh");
        assert_eq!(
            decoded
                .sections
                .iter()
                .map(|section| section.triangles.len())
                .sum::<usize>(),
            2
        );
        assert!(decoded.sections.iter().all(|section| {
            section
                .vertices
                .iter()
                .all(|vertex| vertex[2].abs() < 0.001)
        }));
    }

    #[test]
    fn massless_body_keeps_its_source_layer() {
        // A fixed NONCOLLIDABLE box the player walks through (a flower). Rocks, trees and terrain stay
        // solid; UNIDENTIFIED and WARD (FO4 CLUTTERLARGE) fall back to STATIC.
        for (layer, expected) in [(15, 15), (1, 1), (9, 9), (13, 13), (0, 1), (29, 1)] {
            let mut nif = NifFile::new("skyrimse");
            nif.add_block("NiNode", None);
            let box_id = nif.add_block(
                "bhkBoxShape",
                Some(IndexMap::from([("Dimensions".to_string(), NifValue::Vec3([0.5, 0.5, 0.5]))])),
            );
            attach_fixed_collision(&mut nif, box_id);
            let body = nif.find_blocks("bhkRigidBodyT")[0];
            nif.blocks[body].set_field(
                "Havok Filter",
                NifValue::Struct(IndexMap::from([("Layer:SK".to_string(), NifValue::UInt(layer))])),
            );
            let report = bridge_static_collision(&mut nif);
            assert_eq!(report.converted, 1, "{:?}", report.warnings);
            assert_eq!(summary_bodies(&nif, 0)[0]["layer"], expected, "source layer {layer}");
        }
    }

    #[test]
    fn a_passable_mesh_body_becomes_one_convex_volume() {
        let CompoundChildKind::CompressedMesh { vertices, triangles } = grid_mesh(4, 0.0) else {
            unreachable!()
        };
        let mut nif = NifFile::new("fo4");
        let parent_id = nif.add_block("NiNode", None);
        let mesh = MultiBodyShape::CompressedMesh { vertices, triangles };
        install_fixed_collision(&mut nif, parent_id, vec![(mesh, None, false)], false, 15).expect("install collision");
        let summary = havok_native::api::havok_collision_summary(&physics_blob(&nif)).unwrap();
        assert!(
            summary.contains("hknpConvexPolytopeShape") && !summary.contains("hknpCompressedMeshShape"),
            "{summary}"
        );
        assert_eq!(summary_bodies(&nif, parent_id)[0]["layer"], 15);
    }

    #[test]
    fn compressed_mesh_references_apply_transforms_scales_and_strip_winding() {
        let mut nif = NifFile::new("skyrimse");
        let source_vertices = vec![
            encoded_vertex(0, 0, 0),
            encoded_vertex(1000, 0, 0),
            encoded_vertex(0, 1000, 0),
            encoded_vertex(1000, 1000, 0),
        ];
        let data_id = nif.add_block(
            "bhkCompressedMeshShapeData",
            Some(compressed_data_fields(
                Vec::new(),
                Vec::new(),
                vec![
                    chunk_transform([0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0]),
                    chunk_transform([10.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0]),
                ],
                vec![
                    compressed_chunk(
                        u16::MAX as u64,
                        0,
                        source_vertices,
                        vec![0, 1, 2, 3].into_iter().map(NifValue::UInt).collect(),
                        vec![NifValue::UInt(4)],
                    ),
                    compressed_chunk(0, 1, Vec::new(), Vec::new(), Vec::new()),
                ],
            )),
        );
        let shape_id = nif.add_block(
            "bhkCompressedMeshShape",
            Some(IndexMap::from([
                ("Data".to_string(), NifValue::Ref(data_id as i32)),
                ("Scale".to_string(), NifValue::Vec4([2.0, 3.0, 1.0, 0.0])),
            ])),
        );

        let children = decode_children(&nif, shape_id, identity_matrix(), &mut HashSet::new())
            .expect("decode referenced chunks");
        let CompoundChildKind::CompressedMesh {
            vertices,
            triangles,
        } = &children[0].kind
        else {
            panic!("expected compressed mesh")
        };
        assert_eq!(vertices.len(), 8);
        assert_eq!(triangles, &vec![[0, 1, 2], [1, 3, 2], [4, 5, 6], [5, 7, 6]]);
        assert_eq!(vertices[1], [2.0, 0.0, 0.0]);
        assert_eq!(vertices[2], [0.0, 3.0, 0.0]);
        assert_eq!(vertices[4], [20.0, 0.0, 0.0]);
    }

    #[test]
    fn compressed_mesh_rejects_big_and_chunk_local_index_overruns() {
        let big_data = compressed_data_block(compressed_data_fields(
            vec![
                NifValue::Vec4([0.0, 0.0, 0.0, 0.0]),
                NifValue::Vec4([1.0, 0.0, 0.0, 0.0]),
                NifValue::Vec4([0.0, 1.0, 0.0, 0.0]),
            ],
            vec![big_triangle(0, 1, 3)],
            Vec::new(),
            Vec::new(),
        ));
        assert!(
            decode_compressed_mesh_data(&big_data)
                .expect_err("Big Tris must stay within Big Verts")
                .contains("Big Tris index 3")
        );

        let chunk_data = compressed_data_block(compressed_data_fields(
            Vec::new(),
            Vec::new(),
            vec![chunk_transform([0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0])],
            vec![
                compressed_chunk(
                    u16::MAX as u64,
                    0,
                    vec![
                        encoded_vertex(0, 0, 0),
                        encoded_vertex(1000, 0, 0),
                        encoded_vertex(0, 1000, 0),
                    ],
                    vec![0, 1, 2].into_iter().map(NifValue::UInt).collect(),
                    Vec::new(),
                ),
                compressed_chunk(
                    u16::MAX as u64,
                    0,
                    vec![encoded_vertex(0, 0, 0)],
                    vec![0, 1, 2].into_iter().map(NifValue::UInt).collect(),
                    Vec::new(),
                ),
                compressed_chunk(
                    u16::MAX as u64,
                    0,
                    vec![
                        encoded_vertex(0, 0, 0),
                        encoded_vertex(1000, 0, 0),
                        encoded_vertex(0, 1000, 0),
                    ],
                    vec![0, 1, 2].into_iter().map(NifValue::UInt).collect(),
                    Vec::new(),
                ),
            ],
        ));
        assert!(
            decode_compressed_mesh_data(&chunk_data)
                .expect_err("chunk indices must stay within their source vertices")
                .contains("exceeds local vertex count 1")
        );
    }

    #[test]
    fn compressed_mesh_rejects_malformed_arrays_and_transform_indices() {
        let malformed = compressed_data_block(IndexMap::from([
            ("Big Verts".to_string(), NifValue::UInt(0)),
            ("Big Tris".to_string(), NifValue::Array(Vec::new())),
            ("Chunk Transforms".to_string(), NifValue::Array(Vec::new())),
            ("Chunks".to_string(), NifValue::Array(Vec::new())),
        ]));
        assert!(
            decode_compressed_mesh_data(&malformed)
                .expect_err("malformed arrays must not be ignored")
                .contains("Big Verts is not an array")
        );

        let missing_transform = compressed_data_block(compressed_data_fields(
            Vec::new(),
            Vec::new(),
            vec![chunk_transform([0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0, 1.0])],
            vec![compressed_chunk(
                u16::MAX as u64,
                1,
                vec![
                    encoded_vertex(0, 0, 0),
                    encoded_vertex(1000, 0, 0),
                    encoded_vertex(0, 1000, 0),
                ],
                vec![0, 1, 2].into_iter().map(NifValue::UInt).collect(),
                Vec::new(),
            )],
        ));
        assert!(
            decode_compressed_mesh_data(&missing_transform)
                .expect_err("missing transform must be rejected")
                .contains("references missing transform 1")
        );
    }

    fn skyrim_mesh(relative: &str) -> NifFile {
        let root = std::env::var("MODKIT_SKYRIM_MESH_ROOT").map(std::path::PathBuf::from).unwrap_or_else(|_| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extracted/skyrimse/meshes")
        });
        let path = root.join(relative);
        NifFile::load(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    fn summary_bodies(nif: &NifFile, target: usize) -> Vec<serde_json::Value> {
        let collision = ref_field(&nif.blocks[target], "Collision Object").expect("collision object");
        assert_eq!(nif.blocks[collision].type_name, "bhkNPCollisionObject");
        let data = ref_field(&nif.blocks[collision], "Data").expect("physics system");
        let blob = crate::cloth::byte_array_to_bytes(nif.blocks[data].get_field("Binary Data").unwrap()).unwrap();
        let summary: serde_json::Value =
            serde_json::from_str(&havok_native::api::havok_collision_summary(&blob).unwrap()).unwrap();
        summary["bodies"].as_array().unwrap().clone()
    }

    fn named_node(nif: &NifFile, name: &str) -> usize {
        nif.blocks
            .iter()
            .find(|block| matches!(block.get_field("Name"), Some(NifValue::String(value)) if value == name))
            .map(|block| block.block_id)
            .unwrap_or_else(|| panic!("no node {name}"))
    }

    #[test]
    #[ignore = "requires extracted Skyrim SE game assets"]
    fn skyrim_constrained_assembly_becomes_one_fo4_physics_system() {
        for relative in [
            "traps/tripwire/traptripwire01.nif",
            // 326-vertex ram convex, over FO4's u8 hull index
            "traps/skullram/trapskullram01.nif",
            "clutter/signage/windhelm/signwhalchemyshop01.nif",
            "traps/ropes/nooseropepiece01.nif",
            "dlc01/traps/hangingspiketrap/hangingspiketrap01.nif",
        ] {
            let mut nif = skyrim_mesh(relative);
            let report = bridge_constrained_assemblies(&mut nif, 1.0, false);
            assert!(report.converted >= 2 && report.warnings.is_empty(), "{relative}: {:?}", report.warnings);
            let collisions = nif.find_blocks("bhkNPCollisionObject");
            assert_eq!(collisions.len(), report.converted, "{relative}");
            // One system per articulated assembly; every node's Body ID indexes its own system.
            let mut per_system = std::collections::HashMap::new();
            for collision in &collisions {
                per_system.entry(ref_field(&nif.blocks[*collision], "Data").unwrap()).or_insert(ref_field(&nif.blocks[*collision], "Target").unwrap());
            }
            let bodies = per_system.values().flat_map(|target| summary_bodies(&nif, *target)).collect::<Vec<_>>();
            assert_eq!(bodies.len(), report.converted, "{relative}");
            assert!(bodies.iter().any(|body| body["motion_id"] != i32::MAX), "{relative}: nothing moves");
            for legacy in ["bhkRigidBody", "bhkRigidBodyT", "bhkCollisionObject", "bhkBallSocketConstraintChain", "bhkLimitedHingeConstraint"] {
                assert!(nif.find_blocks(legacy).is_empty(), "{relative}: {legacy} left");
            }
        }
        let mut nif = skyrim_mesh("traps/tripwire/traptripwire01.nif");
        bridge_constrained_assemblies(&mut nif, 1.0, false);
        let peg = named_node(&nif, "PegR01");
        let collision = ref_field(&nif.blocks[peg], "Collision Object").unwrap();
        let Some(NifValue::UInt(body_id)) = nif.blocks[collision].get_field("Body ID").cloned() else { panic!("body id") };
        let peg_body = &summary_bodies(&nif, peg)[body_id as usize];
        assert_eq!((&peg_body["layer"], &peg_body["motion_id"]), (&serde_json::json!(10), &serde_json::json!(i32::MAX)));
    }

    #[test]
    #[ignore = "requires extracted Skyrim SE game assets"]
    fn skyrim_skeleton_ragdolls_become_fo4_ragdoll_systems() {
        for (relative, bodies) in [
            ("actors/canine/character assets wolf/skeleton.nif", 22),
            ("actors/troll/character assets/skeleton.nif", 17),
            ("actors/dlc02/benthiclurker/character assets/skeleton.nif", 21),
            // 38 parent bodies: more than the group filter's 31 IDs
            ("actors/frostbitespider/character assets/skeleton.nif", 48),
            ("actors/atronachstorm/character assets/skeleton.nif", 27),
        ] {
            let mut nif = skyrim_mesh(relative);
            let report = bridge_skeleton_ragdoll(&mut nif);
            assert_eq!(report.converted, bodies, "{relative}: {:?}", report.warnings);
            assert_eq!(nif.find_blocks("bhkRagdollSystem").len(), 1, "{relative}");
            assert_eq!(nif.find_blocks("bhkNPCollisionObject").len(), bodies, "{relative}");
            // Troll and draugr skeletons also carry a bhkSPCollisionObject phantom, which the static bridge takes.
            let phantoms = bridge_static_collision(&mut nif);
            assert_eq!(phantoms.stripped, 0, "{relative}: {:?}", phantoms.warnings);
            for legacy in ["bhkBlendCollisionObject", "bhkRigidBody", "bhkRigidBodyT", "bhkRagdollConstraint", "bhkLimitedHingeConstraint", "bhkCapsuleShape"] {
                assert!(nif.find_blocks(legacy).is_empty(), "{relative}: {legacy} left");
            }
        }
    }

    #[test]
    fn collision_floor_faces_the_render_floor_it_lies_on() {
        // Game units: a collision plane at z=-6 sits 2 above an up-facing floor plate (two big triangles with centroids far
        // to the side) and 4 above small down-facing underside facets centred right below it.
        let point = |x: f32, y: f32, z: f32| [x, y, z].map(|value| value / 70.0);
        let facet = |corners: [[f32; 3]; 3]| VisibleFacet {
            corners,
            normal: cross(subtract(corners[1], corners[0]), subtract(corners[2], corners[0])),
        };
        let underside = |x: f32, y: f32| facet([point(x - 10.0, y - 10.0, -10.0), point(x, y + 10.0, -10.0), point(x + 10.0, y - 10.0, -10.0)]);
        let visible = VisibleFacets::new(vec![
            facet([point(-64.0, -128.0, -8.0), point(64.0, -128.0, -8.0), point(-64.0, 128.0, -8.0)]),
            facet([point(64.0, -128.0, -8.0), point(64.0, 128.0, -8.0), point(-64.0, 128.0, -8.0)]),
            underside(21.3, -42.7),
            underside(-21.3, 42.7),
        ]);
        // The second floor hangs on a node 2400 units up, with its own vertices that much lower.
        for lift in [0.0, 2400.0] {
            let z = -6.0 - lift;
            let vertices = [point(64.0, 128.0, z), point(64.0, -128.0, z), point(-64.0, -128.0, z), point(-64.0, 128.0, z)];
            let placement = Transform { translation: [0.0, 0.0, f64::from(lift) / 70.0], ..Transform::IDENTITY };
            let oriented = orient_mesh_triangles(&vertices, vec![[0, 1, 2], [0, 2, 3]], &visible, &placement);

            assert_eq!(oriented.len(), 2);
            for [a, b, c] in oriented.iter().map(|triangle| triangle.map(|index| vertices[index as usize])) {
                assert!(cross(subtract(b, a), subtract(c, a))[2] > 0.0, "the floor must face up, toward the player standing on it");
            }
        }
    }

    #[test]
    fn one_layer_shack_keeps_both_its_floor_and_its_roof() {
        // A closed box of one layer. The render mesh shows the floor from above, the roof from above, the walls from outside.
        let corner = |index: usize| [if index & 1 > 0 { 3.0f32 } else { -3.0 }, if index & 2 > 0 { 3.0 } else { -3.0 }, if index & 4 > 0 { 4.0 } else { 0.0 }];
        let vertices: Vec<[f32; 3]> = (0..8).map(corner).collect();
        let floor = [[0u32, 1, 3], [0, 3, 2]];
        let roof = [[4u32, 5, 7], [4, 7, 6]];
        let walls = [[0u32, 1, 5], [0, 5, 4], [1, 3, 7], [1, 7, 5], [3, 2, 6], [3, 6, 7], [2, 0, 4], [2, 4, 6]];
        let normal = |t: [u32; 3]| {
            let [a, b, c] = t.map(|index| vertices[index as usize]);
            cross(subtract(b, a), subtract(c, a))
        };
        let facets = floor.iter().chain(&roof).chain(&walls).map(|&t| VisibleFacet { corners: t.map(|index| vertices[index as usize]), normal: normal(t) });
        let visible = VisibleFacets::new(facets.collect());
        for turned in [false, true] {
            let triangles = floor.iter().chain(&roof).chain(&walls).map(|&[a, b, c]| if turned { [a, c, b] } else { [a, b, c] }).collect();
            let oriented = orient_mesh_triangles(&vertices, triangles, &visible, &Transform::IDENTITY);
            assert_eq!(oriented.len(), 12);
            let up = |z: f32| oriented.iter().filter(|t| t.iter().all(|&index| vertices[index as usize][2] == z) && normal(**t)[2] > 0.0).count();
            assert_eq!((up(0.0), up(4.0)), (2, 2), "floor and roof must both face up");
        }
    }
}
