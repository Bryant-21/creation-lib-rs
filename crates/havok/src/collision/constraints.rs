//! Lifts a FO76 `bhkPhysicsSystem`'s constraint sub-graph into a self-contained form that the FO4 multi-body re-encode
//! grafts back on, since that re-encode (`nif_core::fo76_collision` -> [`super::multi_body`]) rebuilds shapes without
//! constraints. FO76 and FO4 share `hkpRagdollConstraintData`, so the objects and `constraintCinfos` are carried
//! verbatim.

use std::collections::{HashSet, VecDeque};

use crate::error::{HavokError, HavokResult};
use crate::hkx::descriptors::DescriptorRegistry;
use crate::hkx::model::{HkxFile, HkxMember, HkxObject};
use crate::hkx::types::HkxValue;

/// A constraint sub-graph lifted from a source physics blob. Pointers inside `objects` are local to that vec.
#[derive(Debug, Clone, Default)]
pub struct GraftedConstraints {
    pub objects: Vec<HkxObject>,
    pub cinfos: Vec<GraftCinfo>,
}

#[derive(Debug, Clone, Copy)]
pub struct GraftCinfo {
    /// Source physics-system body indices; the NIF caller remaps them to the rebuilt output indices.
    pub body_a: u32,
    pub body_b: u32,
    pub data_object: usize,
    pub flags: u16,
}

impl GraftedConstraints {
    pub fn is_empty(&self) -> bool {
        self.cinfos.is_empty()
    }
}

/// `Ok(None)` when the blob parses but carries no constraints. Body handles are source body indices (see
/// [`GraftCinfo::body_a`]); empty ragdoll-motor arrays are padded to three null slots
/// ([`normalize_ragdoll_motor_slots`]).
pub fn extract_grafted_constraints(blob: &[u8]) -> HavokResult<Option<GraftedConstraints>> {
    let hkx = HkxFile::read(blob)?;
    let objects = hkx.objects();

    let Some(psd) = objects
        .iter()
        .find(|obj| obj.class_name == "hknpPhysicsSystemData")
    else {
        return Ok(None);
    };
    let Some(HkxValue::Array(entries)) = psd
        .members
        .iter()
        .find(|member| member.name == "constraintCinfos")
        .map(|member| &member.value)
    else {
        return Ok(None);
    };
    if entries.is_empty() {
        return Ok(None);
    }

    struct SrcCinfo {
        body_a: u32,
        body_b: u32,
        data_src: usize,
        flags: u16,
    }
    let mut src_cinfos: Vec<SrcCinfo> = Vec::new();
    for entry in entries {
        let Some(members) = entry.as_object_members() else {
            continue;
        };
        let (Some(body_a), Some(body_b), Some(data_src)) = (
            body_handle(members, "bodyA"),
            body_handle(members, "bodyB"),
            members
                .iter()
                .find(|member| member.name == "constraintData")
                .and_then(|member| match member.value {
                    HkxValue::Pointer(Some(index)) => Some(index),
                    _ => None,
                }),
        ) else {
            continue;
        };
        let flags = members
            .iter()
            .find(|member| member.name == "flags")
            .and_then(|member| extract_u32(&member.value))
            .unwrap_or(0) as u16;
        src_cinfos.push(SrcCinfo {
            body_a,
            body_b,
            data_src,
            flags,
        });
    }
    if src_cinfos.is_empty() {
        return Ok(None);
    }

    let mut visited: HashSet<usize> = HashSet::new();
    let mut queue: VecDeque<usize> = src_cinfos.iter().map(|cinfo| cinfo.data_src).collect();
    while let Some(index) = queue.pop_front() {
        if index >= objects.len() || !visited.insert(index) {
            continue;
        }
        let mut targets = Vec::new();
        for member in &objects[index].members {
            collect_pointer_targets(&member.value, &mut targets);
        }
        for target in targets {
            if !visited.contains(&target) {
                queue.push_back(target);
            }
        }
    }
    let mut collected: Vec<usize> = visited.into_iter().collect();
    collected.sort_unstable();

    let mut remap = vec![None; objects.len()];
    for (local, &src) in collected.iter().enumerate() {
        remap[src] = Some(local);
    }
    let mut local_objects: Vec<HkxObject> =
        collected.iter().map(|&src| objects[src].clone()).collect();
    for object in &mut local_objects {
        for member in &mut object.members {
            remap_pointers(&mut member.value, &remap);
        }
    }

    normalize_ragdoll_motor_slots(&mut local_objects);

    let cinfos = src_cinfos
        .iter()
        .map(|cinfo| GraftCinfo {
            body_a: cinfo.body_a,
            body_b: cinfo.body_b,
            data_object: remap[cinfo.data_src].expect("constraintData reached by BFS"),
            flags: cinfo.flags,
        })
        .collect();

    Ok(Some(GraftedConstraints {
        objects: local_objects,
        cinfos,
    }))
}

/// Reads an `hknpBodyId` handle, either a flattened integer or the source's `{ serialAndIndex }` wrapper.
fn body_handle(members: &[HkxMember], name: &str) -> Option<u32> {
    let member = members.iter().find(|member| member.name == name)?;
    if let Some(inner) = member.value.as_object_members() {
        inner
            .iter()
            .find(|inner| inner.name == "serialAndIndex")
            .and_then(|inner| extract_u32(&inner.value))
    } else {
        extract_u32(&member.value)
    }
}

fn extract_u32(value: &HkxValue) -> Option<u32> {
    match value {
        HkxValue::U8(v) => Some(*v as u32),
        HkxValue::U16(v) => Some(*v as u32),
        HkxValue::U32(v) => Some(*v),
        HkxValue::U64(v) => Some(*v as u32),
        HkxValue::I8(v) => Some(*v as u32),
        HkxValue::I16(v) => Some(*v as u32),
        HkxValue::I32(v) => Some(*v as u32),
        HkxValue::I64(v) => Some(*v as u32),
        _ => None,
    }
}

fn collect_pointer_targets(value: &HkxValue, out: &mut Vec<usize>) {
    match value {
        HkxValue::Pointer(Some(index)) => out.push(*index),
        HkxValue::Array(values) => values
            .iter()
            .for_each(|value| collect_pointer_targets(value, out)),
        HkxValue::Object(members) | HkxValue::TypedObject { members, .. } => members
            .iter()
            .for_each(|member| collect_pointer_targets(&member.value, out)),
        _ => {}
    }
}

fn remap_pointers(value: &mut HkxValue, remap: &[Option<usize>]) {
    match value {
        HkxValue::Pointer(Some(index)) => {
            *value = HkxValue::Pointer(remap.get(*index).copied().flatten());
        }
        HkxValue::Array(values) => values
            .iter_mut()
            .for_each(|value| remap_pointers(value, remap)),
        HkxValue::Object(members) | HkxValue::TypedObject { members, .. } => members
            .iter_mut()
            .for_each(|member| remap_pointers(&mut member.value, remap)),
        _ => {}
    }
}

/// FO4 reads three `hkpRagdollConstraintData.atoms.ragdollMotors.motors` slots (twist / plane / cone) on activation. An
/// empty array (FO76 trap chimes) is indexed out of bounds, so every un-populated ragdoll is padded to three nulls, as
/// vanilla ships. A ragdoll with real motors is left alone.
fn normalize_ragdoll_motor_slots(objects: &mut [HkxObject]) {
    for object in objects.iter_mut() {
        if object.class_name != "hkpRagdollConstraintData" || ragdoll_motors_populated(object) {
            continue;
        }
        for member in &mut object.members {
            if member.name != "atoms" {
                continue;
            }
            let Some(atoms) = member.value.as_object_members_mut() else {
                continue;
            };
            for atom in atoms.iter_mut() {
                if atom.name != "ragdollMotors" {
                    continue;
                }
                let Some(ragdoll_motors) = atom.value.as_object_members_mut() else {
                    continue;
                };
                for field in ragdoll_motors.iter_mut() {
                    if field.name == "motors" {
                        field.value = HkxValue::Array(vec![
                            HkxValue::Pointer(None),
                            HkxValue::Pointer(None),
                            HkxValue::Pointer(None),
                        ]);
                    }
                }
            }
            break;
        }
    }
}

fn ragdoll_motors_populated(object: &HkxObject) -> bool {
    object.members.iter().any(|member| {
        member.name == "atoms"
            && member
                .value
                .as_object_members()
                .map(|atoms| {
                    atoms.iter().any(|atom| {
                        atom.name == "ragdollMotors"
                            && atom
                                .value
                                .as_object_members()
                                .map(|fields| {
                                    fields.iter().any(|field| {
                                        field.name == "motors"
                                            && motors_pointer_populated(&field.value)
                                    })
                                })
                                .unwrap_or(false)
                    })
                })
                .unwrap_or(false)
    })
}

fn motors_pointer_populated(value: &HkxValue) -> bool {
    match value {
        HkxValue::Pointer(Some(_)) => true,
        HkxValue::Array(values) => values
            .iter()
            .any(|value| matches!(value, HkxValue::Pointer(Some(_)))),
        _ => false,
    }
}

/// FO4 constraint types with the values vanilla varies between constraints (Havok units, radians); the rest is fixed by
/// [`build_constraints`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConstraintKind {
    BallAndSocket,
    StiffSpring { min_length: f32, max_length: f32 },
    Hinge,
    LimitedHinge { min_angle: f32, max_angle: f32, friction: f32 },
    Prismatic { min: f32, max: f32, friction: f32 },
    Ragdoll { cone: f32, plane_min: f32, plane_max: f32, twist_min: f32, twist_max: f32, friction: f32 },
}

impl ConstraintKind {
    pub fn has_axes(&self) -> bool {
        !matches!(self, Self::BallAndSocket | Self::StiffSpring { .. })
    }
}

/// `hkpPositionConstraintMotor` as vanilla ragdolls and limited hinges carry it; disabled until the game drives it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionMotor {
    pub min_force: f32,
    pub max_force: f32,
    pub tau: f32,
    pub damping: f32,
    pub proportional_recovery_velocity: f32,
    pub constant_recovery_velocity: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Constraint {
    pub body_a: u32,
    pub body_b: u32,
    pub kind: ConstraintKind,
    /// hkTransform of the constraint space in each body: three axis columns, then the pivot
    /// (each a vec4). Pivot-only kinds use just the pivot.
    pub frame_a: [f32; 16],
    pub frame_b: [f32; 16],
    pub motor: Option<PositionMotor>,
}

const MOTOR_CLASS: &str = "hkpPositionConstraintMotor";
/// Havok's HK_REAL_MAX (vanilla "no limit"), a little under f32::MAX.
const HK_REAL_MAX: f32 = 3.40282e38;

fn field<'a>(members: &'a [HkxMember], name: &str) -> Option<&'a HkxValue> {
    members.iter().find(|m| m.name == name).map(|m| &m.value)
}

fn real(members: &[HkxMember], name: &str) -> Option<f32> {
    match field(members, name)? {
        HkxValue::F32(v) | HkxValue::Half(v) => Some(*v),
        _ => None,
    }
}

fn frame_of(members: &[HkxMember], name: &str) -> Option<[f32; 16]> {
    match field(members, name)? {
        HkxValue::F32List(v) if v.len() >= 16 => v[..16].try_into().ok(),
        HkxValue::F32List(v) if v.len() >= 3 => {
            let mut frame = IDENTITY_FRAME;
            frame[12..15].copy_from_slice(&v[..3]);
            Some(frame)
        }
        _ => None,
    }
}

const IDENTITY_FRAME: [f32; 16] = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0];

/// Constraints of a type or motor not covered by [`ConstraintKind`]/[`PositionMotor`] are left out and named in the
/// second list.
pub fn read_constraints(blob: &[u8]) -> HavokResult<(Vec<Constraint>, Vec<String>)> {
    let hkx = HkxFile::read(blob)?;
    let objects = hkx.objects();
    let entries = match objects
        .iter()
        .find(|o| matches!(o.class_name.as_str(), "hknpPhysicsSystemData" | "hknpRagdollData"))
        .and_then(|root| field(&root.members, "constraintCinfos"))
    {
        Some(HkxValue::Array(entries)) => entries.as_slice(),
        _ => &[],
    };
    let (mut constraints, mut skipped) = (Vec::new(), Vec::new());
    for (index, entry) in entries.iter().enumerate() {
        let Some(members) = entry.as_object_members() else { continue };
        let data = match field(members, "constraintData") {
            Some(HkxValue::Pointer(Some(i))) => objects.get(*i),
            _ => None,
        };
        let decoded = data.and_then(|data| {
            Some(Constraint { body_a: body_handle(members, "bodyA")?, body_b: body_handle(members, "bodyB")?, ..decode_constraint_data(objects, data)? })
        });
        match decoded {
            Some(constraint) => constraints.push(constraint),
            None => skipped.push(format!("constraint {index}: {}", data.map_or("no data", |d| d.class_name.as_str()))),
        }
    }
    Ok((constraints, skipped))
}

fn decode_constraint_data(objects: &[HkxObject], data: &HkxObject) -> Option<Constraint> {
    let atoms = field(&data.members, "atoms")?.as_object_members()?;
    let atom = |name: &str| field(atoms, name).and_then(HkxValue::as_object_members);
    let value = |a: &str, f: &str| atom(a).and_then(|m| real(m, f));
    let frames = |a: &str, fa: &str, fb: &str| Some((frame_of(atom(a)?, fa)?, frame_of(atom(a)?, fb)?));
    let motor_ptr = |a: &str, f: &str| match field(atom(a)?, f)? {
        HkxValue::Pointer(p) => Some(*p),
        HkxValue::Array(slots) => Some(slots.iter().find_map(|s| match s {
            HkxValue::Pointer(Some(i)) => Some(*i),
            _ => None,
        })),
        _ => None,
    };
    let ((frame_a, frame_b), kind, motor) = match data.class_name.as_str() {
        "hkpBallAndSocketConstraintData" => (frames("pivots", "translationA", "translationB")?, ConstraintKind::BallAndSocket, None),
        "hkpStiffSpringConstraintData" => (
            frames("pivots", "translationA", "translationB")?,
            ConstraintKind::StiffSpring { min_length: value("spring", "length")?, max_length: value("spring", "maxLength")? },
            None,
        ),
        "hkpHingeConstraintData" => (frames("transforms", "transformA", "transformB")?, ConstraintKind::Hinge, None),
        "hkpLimitedHingeConstraintData" => (
            frames("transforms", "transformA", "transformB")?,
            ConstraintKind::LimitedHinge {
                min_angle: value("angLimit", "minAngle")?,
                max_angle: value("angLimit", "maxAngle")?,
                friction: value("angFriction", "maxFrictionTorque")?,
            },
            motor_ptr("angMotor", "motor")?,
        ),
        "hkpPrismaticConstraintData" => (
            frames("transforms", "transformA", "transformB")?,
            ConstraintKind::Prismatic { min: value("linLimit", "min")?, max: value("linLimit", "max")?, friction: value("friction", "maxFrictionForce")? },
            motor_ptr("motor", "motor")?,
        ),
        "hkpRagdollConstraintData" => (
            frames("transforms", "transformA", "transformB")?,
            ConstraintKind::Ragdoll {
                cone: value("coneLimit", "maxAngle")?,
                plane_min: value("planesLimit", "minAngle")?,
                plane_max: value("planesLimit", "maxAngle")?,
                twist_min: value("twistLimit", "minAngle")?,
                twist_max: value("twistLimit", "maxAngle")?,
                friction: value("angFriction", "maxFrictionTorque")?,
            },
            motor_ptr("ragdollMotors", "motors")?,
        ),
        _ => return None,
    };
    let motor = match motor {
        Some(index) => {
            let object = objects.get(index).filter(|o| o.class_name == MOTOR_CLASS)?;
            let f = |name: &str| real(&object.members, name);
            Some(PositionMotor {
                min_force: f("minForce")?,
                max_force: f("maxForce")?,
                tau: f("tau")?,
                damping: f("damping")?,
                proportional_recovery_velocity: f("proportionalRecoveryVelocity")?,
                constant_recovery_velocity: f("constantRecoveryVelocity")?,
            })
        }
        None => None,
    };
    Some(Constraint { body_a: 0, body_b: 0, kind, frame_a, frame_b, motor })
}

fn m(name: &str, value: HkxValue) -> HkxMember {
    HkxMember { name: name.to_string(), value }
}

fn atom(name: &str, atom_type: u16, fields: Vec<HkxMember>) -> HkxMember {
    let mut members = vec![m("type", HkxValue::U16(atom_type))];
    members.extend(fields);
    m(name, HkxValue::Object(members))
}

fn new_object(registry: &mut DescriptorRegistry, class_name: &str, members: Vec<HkxMember>) -> HavokResult<HkxObject> {
    let descriptor = registry.get(class_name).ok().flatten().ok_or_else(|| HavokError::InvalidInput(format!("no {class_name} descriptor")))?;
    let signature = u32::from_str_radix(descriptor.signature.trim().trim_start_matches("0x"), 16).unwrap_or(0);
    Ok(HkxObject { name: None, offset: 0, signature, class_name: class_name.to_string(), members })
}

/// Every value but frames, limits, friction and motors is the same in every vanilla constraint: stabilized ball-socket,
/// limits and friction enabled, motors off.
fn constraint_atoms(c: &Constraint, motor: Option<usize>) -> (&'static str, Vec<HkxMember>) {
    let f = HkxValue::F32;
    let (u8v, ptr) = (HkxValue::U8, HkxValue::Pointer);
    let transforms = || atom("transforms", 2, vec![m("transformA", HkxValue::F32List(c.frame_a.to_vec())), m("transformB", HkxValue::F32List(c.frame_b.to_vec()))]);
    let pivot = |frame: &[f32; 16]| HkxValue::F32List(vec![frame[12], frame[13], frame[14], 0.0]);
    let pivots = || atom("pivots", 3, vec![m("translationA", pivot(&c.frame_a)), m("translationB", pivot(&c.frame_b))]);
    let stabilization = || {
        atom("setupStabilization", 23, vec![m("enabled", HkxValue::Bool(true)), m("maxLinImpulse", f(HK_REAL_MAX)), m("maxAngImpulse", f(HK_REAL_MAX)), m("maxAngle", f(1.844_672_6e19))])
    };
    let ball_socket = || {
        atom(
            "ballSocket",
            5,
            vec![
                // METHOD_STABILIZED
                m("solvingMethod", u8v(0)),
                m("bodiesToNotify", u8v(0)),
                m("velocityStabilizationFactor", HkxValue::Object(vec![m("value", u8v(48))])),
                m("enableLinearImpulseLimit", HkxValue::Bool(false)),
                m("breachImpulse", f(HK_REAL_MAX)),
                m("inertiaStabilizationFactor", f(0.0)),
            ],
        )
    };
    let ang_friction = |axes: u8, torque: f32| atom("angFriction", 17, vec![m("isEnabled", u8v(1)), m("firstFrictionAxis", u8v(0)), m("numFrictionAxes", u8v(axes)), m("maxFrictionTorque", f(torque))]);
    let cone = |name: &str, ref_axis: u8, mode: u8, offset: u8, min: f32, max: f32| {
        atom(
            name,
            16,
            vec![
                m("isEnabled", u8v(1)),
                m("twistAxisInA", u8v(0)),
                m("refAxisInB", u8v(ref_axis)),
                m("angleMeasurementMode", u8v(mode)),
                m("memOffsetToAngleOffset", u8v(offset)),
                m("minAngle", f(min)),
                m("maxAngle", f(max)),
                m("angularLimitsTauFactor", f(0.8)),
            ],
        )
    };
    match c.kind {
        ConstraintKind::BallAndSocket => ("hkpBallAndSocketConstraintData", vec![pivots(), stabilization(), ball_socket()]),
        ConstraintKind::StiffSpring { min_length, max_length } => (
            "hkpStiffSpringConstraintData",
            vec![pivots(), stabilization(), atom("spring", 6, vec![m("length", f(min_length)), m("maxLength", f(max_length))])],
        ),
        ConstraintKind::Hinge => ("hkpHingeConstraintData", vec![transforms(), stabilization(), atom("2dAng", 12, vec![m("freeRotationAxis", u8v(0))]), ball_socket()]),
        ConstraintKind::LimitedHinge { min_angle, max_angle, friction } => (
            "hkpLimitedHingeConstraintData",
            vec![
                transforms(),
                stabilization(),
                atom("angMotor", 18, vec![m("isEnabled", HkxValue::Bool(false)), m("motorAxis", u8v(0)), m("targetAngle", f(0.0)), m("motor", ptr(motor))]),
                ang_friction(1, friction),
                atom("angLimit", 14, vec![m("isEnabled", u8v(1)), m("limitAxis", u8v(0)), m("minAngle", f(min_angle)), m("maxAngle", f(max_angle)), m("angularLimitsTauFactor", f(1.0))]),
                atom("2dAng", 12, vec![m("freeRotationAxis", u8v(0))]),
                ball_socket(),
            ],
        ),
        ConstraintKind::Prismatic { min, max, friction } => (
            "hkpPrismaticConstraintData",
            vec![
                transforms(),
                atom("motor", 11, vec![m("isEnabled", HkxValue::Bool(false)), m("motorAxis", u8v(0)), m("targetPosition", f(0.0)), m("motor", ptr(motor))]),
                atom("friction", 10, vec![m("isEnabled", u8v(1)), m("frictionAxis", u8v(0)), m("maxFrictionForce", f(friction))]),
                atom("ang", 13, vec![m("firstConstrainedAxis", u8v(0)), m("numConstrainedAxes", u8v(3))]),
                atom("lin0", 7, vec![m("axisIndex", u8v(1))]),
                atom("lin1", 7, vec![m("axisIndex", u8v(2))]),
                atom("linLimit", 9, vec![m("axisIndex", u8v(0)), m("min", f(min)), m("max", f(max))]),
            ],
        ),
        ConstraintKind::Ragdoll { cone: cone_angle, plane_min, plane_max, twist_min, twist_max, friction } => (
            "hkpRagdollConstraintData",
            vec![
                transforms(),
                stabilization(),
                atom(
                    "ragdollMotors",
                    19,
                    vec![
                        m("isEnabled", HkxValue::Bool(false)),
                        m("target_bRca", HkxValue::F32List(vec![1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0])),
                        // Three slots (twist / plane / cone), null when there is no motor.
                        m("motors", HkxValue::Array(vec![ptr(motor); 3])),
                    ],
                ),
                ang_friction(3, friction),
                atom(
                    "twistLimit",
                    15,
                    vec![
                        m("isEnabled", u8v(1)),
                        m("twistAxis", u8v(0)),
                        m("refAxis", u8v(1)),
                        m("minAngle", f(twist_min)),
                        m("maxAngle", f(twist_max)),
                        m("angularLimitsTauFactor", f(0.8)),
                    ],
                ),
                cone("coneLimit", 0, 0, 56, -100.0, cone_angle),
                cone("planesLimit", 1, 1, 0, plane_min, plane_max),
                ball_socket(),
            ],
        ),
    }
}

/// Objects and cinfos for [`super::multi_body::build_fo4_multi_body_collision_with_constraints`]; equal motors are
/// shared, as in vanilla skeletons.
pub fn build_constraints(constraints: &[Constraint]) -> HavokResult<GraftedConstraints> {
    let mut registry = DescriptorRegistry::for_contents_version("hk_2014.1.0-r1");
    let mut grafted = GraftedConstraints::default();
    let mut motors: Vec<(PositionMotor, usize)> = Vec::new();
    for c in constraints {
        let motor = match c.motor {
            Some(motor) => Some(match motors.iter().find(|(m, _)| *m == motor) {
                Some((_, index)) => *index,
                None => {
                    let f = HkxValue::F32;
                    let object = new_object(
                        &mut registry,
                        MOTOR_CLASS,
                        vec![
                            m("type", HkxValue::U8(1)),
                            m("minForce", f(motor.min_force)),
                            m("maxForce", f(motor.max_force)),
                            m("tau", f(motor.tau)),
                            m("damping", f(motor.damping)),
                            m("proportionalRecoveryVelocity", f(motor.proportional_recovery_velocity)),
                            m("constantRecoveryVelocity", f(motor.constant_recovery_velocity)),
                        ],
                    )?;
                    grafted.objects.push(object);
                    motors.push((motor, grafted.objects.len() - 1));
                    grafted.objects.len() - 1
                }
            }),
            None => None,
        };
        let (class_name, atoms) = constraint_atoms(c, motor);
        let object = new_object(&mut registry, class_name, vec![m("userData", HkxValue::U64(0)), m("atoms", HkxValue::Object(atoms))])?;
        grafted.objects.push(object);
        grafted.cinfos.push(GraftCinfo { body_a: c.body_a, body_b: c.body_b, data_object: grafted.objects.len() - 1, flags: 0 });
    }
    Ok(grafted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ragdoll_with_motors(motors: HkxValue) -> HkxObject {
        HkxObject {
            name: None,
            offset: 0,
            signature: 0,
            class_name: "hkpRagdollConstraintData".to_string(),
            members: vec![HkxMember {
                name: "atoms".to_string(),
                value: HkxValue::Object(vec![HkxMember {
                    name: "ragdollMotors".to_string(),
                    value: HkxValue::Object(vec![HkxMember {
                        name: "motors".to_string(),
                        value: motors,
                    }]),
                }]),
            }],
        }
    }

    fn motors_of(object: &HkxObject) -> Vec<HkxValue> {
        let atoms = object.members[0].value.as_object_members().unwrap();
        let ragdoll = atoms[0].value.as_object_members().unwrap();
        match &ragdoll[0].value {
            HkxValue::Array(values) => values.clone(),
            _ => panic!("motors not an array"),
        }
    }

    #[test]
    fn ragdoll_motor_slots_pad_empty_and_keep_populated() {
        let mut objects = vec![ragdoll_with_motors(HkxValue::Array(Vec::new()))];
        normalize_ragdoll_motor_slots(&mut objects);
        assert_eq!(objects.len(), 1, "must not append a motor object");
        assert_eq!(
            motors_of(&objects[0]),
            vec![
                HkxValue::Pointer(None),
                HkxValue::Pointer(None),
                HkxValue::Pointer(None)
            ]
        );
        let motors = HkxValue::Array(vec![
            HkxValue::Pointer(Some(7)),
            HkxValue::Pointer(Some(7)),
            HkxValue::Pointer(Some(7)),
        ]);
        let mut objects = vec![ragdoll_with_motors(motors.clone())];
        normalize_ragdoll_motor_slots(&mut objects);
        assert_eq!(
            motors_of(&objects[0]),
            vec![
                HkxValue::Pointer(Some(7)),
                HkxValue::Pointer(Some(7)),
                HkxValue::Pointer(Some(7)),
            ]
        );
    }
}
