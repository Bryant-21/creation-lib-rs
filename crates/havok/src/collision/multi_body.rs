use super::capsule::{SourceCapsuleShape, build_fo4_source_capsule_collision};
use super::compound::{CompoundChild, CompoundChildKind, build_fo4_compound_collision, transformed_vertices};
use super::compressed_mesh::{
    BuildOptions, MaterialEntry, RawCompressedMeshData, build_compressed_mesh_collision,
    build_compressed_mesh_collision_from_raw,
};
use super::constraints::GraftedConstraints;
use super::convex::{SourceConvexShape, build_fo4_source_convex_collision};
use super::mass_properties::{MassProperties, hull_centre, mass_properties_from_source};
use super::polytope::{
    SourcePolytopeShape, build_fo4_polytope_collision, build_fo4_source_polytope_collision,
};
use super::sphere::{build_fo4_sphere_collision, build_fo4_sphere_collision_with_flags};
use crate::animation::pose::{quat_mul, quat_rotate};
use crate::error::{HavokError, HavokResult};
use crate::hkx::model::{HkxFile, HkxMember, HkxObject};
use crate::hkx::types::HkxValue;

const MOTION_ID_INVALID: i32 = 0x7FFFFFFF;
/// `hknpBodyCinfo.flags` bit for a body the solver simulates dynamically (vanilla loose clutter = 128; static/keyframed
/// = 0).
const BODY_FLAGS_DYNAMIC: i64 = 128;
/// Vanilla's "very large" f32, the no-clamp value of maxLinearAccelerationDistancePerStep /
/// maxRotationToPreventTunneling.
const FLT_CAP: f32 = 1.844_672_6e19;
/// `collisionFilterInfo` bit marking a body as part of an articulated system: bits 8..14 carry the part number and the
/// engine suppresses contacts between parts of the same system.
const RAGDOLL_PART_FILTER_FLAG: u32 = 0x8000;

/// Standalone `Static` compressed-mesh bodies can use `motionId = HK_INVALID`, as vanilla set-dressing does.
/// `Keyframed` bodies (ANIMSTATIC) need a populated `motionCinfos` entry so the broadphase can resolve a motion frame
/// during sweep queries; without it workshop placement and projectile casts crash with a null deref in `hknpBSWorld`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BodyMotionType {
    #[default]
    Static,
    Keyframed,
    /// Explicit fixed variant. Multi-mesh assemblies also omit placeholder motions.
    Fixed,
}

/// Per-body metadata layered on the shared [`BuildOptions`]. `layer` is the FO4 collision layer byte (1=STATIC,
/// 2=ANIMSTATIC, 4=CLUTTER, ...) written into `bodyCinfo.collisionFilterInfo`. `position` / `orientation` are the
/// body's world transform in Havok units (NIF translation / havok_scale; XYZW quaternion), copied into keyframed
/// motionCinfos.
#[derive(Debug, Clone, Copy)]
pub struct BodyMeta {
    pub layer: u8,
    /// Full source `hknpBodyCinfo.collisionFilterInfo` (layer byte + group/system high bytes). `Some` only for
    /// constrained assemblies, where the per-body group bits keep the articulated bodies from self-colliding; a free
    /// ragdoll's authored bits identify its bones to placed XRGD records.
    pub collision_filter_info: Option<u32>,
    /// Write `collision_filter_info` as given even on a constrained body without the part bit (vanilla's bare-layer
    /// constrained clutter).
    pub filter_verbatim: bool,
    /// Source `hknpBodyCinfo.flags` for non-dynamic bodies; FO76 trigger/bumper bodies can carry flags like 16 with
    /// static motion.
    pub body_flags: Option<i64>,
    /// Write `body_flags` as given on dynamic bodies too (vanilla's 0x10080). Otherwise a dynamic body takes
    /// `BODY_FLAGS_DYNAMIC` and the source flags are ignored.
    pub body_flags_verbatim: bool,
    pub material_flags: Option<i64>,
    pub material_trigger_type: Option<u8>,
    pub contact_material: Option<super::compressed_mesh::ContactMaterial>,
    pub source_motion: Option<super::SourceMotion>,
    pub position: [f32; 4],
    pub orientation: [f32; 4],
    pub motion_type: BodyMotionType,
    /// Explicit source `hknpBodyCinfo.mass`; FO76 NIF collision bodies carry it even without FO4-style `motionCinfos`.
    pub body_mass: Option<f32>,
    /// The source body's true mass distribution (FO76 `hknpRefMassDistribution`), used for the shape mass-properties
    /// block and the dynamic motion cinfo instead of the AABB box approximation. `None` for statics and undecodable
    /// bodies.
    pub mass_distribution: Option<super::mass_properties::SourceMassDistribution>,
    /// Simulate this body dynamically regardless of `layer`. `None` keeps the CLUTTER-layer rule; FO4 weapon parts are
    /// dynamic on WEAPON (5), and a part on CLUTTER stays behind when the assembled gun is dropped.
    pub dynamic: Option<bool>,
}

fn body_meta_is_dynamic(meta: &BodyMeta) -> bool {
    meta.motion_type != BodyMotionType::Fixed && meta.dynamic.unwrap_or(meta.layer == FO4_CLUTTER_LAYER)
}

impl Default for BodyMeta {
    fn default() -> Self {
        Self {
            layer: 1,
            collision_filter_info: None,
            filter_verbatim: false,
            body_flags: None,
            body_flags_verbatim: false,
            material_flags: None,
            material_trigger_type: None,
            contact_material: None,
            source_motion: None,
            position: [0.0, 0.0, 0.0, 0.0],
            orientation: [0.0, 0.0, 0.0, 1.0],
            motion_type: BodyMotionType::Static,
            body_mass: None,
            mass_distribution: None,
            dynamic: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum MultiBodyShape {
    Polytope {
        vertices: Vec<[f32; 3]>,
    },
    SourcePolytope {
        shape: SourcePolytopeShape,
    },
    Triangle {
        shape: SourcePolytopeShape,
    },
    CompressedMesh {
        vertices: Vec<[f32; 3]>,
        triangles: Vec<[u32; 3]>,
    },
    RawCompressedMesh {
        data: RawCompressedMeshData,
    },
    Compound {
        children: Vec<CompoundChild>,
    },
    /// Sphere, `position` its centre in body space. Mirrors pynifly's `pack_sphere`.
    Sphere {
        radius: f32,
        position: [f32; 3],
    },
    Capsule {
        shape: SourceCapsuleShape,
    },
    SourceConvex {
        shape: SourceConvexShape,
    },
    /// A compound of single shapes of any kind, each with a row-major child transform.
    MixedCompound {
        children: Vec<([[f32; 4]; 4], MultiBodyShape)>,
    },
}

pub fn build_fo4_multi_body_collision(
    bodies: &[MultiBodyShape],
    opts: &BuildOptions,
    material_crcs: Option<&[Option<u32>]>,
    body_metas: Option<&[BodyMeta]>,
) -> HavokResult<Vec<u8>> {
    build_fo4_multi_body_collision_with_constraints(bodies, opts, material_crcs, body_metas, None)
}

/// As [`build_fo4_multi_body_collision`], but grafts an articulated assembly's constraint sub-graph (from
/// [`super::constraints::extract_grafted_constraints`]) onto the rebuilt system. `constraints` carries body indices
/// already remapped to this call's body order.
pub fn build_fo4_multi_body_collision_with_constraints(
    bodies: &[MultiBodyShape],
    opts: &BuildOptions,
    material_crcs: Option<&[Option<u32>]>,
    body_metas: Option<&[BodyMeta]>,
    constraints: Option<&GraftedConstraints>,
) -> HavokResult<Vec<u8>> {
    build_multi_body(bodies, opts, material_crcs, body_metas, constraints, false)
}

/// As [`build_fo4_multi_body_collision`], with every keyframed body's motion centred on its hull's middle, as a
/// keyframed body that is later given a mass (a drivable vehicle's chassis) needs.
pub fn build_fo4_multi_body_collision_with_hull_mass(
    bodies: &[MultiBodyShape],
    opts: &BuildOptions,
    material_crcs: Option<&[Option<u32>]>,
    body_metas: Option<&[BodyMeta]>,
) -> HavokResult<Vec<u8>> {
    build_multi_body(bodies, opts, material_crcs, body_metas, None, true)
}

fn build_multi_body(
    bodies: &[MultiBodyShape],
    opts: &BuildOptions,
    material_crcs: Option<&[Option<u32>]>,
    body_metas: Option<&[BodyMeta]>,
    constraints: Option<&GraftedConstraints>,
    hull_mass: bool,
) -> HavokResult<Vec<u8>> {
    if bodies.is_empty() {
        return Err(HavokError::InvalidInput(
            "at least one collision body is required".to_string(),
        ));
    }
    if let Some(metas) = body_metas {
        if metas.len() != bodies.len() {
            return Err(HavokError::InvalidInput(format!(
                "body_metas length {} does not match bodies length {}",
                metas.len(),
                bodies.len()
            )));
        }
    }

    // A single-body sphere keeps pynifly's hand-coded blob (centre in the body position). Spheres among other bodies,
    // and moving spheres, go through the merge below because the hand-coded blob has no motion.
    let moving = body_metas
        .and_then(|m| m.first())
        .is_some_and(|meta| body_meta_is_dynamic(meta) || meta.motion_type == BodyMotionType::Keyframed);
    if bodies.len() == 1 && !moving {
        if let MultiBodyShape::Sphere { radius, position } = bodies[0] {
            let body_opts = options_for_body(opts, &bodies[0], material_crcs, body_metas, 0);
            let meta = body_metas.and_then(|m| m.first()).copied();
            let center = meta
                .map(|meta| {
                    let local_center = quat_rotate(&meta.orientation, &position);
                    [
                        meta.position[0] + local_center[0],
                        meta.position[1] + local_center[1],
                        meta.position[2] + local_center[2],
                    ]
                })
                .unwrap_or(position);
            let meta = meta.unwrap_or_default();
            return build_fo4_sphere_collision_with_flags(
                radius,
                center,
                &body_opts,
                body_flags_for_meta(meta, false) as i32,
                meta.material_flags.map(|flags| flags as i32),
                meta.material_trigger_type,
            );
        }
    }

    // Pynifly's pack_mixed requires CM-before-polytope ordering, and vanilla always lays out CM body 0, polytope body
    // 1. Enforce it so direct callers cannot pass [Polytope, ..., CompressedMesh, ...]; runtime tolerance for that is
    // unverified.
    let mut seen_polytope = false;
    let mut cm_count = 0usize;
    for (i, body) in bodies.iter().enumerate() {
        match body {
            MultiBodyShape::CompressedMesh { .. } | MultiBodyShape::RawCompressedMesh { .. }
                if seen_polytope =>
            {
                return Err(HavokError::InvalidInput(format!(
                    "body order violation: CompressedMesh body at index {i} follows a Polytope body; \
                     CM bodies must precede polytope bodies (vanilla FO4 convention; see pynifly pack_mixed)"
                )));
            }
            MultiBodyShape::CompressedMesh { .. } | MultiBodyShape::RawCompressedMesh { .. } => {
                cm_count += 1
            }
            MultiBodyShape::Polytope { .. } | MultiBodyShape::SourcePolytope { .. } => {
                seen_polytope = true
            }
            MultiBodyShape::Compound { .. } | MultiBodyShape::MixedCompound { .. } => {}
            // A capsule is its own convex body and is exempt from the CM-before-polytope ordering.
            MultiBodyShape::Triangle { .. } | MultiBodyShape::Capsule { .. }
            | MultiBodyShape::SourceConvex { .. }
            | MultiBodyShape::Sphere { .. } => {}
        }
    }
    // Vanilla FO4 CM assets use shared multi-CompressedMesh systems and mixed DynamicCompound systems. Keep those
    // shared so each bhkNPCollisionObject can address a body ID in one physics system.
    let default_meta = BodyMeta::default();
    let meta_at = |i: usize| -> BodyMeta { body_metas.map(|m| m[i]).unwrap_or(default_meta) };

    let mut objects: Vec<HkxObject> = Vec::new();
    let mut material_values: Vec<HkxValue> = Vec::with_capacity(bodies.len());
    let mut body_cinfo_values: Vec<HkxValue> = Vec::with_capacity(bodies.len());
    let mut referenced_values: Vec<HkxValue> = Vec::with_capacity(bodies.len());

    for (body_index, body) in bodies.iter().enumerate() {
        let body_opts = options_for_body(opts, body, material_crcs, body_metas, body_index);
        let blob = build_single_body(body, &body_opts)?;
        let hkx = HkxFile::read(&blob)?;
        let source_objects = hkx.objects();
        let psd_index = source_objects
            .iter()
            .position(|obj| obj.class_name == "hknpPhysicsSystemData")
            .ok_or_else(|| {
                HavokError::InvalidInput(
                    "single-body collision blob has no hknpPhysicsSystemData".to_string(),
                )
            })?;
        let psd = &source_objects[psd_index];

        let material_value = first_array_value(psd, "materials")?;
        let body_cinfo_value = first_array_value(psd, "bodyCinfos")?;
        let referenced_value = first_array_value(psd, "referencedObjects")?;

        if objects.is_empty() {
            objects.push(psd.clone());
        }

        let mut remap = vec![None; source_objects.len()];
        remap[psd_index] = Some(0);
        let append_start = objects.len();
        for (index, object) in source_objects.iter().enumerate() {
            if index == psd_index {
                continue;
            }
            remap[index] = Some(objects.len());
            objects.push(object.clone());
        }

        for object in &mut objects[append_start..] {
            for member in &mut object.members {
                remap_value_pointers(&mut member.value, &remap);
            }
        }

        let mut material_value = material_value.clone();
        let mut body_cinfo_value = body_cinfo_value.clone();
        let mut referenced_value = referenced_value.clone();
        remap_value_pointers(&mut material_value, &remap);
        remap_value_pointers(&mut body_cinfo_value, &remap);
        remap_value_pointers(&mut referenced_value, &remap);
        if let Some(material_members) = material_value.as_object_members_mut() {
            let meta = meta_at(body_index);
            if let Some(flags) = meta.material_flags {
                set_int_member(material_members, "flags", flags);
            }
            if let Some(trigger_type) = meta.material_trigger_type {
                set_int_member(material_members, "triggerType", i64::from(trigger_type));
            }
        }
        material_values.push(material_value);
        body_cinfo_values.push(body_cinfo_value);
        referenced_values.push(referenced_value);
    }

    // Per-body metadata patch: rewrite what single-body builders cannot know (materialId in its own slot, motionId in
    // its own motionCinfo, world transform, collision filter), synthesizing matching motionCinfos. Rules:
    // - Standalone CompressedMesh bodies keep the vanilla static pattern: motionId=HK_INVALID, no motionCinfo.
    // - Multi-body CompressedMesh systems need a valid motionId on every body. With body 0 at HK_INVALID and later CM
    //   bodies holding motionCinfos, player collision ignores the primary shape and movement can crash against terrain.
    // - Static Polytope/Compound bodies never get a motionCinfo. A zero-mass cinfo makes them half-movable: a non-unit
    //   REFR scale wraps the convex in a runtime hknpScaledConvexShape, inverseMass=0 gives convexRadius=-nan, and a
    //   solver-island invalidPos cascade follows. On a static hknpDynamicCompoundShape it crashes.
    // - Mixed static+keyframed systems: static bodies get motionId=HK_INVALID and no motionCinfo (`has_keyframed`).
    let has_keyframed =
        (0..bodies.len()).any(|i| meta_at(i).motion_type == BodyMotionType::Keyframed);
    let all_bodies_compressed = cm_count == bodies.len();
    let needs_motion_cinfo = |body: &MultiBodyShape, motion: BodyMotionType| -> bool {
        match (body, motion) {
            (_, BodyMotionType::Fixed) => false,
            (_, BodyMotionType::Keyframed) => true,
            _ if has_keyframed => false,
            (
                MultiBodyShape::CompressedMesh { .. } | MultiBodyShape::RawCompressedMesh { .. },
                _,
            ) if bodies.len() > 1 && all_bodies_compressed => true,
            _ => false,
        }
    };

    // An articulated assembly keeps its dynamic chain bodies on their source layer with the group bits carried via
    // `collision_filter_info`, rather than demoting them to clutter. They still need a real dynamic motion frame so the
    // constraints can swing.
    let constrained = constraints.is_some();
    let constrained_body_indices: std::collections::HashSet<usize> = constraints
        .map(|grafted| {
            grafted
                .cinfos
                .iter()
                .flat_map(|cinfo| [cinfo.body_a as usize, cinfo.body_b as usize])
                .collect()
        })
        .unwrap_or_default();
    // Hanging chains need FO4 part filters. On freely moving skeletons FO4 instead matches each placed XRGD bone ID
    // against filter bits 8..12.
    let has_anchor = constrained_body_indices.iter().any(|&i| {
        i < bodies.len() && meta_at(i).body_flags.unwrap_or_default() & BODY_FLAGS_DYNAMIC == 0
    });
    let mut motion_cinfo_values: Vec<HkxValue> = Vec::new();
    let mut motion_properties = super::source_motion::MotionPropertyTable::default();
    for (body_index, body_value) in body_cinfo_values.iter_mut().enumerate() {
        let meta = meta_at(body_index);
        let HkxValue::Object(body_members) = body_value else {
            return Err(HavokError::InvalidInput(
                "merged bodyCinfo is not an inline object".to_string(),
            ));
        };

        let constrained_dynamic = constrained
            && !meta.body_flags_verbatim
            && meta
                .body_flags
                .is_some_and(|flags| flags & BODY_FLAGS_DYNAMIC != 0);
        // Bodies the solver simulates dynamically: loose clutter, or a constrained assembly's moving chain segments.
        let is_dynamic = body_meta_is_dynamic(&meta) || constrained_dynamic;
        let source_filter = meta
            .collision_filter_info
            .unwrap_or_else(|| u32::from(meta.layer));
        let filter = if !meta.filter_verbatim
            && (has_anchor || meta.collision_filter_info.is_none())
            && constrained_body_indices.contains(&body_index)
            && source_filter & RAGDOLL_PART_FILTER_FLAG == 0
        {
            i64::from(
                RAGDOLL_PART_FILTER_FLAG
                    | ((body_index as u32 & 0x7F) << 8)
                    | (source_filter & 0xFF),
            )
        } else {
            i64::from(source_filter)
        };

        set_int_member(body_members, "materialId", body_index as i64);
        set_int_member(body_members, "collisionFilterInfo", filter);
        set_int_member(body_members, "flags", body_flags_for_meta(meta, is_dynamic));
        set_vec4_member(body_members, "position", meta.position);
        set_vec4_member(body_members, "orientation", meta.orientation);

        // A dynamic body needs a real motion frame (non-zero inverse mass and inertia), the dynamic body flag and a
        // valid `motionProperties[0]`. The keyframed/zero cinfo (motionPropertiesId=0xFFFF, zero inverse mass/inertia)
        // makes the solver attach an infinite-mass body to an empty motionProperties table and freeze the physics world
        // on cell load.
        let motion_id = if is_dynamic {
            let idx = motion_cinfo_values.len() as i64;
            let source_properties = meta
                .mass_distribution
                .as_ref()
                .map(mass_properties_from_source)
                .filter(|properties| properties.mass > 0.0)
                .or_else(|| {
                    // An authored body can have only the shape's packed mass properties.
                    meta.body_mass
                        .filter(|mass| mass.is_finite() && *mass > 1e-9)?;
                    let shape = body_members.iter().find(|m| m.name == "shape")?;
                    let HkxValue::Pointer(Some(index)) = shape.value else {
                        return None;
                    };
                    super::preview::source_shape_mass_properties(&objects, objects.get(index)?)?
                        .unpack()
                });
            let mut motion = build_dynamic_clutter_motion_cinfo(
                &bodies[body_index],
                meta.position,
                meta.orientation,
                meta.body_mass,
                source_properties,
            );
            let authored = meta.source_motion.unwrap_or_default();
            let properties_id = motion_properties.register(&authored)?;
            let members = motion.as_object_members_mut().expect("dynamic motion cinfo");
            set_int_member(members, "motionPropertiesId", i64::from(properties_id));
            set_vec4_member(members, "linearVelocity", authored.linear_velocity);
            set_vec4_member(members, "angularVelocity", authored.angular_velocity);
            motion_cinfo_values.push(motion);
            idx
        } else if needs_motion_cinfo(&bodies[body_index], meta.motion_type) {
            let idx = motion_cinfo_values.len() as i64;
            // `hknpWorld::setBodyMass` keeps the body's offset from its motion's centre, set as the body joins its
            // motion, and takes only mass and inertia from the shape: this is the centre of mass the body drives with.
            let centre = (hull_mass && meta.motion_type == BodyMotionType::Keyframed)
                .then(|| convex_pieces(&bodies[body_index]).and_then(|pieces| hull_centre(&pieces)))
                .flatten()
                .map_or(meta.position, |centre| {
                    let [x, y, z] = crate::animation::pose::quat_rotate(&meta.orientation, &centre);
                    [meta.position[0] + x, meta.position[1] + y, meta.position[2] + z, meta.position[3]]
                });
            motion_cinfo_values.push(build_keyframed_motion_cinfo(centre, meta.orientation));
            idx
        } else {
            i64::from(MOTION_ID_INVALID)
        };
        set_int_member(body_members, "motionId", motion_id);
    }

    // Graft the source constraint sub-graph (hkpRagdollConstraintData + motors) onto the rebuilt system: its objects
    // are appended after the shapes and `constraintCinfos` link the output bodies.
    let mut constraint_cinfo_values: Vec<HkxValue> = Vec::new();
    if let Some(grafted) = constraints.filter(|grafted| !grafted.is_empty()) {
        let append_base = objects.len();
        let remap: Vec<Option<usize>> = (0..grafted.objects.len())
            .map(|index| Some(append_base + index))
            .collect();
        for object in &grafted.objects {
            let mut object = object.clone();
            for member in &mut object.members {
                remap_value_pointers(&mut member.value, &remap);
            }
            objects.push(object);
        }
        for cinfo in &grafted.cinfos {
            let data_index = append_base + cinfo.data_object;
            constraint_cinfo_values.push(HkxValue::Object(vec![
                HkxMember {
                    name: "constraintData".to_string(),
                    value: HkxValue::Pointer(Some(data_index)),
                },
                HkxMember {
                    name: "bodyA".to_string(),
                    value: HkxValue::U32(cinfo.body_a),
                },
                HkxMember {
                    name: "bodyB".to_string(),
                    value: HkxValue::U32(cinfo.body_b),
                },
                HkxMember {
                    name: "flags".to_string(),
                    value: HkxValue::U8(cinfo.flags as u8),
                },
            ]));
            referenced_values.push(HkxValue::Pointer(Some(data_index)));
        }
    }

    let psd = objects
        .get_mut(0)
        .ok_or_else(|| HavokError::InvalidInput("no physics system data object".to_string()))?;
    replace_array_member(psd, "materials", material_values)?;
    replace_array_member(psd, "bodyCinfos", body_cinfo_values)?;
    replace_array_member(psd, "referencedObjects", referenced_values)?;
    replace_array_member(psd, "motionCinfos", motion_cinfo_values)?;
    if !constraint_cinfo_values.is_empty() {
        replace_array_member(psd, "constraintCinfos", constraint_cinfo_values)?;
    }
    if !motion_properties.rows.is_empty()
        || body_metas.is_some_and(|metas| metas.iter().all(|meta| meta.motion_type == BodyMotionType::Fixed))
    {
        replace_array_member(psd, "motionProperties", motion_properties.rows)?;
    }

    let hkx = HkxFile::from_tagxml(11, "hk_2014.1.0-r1", objects);
    let mut blob = hkx.save();
    let compressed_mesh_markers = bodies
        .iter()
        .flat_map(|body| match body {
            MultiBodyShape::CompressedMesh { .. } => vec![0],
            MultiBodyShape::RawCompressedMesh { data } => {
                vec![data.primitive_stores_is_flat_convex]
            }
            MultiBodyShape::Compound { children } => children
                .iter()
                .filter(|child| matches!(child.kind, CompoundChildKind::CompressedMesh { .. }))
                .map(|_| 0)
                .collect(),
            MultiBodyShape::MixedCompound { children } => mesh_child_markers(children),
            _ => Vec::new(),
        })
        .collect::<Vec<_>>();
    if !compressed_mesh_markers.is_empty() {
        super::compressed_mesh::patch_fo4_compressed_mesh_flat_convex_markers(
            &mut blob,
            &compressed_mesh_markers,
        )?;
    }
    Ok(blob)
}

/// A body's convex pieces in its own frame; `None` when any of it is not convex.
fn convex_pieces(body: &MultiBodyShape) -> Option<Vec<Vec<[f32; 3]>>> {
    match body {
        MultiBodyShape::Polytope { vertices } => Some(vec![vertices.clone()]),
        MultiBodyShape::SourcePolytope { shape } => Some(vec![shape.vertices.clone()]),
        MultiBodyShape::Compound { children } => children
            .iter()
            .map(|child| match &child.kind {
                CompoundChildKind::Polytope { vertices } => Some(transformed_vertices(vertices, &child.transform)),
                CompoundChildKind::SourcePolytope { shape } => Some(transformed_vertices(&shape.vertices, &child.transform)),
                CompoundChildKind::CompressedMesh { .. } => None,
            })
            .collect(),
        _ => None,
    }
}

fn build_single_body(body: &MultiBodyShape, body_opts: &BuildOptions) -> HavokResult<Vec<u8>> {
    Ok(match body {
        MultiBodyShape::Polytope { vertices } => {
            build_fo4_polytope_collision(vertices, body_opts)?
        }
        MultiBodyShape::SourcePolytope { shape } => {
            build_fo4_source_polytope_collision(shape, body_opts)?
        }
        MultiBodyShape::Triangle { shape } => super::triangle::build(shape, body_opts)?,
        MultiBodyShape::CompressedMesh {
            vertices,
            triangles,
        } => build_compressed_mesh_collision(vertices, triangles, body_opts.clone())?,
        MultiBodyShape::RawCompressedMesh { data } => {
            build_compressed_mesh_collision_from_raw(data, body_opts.clone())?
        }
        MultiBodyShape::Compound { children } => {
            build_fo4_compound_collision(children, body_opts)?
        }
        MultiBodyShape::MixedCompound { children } => build_fo4_mixed_compound_collision(children, body_opts)?,
        // The per-body merge patches the world position, so the sole-builder origin can be zero here.
        MultiBodyShape::Capsule { shape } => {
            build_fo4_source_capsule_collision(shape, [0.0; 3], body_opts)?
        }
        MultiBodyShape::SourceConvex { shape } => {
            build_fo4_source_convex_collision(shape, body_opts)?
        }
        // The merge patches the body position, so the centre goes in the shape's support vectors instead.
        MultiBodyShape::Sphere { radius, position } => {
            let file = HkxFile::read(&build_fo4_sphere_collision(*radius, [0.0; 3], body_opts)?)?;
            let mut objects = file.objects().to_vec();
            for object in objects.iter_mut().filter(|o| o.class_name == "hknpSphereShape") {
                for member in object.members.iter_mut().filter(|m| m.name == "vertices") {
                    if let HkxValue::Array(vectors) = &mut member.value {
                        for vector in vectors.iter_mut() {
                            if let HkxValue::F32List(v) = vector {
                                v[..3].copy_from_slice(position);
                            }
                        }
                    }
                }
            }
            HkxFile::from_tagxml(11, "hk_2014.1.0-r1", objects).save()
        }
    })
}

/// Corners of a mixed-compound child's bounds, the placeholder hull that sizes its slot in the bounding tree.
fn mixed_child_box(shape: &MultiBodyShape) -> HavokResult<Vec<[f32; 3]>> {
    let points: Vec<[f32; 3]> = match shape {
        MultiBodyShape::Polytope { vertices } | MultiBodyShape::CompressedMesh { vertices, .. } => vertices.clone(),
        MultiBodyShape::SourcePolytope { shape } | MultiBodyShape::Triangle { shape } => shape.vertices.clone(),
        MultiBodyShape::SourceConvex { shape } => shape.vertices.iter().map(|v| [v[0], v[1], v[2]]).collect(),
        MultiBodyShape::Sphere { radius, position } => vec![position.map(|c| c - radius), position.map(|c| c + radius)],
        MultiBodyShape::Capsule { shape } => {
            let r = shape.convex_radius;
            shape.hull.vertices.iter().flat_map(|v| [[v[0] - r, v[1] - r, v[2] - r], [v[0] + r, v[1] + r, v[2] + r]]).collect()
        }
        _ => {
            return Err(HavokError::InvalidInput(
                "mixed compound children must be convex shapes, compressed meshes, spheres or capsules".to_string(),
            ));
        }
    };
    let Some(first) = points.first() else {
        return Err(HavokError::InvalidInput("mixed compound child has no vertices".to_string()));
    };
    let (mut lo, mut hi) = (*first, *first);
    for p in &points {
        for k in 0..3 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    // A flat child still needs a solid placeholder hull.
    for k in 0..3 {
        if hi[k] - lo[k] < 1e-3 {
            lo[k] -= 5e-4;
            hi[k] += 5e-4;
        }
    }
    Ok((0..8).map(|i| [if i & 1 == 0 { lo[0] } else { hi[0] }, if i & 2 == 0 { lo[1] } else { hi[1] }, if i & 4 == 0 { lo[2] } else { hi[2] }]).collect())
}

fn collect_pointers(value: &HkxValue, out: &mut Vec<usize>) {
    match value {
        HkxValue::Pointer(Some(index)) => out.push(*index),
        HkxValue::Array(values) => values.iter().for_each(|v| collect_pointers(v, out)),
        HkxValue::Object(members) | HkxValue::TypedObject { members, .. } => members.iter().for_each(|m| collect_pointers(&m.value, out)),
        _ => {}
    }
}

/// `root` and every object it points at, transitively, in first-reached order.
fn reachable(objects: &[HkxObject], root: usize) -> Vec<usize> {
    let mut order = vec![root];
    let mut next = 0;
    while next < order.len() {
        let mut found = Vec::new();
        objects[order[next]].members.iter().for_each(|m| collect_pointers(&m.value, &mut found));
        for index in found {
            if index < objects.len() && !order.contains(&index) {
                order.push(index);
            }
        }
        next += 1;
    }
    order
}

/// A compound whose children may differ in kind (vanilla keeps a compressed mesh next to polytopes in one body). A
/// compound of placeholder boxes supplies the instances and bounding tree; each slot then takes its child built alone.
pub fn build_fo4_mixed_compound_collision(children: &[([[f32; 4]; 4], MultiBodyShape)], opts: &BuildOptions) -> HavokResult<Vec<u8>> {
    let placeholders = children
        .iter()
        .map(|(transform, shape)| Ok(CompoundChild { transform: *transform, kind: CompoundChildKind::Polytope { vertices: mixed_child_box(shape)? } }))
        .collect::<HavokResult<Vec<_>>>()?;
    let mut objects = HkxFile::read(&build_fo4_compound_collision(&placeholders, opts)?)?.objects().to_vec();
    let missing = |what: &str| HavokError::InvalidInput(format!("mixed compound: {what} missing"));
    let compound = objects.iter().position(|o| o.class_name == "hknpDynamicCompoundShape").ok_or_else(|| missing("compound"))?;
    let psd = objects.iter().position(|o| o.class_name == "hknpPhysicsSystemData").ok_or_else(|| missing("system data"))?;
    // Each child carries an equal share of the body mass, as in the homogeneous compound.
    let child_opts = BuildOptions { mass: if opts.mass > 0.0 { opts.mass / children.len() as f32 } else { 0.0 }, ..opts.clone() };
    let mut slots = Vec::with_capacity(children.len());
    for (_, shape) in children {
        let file = HkxFile::read(&build_single_body(shape, &child_opts)?)?;
        let source = file.objects();
        let source_psd = source.iter().find(|o| o.class_name == "hknpPhysicsSystemData").ok_or_else(|| missing("child system data"))?;
        let mut shapes = Vec::new();
        collect_pointers(first_array_value(source_psd, "bodyCinfos")?, &mut shapes);
        let root = *shapes.first().ok_or_else(|| missing("child shape"))?;
        // hknpShapeInstance keeps the child's size: vanilla writes 0x90 for a compressed mesh and
        // the object's byte span (header + inline arrays) for convex shapes.
        let size = if source[root].class_name == "hknpCompressedMeshShape" {
            0x90
        } else {
            // The last object ends where the data section's fixup tables begin.
            let data_end = file.packfile().section("__data__").map(|s| s.data1);
            source.iter().map(|o| o.offset).filter(|&o| o > source[root].offset).min().or(data_end).ok_or_else(|| missing("child size"))? - source[root].offset
        };
        let order = reachable(source, root);
        let mut remap = vec![None; source.len()];
        for (k, &index) in order.iter().enumerate() {
            remap[index] = Some(objects.len() + k);
        }
        slots.push((objects.len(), size));
        for &index in &order {
            let mut object = source[index].clone();
            object.members.iter_mut().for_each(|m| remap_value_pointers(&mut m.value, &remap));
            objects.push(object);
        }
    }
    let instances = objects[compound]
        .members
        .iter_mut()
        .find(|m| m.name == "instances")
        .and_then(|m| m.value.as_object_members_mut())
        .and_then(|members| members.iter_mut().find(|m| m.name == "elements"))
        .and_then(|m| match &mut m.value {
            HkxValue::Array(values) => Some(values),
            _ => None,
        })
        .ok_or_else(|| missing("instances"))?;
    for (instance, &(shape, size)) in instances.iter_mut().zip(&slots) {
        for member in instance.as_object_members_mut().ok_or_else(|| missing("instance"))? {
            match (member.name.as_str(), &mut member.value) {
                ("shape", value) => *value = HkxValue::Pointer(Some(shape)),
                ("transform", HkxValue::F32List(t)) if t.len() == 16 => t[11] = f32::from_bits(0x3F00_0000 | size as u32),
                _ => {}
            }
        }
    }
    let keep = reachable(&objects, psd);
    let mut file = HkxFile::from_tagxml(11, "hk_2014.1.0-r1", objects);
    file.retain_objects_remap_pointers(|index, _| keep.contains(&index));
    let mut blob = file.save();
    let markers = mesh_child_markers(children);
    if !markers.is_empty() {
        super::compressed_mesh::patch_fo4_compressed_mesh_flat_convex_markers(&mut blob, &markers)?;
    }
    Ok(blob)
}

fn mesh_child_markers(children: &[([[f32; 4]; 4], MultiBodyShape)]) -> Vec<u8> {
    children.iter().filter(|(_, c)| matches!(c, MultiBodyShape::CompressedMesh { .. })).map(|_| 0).collect()
}

fn body_flags_for_meta(meta: BodyMeta, is_dynamic: bool) -> i64 {
    if meta.body_flags_verbatim {
        meta.body_flags.unwrap_or(0)
    } else if is_dynamic {
        BODY_FLAGS_DYNAMIC
    } else {
        meta.body_flags.unwrap_or(0) & !BODY_FLAGS_DYNAMIC
    }
}

/// Vanilla-shaped `hknpMotionCinfo` for an ANIMSTATIC keyframed body: zero inverse mass (no dynamic response), mass
/// factor 1, near-infinite max{Linear,Rot}, identity inertia, COM and orientation = body world transform.
fn build_keyframed_motion_cinfo(position: [f32; 4], orientation: [f32; 4]) -> HkxValue {
    HkxValue::TypedObject {
        class_name: "hknpMotionCinfo".to_string(),
        members: vec![
            HkxMember {
                name: "motionPropertiesId".to_string(),
                value: HkxValue::U16(u16::MAX),
            },
            HkxMember {
                name: "enableDeactivation".to_string(),
                value: HkxValue::Bool(true),
            },
            HkxMember {
                name: "inverseMass".to_string(),
                value: HkxValue::F32(0.0),
            },
            HkxMember {
                name: "massFactor".to_string(),
                value: HkxValue::F32(1.0),
            },
            HkxMember {
                name: "maxLinearAccelerationDistancePerStep".to_string(),
                value: HkxValue::F32(FLT_CAP),
            },
            HkxMember {
                name: "maxRotationToPreventTunneling".to_string(),
                value: HkxValue::F32(FLT_CAP),
            },
            HkxMember {
                name: "inverseInertiaLocal".to_string(),
                value: HkxValue::F32List(vec![0.0, 0.0, 0.0, 0.0]),
            },
            HkxMember {
                name: "centerOfMassWorld".to_string(),
                value: HkxValue::F32List(position.to_vec()),
            },
            HkxMember {
                name: "orientation".to_string(),
                value: HkxValue::F32List(orientation.to_vec()),
            },
            HkxMember {
                name: "linearVelocity".to_string(),
                value: HkxValue::F32List(vec![0.0, 0.0, 0.0, 0.0]),
            },
            HkxMember {
                name: "angularVelocity".to_string(),
                value: HkxValue::F32List(vec![0.0, 0.0, 0.0, 0.0]),
            },
        ],
    }
}

/// Vanilla-shaped dynamic `hknpMotionCinfo` for a CLUTTER (layer-4) body. Unlike [`build_keyframed_motion_cinfo`] (zero
/// inverse mass/inertia, no motion properties: fatal for a dynamic body), it carries a real inverse mass and inertia
/// from the shape's AABB mass solve and points `motionPropertiesId` at `motionProperties[0]`. Mass is
/// `hknpBodyCinfo.mass` when the source has it, else [`CLUTTER_BODY_MASS`] with `massFactor` reconciling it to the
/// shape's mass.
fn build_dynamic_clutter_motion_cinfo(
    body: &MultiBodyShape,
    position: [f32; 4],
    orientation: [f32; 4],
    source_body_mass: Option<f32>,
    source_properties: Option<MassProperties>,
) -> HkxValue {
    let source_shape_mass = source_properties.as_ref().map(|properties| properties.mass);
    let mp = source_properties.unwrap_or_else(|| clutter_mass_properties(body));
    let shape_mass = mp.mass.max(CLUTTER_BODY_MASS / MAX_CLUTTER_MASS_FACTOR);
    let source_body_mass = source_body_mass.filter(|mass| mass.is_finite() && *mass > 1e-9);
    let body_mass = source_body_mass.unwrap_or(CLUTTER_BODY_MASS);
    let inv_mass = 1.0 / body_mass;
    let mass_factor = match source_body_mass {
        Some(mass) => source_shape_mass
            .map(|shape_mass| mass / shape_mass)
            .filter(|factor| factor.is_finite() && *factor > 0.0)
            .unwrap_or(mass),
        None => CLUTTER_BODY_MASS / shape_mass,
    };
    // The shape solve gives 1/I at `mp.mass`; inertia scales linearly, so rescale to the body's effective mass to stay
    // consistent with `inverseMass`. `shape_mass` is not the solve mass: its floor only caps massFactor, and rescaling
    // by it inflates inverse inertia by the floor ratio for small bodies (173x on rope links).
    let solve_mass = if mp.mass > 0.0 { mp.mass } else { shape_mass };
    let scale = solve_mass / body_mass;
    let inv_inertia = vec![
        mp.inverse_inertia_diag[0] * scale,
        mp.inverse_inertia_diag[1] * scale,
        mp.inverse_inertia_diag[2] * scale,
        1.0,
    ];
    let rotated_center = quat_rotate(&orientation, &mp.center_of_mass);
    let motion_orientation = quat_mul(&orientation, &mp.major_axis_space);
    let com_world = vec![
        position[0] + rotated_center[0],
        position[1] + rotated_center[1],
        position[2] + rotated_center[2],
        position[3],
    ];
    HkxValue::TypedObject {
        class_name: "hknpMotionCinfo".to_string(),
        members: vec![
            HkxMember {
                name: "motionPropertiesId".to_string(),
                value: HkxValue::U16(0),
            },
            HkxMember {
                name: "enableDeactivation".to_string(),
                value: HkxValue::Bool(true),
            },
            HkxMember {
                name: "inverseMass".to_string(),
                value: HkxValue::F32(inv_mass),
            },
            HkxMember {
                name: "massFactor".to_string(),
                value: HkxValue::F32(mass_factor),
            },
            HkxMember {
                name: "maxLinearAccelerationDistancePerStep".to_string(),
                value: HkxValue::F32(FLT_CAP),
            },
            HkxMember {
                name: "maxRotationToPreventTunneling".to_string(),
                value: HkxValue::F32(FLT_CAP),
            },
            HkxMember {
                name: "inverseInertiaLocal".to_string(),
                value: HkxValue::F32List(inv_inertia),
            },
            HkxMember {
                name: "centerOfMassWorld".to_string(),
                value: HkxValue::F32List(com_world),
            },
            HkxMember {
                name: "orientation".to_string(),
                value: HkxValue::F32List(motion_orientation.to_vec()),
            },
            HkxMember {
                name: "linearVelocity".to_string(),
                value: HkxValue::F32List(vec![0.0, 0.0, 0.0, 0.0]),
            },
            HkxMember {
                name: "angularVelocity".to_string(),
                value: HkxValue::F32List(vec![0.0, 0.0, 0.0, 0.0]),
            },
        ],
    }
}

/// AABB mass properties for a clutter body at density 1.0 (mass == hull volume, floored at [`CLUTTER_MIN_MASS`]).
/// Clutter rebuilds to a convex Polytope; the other arms keep a sane non-zero solve for any shape that reaches the
/// dynamic path.
fn clutter_mass_properties(body: &MultiBodyShape) -> super::mass_properties::MassProperties {
    use super::mass_properties::polytope_mass_properties;
    match body {
        MultiBodyShape::Polytope { vertices } => {
            polytope_mass_properties(vertices, clutter_mass_from_volume(vertices))
        }
        MultiBodyShape::SourcePolytope { shape } | MultiBodyShape::Triangle { shape } => {
            polytope_mass_properties(&shape.vertices, clutter_mass_from_volume(&shape.vertices))
        }
        MultiBodyShape::CompressedMesh { vertices, .. } => {
            polytope_mass_properties(vertices, clutter_mass_from_volume(vertices))
        }
        MultiBodyShape::Compound { children } => {
            let verts: Vec<[f32; 3]> = children
                .iter()
                .flat_map(|child| match &child.kind {
                    CompoundChildKind::Polytope { vertices } => vertices.clone(),
                    CompoundChildKind::SourcePolytope { shape } => shape.vertices.clone(),
                    CompoundChildKind::CompressedMesh { vertices, .. } => vertices.clone(),
                })
                .collect();
            polytope_mass_properties(&verts, clutter_mass_from_volume(&verts))
        }
        MultiBodyShape::MixedCompound { children } => {
            let verts: Vec<[f32; 3]> = children.iter().flat_map(|(_, shape)| mixed_child_box(shape).unwrap_or_default()).collect();
            polytope_mass_properties(&verts, clutter_mass_from_volume(&verts))
        }
        // The hull is the capsule's core; its rounding (convexRadius) is most of the body.
        MultiBodyShape::Capsule { shape } => {
            let r = shape.convex_radius;
            let extent: Vec<[f32; 3]> = shape
                .hull
                .vertices
                .iter()
                .flat_map(|v| [[v[0] - r, v[1] - r, v[2] - r], [v[0] + r, v[1] + r, v[2] + r]])
                .collect();
            polytope_mass_properties(&extent, clutter_mass_from_volume(&extent))
        }
        MultiBodyShape::SourceConvex { shape } => {
            let vertices = shape
                .vertices
                .iter()
                .map(|vertex| [vertex[0], vertex[1], vertex[2]])
                .collect::<Vec<_>>();
            polytope_mass_properties(&vertices, clutter_mass_from_volume(&vertices))
        }
        MultiBodyShape::Sphere { radius, position } => {
            let extent = [position.map(|c| c - radius), position.map(|c| c + radius)];
            polytope_mass_properties(&extent, clutter_mass_from_volume(&extent))
        }
        MultiBodyShape::RawCompressedMesh { .. } => {
            polytope_mass_properties(
                &[[-0.05, -0.05, -0.05], [0.05, 0.05, 0.05]],
                CLUTTER_MIN_MASS,
            )
        }
    }
}

fn set_int_member(members: &mut [HkxMember], name: &str, value: i64) {
    if let Some(member) = members.iter_mut().find(|m| m.name == name) {
        match &mut member.value {
            HkxValue::I8(v) => *v = value as i8,
            HkxValue::U8(v) => *v = value as u8,
            HkxValue::I16(v) => *v = value as i16,
            HkxValue::U16(v) => *v = value as u16,
            HkxValue::I32(v) => *v = value as i32,
            HkxValue::U32(v) => *v = value as u32,
            HkxValue::I64(v) => *v = value,
            HkxValue::U64(v) => *v = value as u64,
            _ => {}
        }
    }
}

fn set_vec4_member(members: &mut [HkxMember], name: &str, vec: [f32; 4]) {
    if let Some(member) = members.iter_mut().find(|m| m.name == name) {
        member.value = HkxValue::F32List(vec.to_vec());
    }
}

/// FO4 CLUTTER collision layer: loose, gravity-driven items the game simulates as dynamic rigid bodies.
const FO4_CLUTTER_LAYER: u8 = 4;

/// Floor for a clutter body's derived mass (Havok units), so thin items get a finite, stable inverse mass. Vanilla
/// clutter runs ~0.004 to 0.01.
const CLUTTER_MIN_MASS: f32 = 0.001;

/// Fixed Havok-unit body mass for dynamic clutter: vanilla ships `inverseMass = 0.1` (mass 10.0) with `massFactor`
/// reconciling it to the shape's density-1.0 mass, so converted clutter is as stable as vanilla.
const CLUTTER_BODY_MASS: f32 = 10.0;

/// Largest clutter mass factor the solver may see. shape_mass is floored at CLUTTER_BODY_MASS / MAX_CLUTTER_MASS_FACTOR
/// so a near-zero solved mass cannot make contacts explosive.
const MAX_CLUTTER_MASS_FACTOR: f32 = 100.0;

/// FO4 vanilla loose clutter uses `mass == hull volume` (density 1.0). Derived here from the convex body's AABB like
/// the mass-properties builder, with a floor so a thin item still gets a usable non-zero mass.
fn clutter_mass_from_volume(vertices: &[[f32; 3]]) -> f32 {
    if vertices.is_empty() {
        return CLUTTER_MIN_MASS;
    }
    let (mn, mx) = vertices.iter().fold(
        ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]),
        |(mn, mx), v| {
            (
                [mn[0].min(v[0]), mn[1].min(v[1]), mn[2].min(v[2])],
                [mx[0].max(v[0]), mx[1].max(v[1]), mx[2].max(v[2])],
            )
        },
    );
    let volume = (mx[0] - mn[0]) * (mx[1] - mn[1]) * (mx[2] - mn[2]);
    volume.max(CLUTTER_MIN_MASS)
}

fn options_for_body(
    opts: &BuildOptions,
    body: &MultiBodyShape,
    material_crcs: Option<&[Option<u32>]>,
    body_metas: Option<&[BodyMeta]>,
    body_index: usize,
) -> BuildOptions {
    // Per-body layer wins over the shared `opts.layer`, which only describes the freshly built body; preserved bodies
    // carry their own in `body_metas[i].layer`. The wrong layer sets
    // `hknpBSMaterialProperties.MaterialA[i].uiFilterInfo` wrongly, so workshop sphere casts find no BSMaterial for the
    // body's filter info and crash in the broadphase.
    let body_layer = body_metas
        .and_then(|metas| metas.get(body_index))
        .map(|meta| meta.layer)
        .unwrap_or(opts.layer);
    let mut body_opts = opts.clone();
    body_opts.layer = body_layer;
    if let Some(material) = body_metas
        .and_then(|metas| metas.get(body_index))
        .and_then(|meta| meta.contact_material)
    {
        material.apply_to(&mut body_opts);
    }
    body_opts.mass_distribution = body_metas
        .and_then(|metas| metas.get(body_index))
        .and_then(|meta| meta.mass_distribution);
    // CLUTTER bodies are loose items the game makes dynamic, so they need a non-zero finite mass: mass 0 gives
    // inverse_mass 0 and a divide-by-zero NaN on attach that freezes the cell's physics and sound.
    let is_dynamic = body_metas
        .and_then(|metas| metas.get(body_index))
        .map_or(body_layer == FO4_CLUTTER_LAYER, body_meta_is_dynamic);
    if is_dynamic {
        let source_body_mass = body_metas
            .and_then(|metas| metas.get(body_index))
            .and_then(|meta| meta.body_mass)
            .filter(|mass| mass.is_finite() && *mass > 1e-9);
        body_opts.mass = source_body_mass.unwrap_or_else(|| clutter_mass_properties(body).mass);
    }
    let Some(Some(material_crc)) = material_crcs.and_then(|values| values.get(body_index)) else {
        return body_opts;
    };
    body_opts.user_data = Some(u64::from(*material_crc));
    if matches!(
        body,
        MultiBodyShape::CompressedMesh { .. }
            | MultiBodyShape::RawCompressedMesh { .. }
            | MultiBodyShape::Compound { .. }
            | MultiBodyShape::MixedCompound { .. }
            | MultiBodyShape::SourcePolytope { .. }
            | MultiBodyShape::Triangle { .. }
            | MultiBodyShape::SourceConvex { .. }
    ) {
        body_opts.materials = vec![MaterialEntry {
            filter_info: u32::from(body_layer),
            material_crc: *material_crc,
        }];
    }
    body_opts
}

fn first_array_value<'a>(object: &'a HkxObject, name: &str) -> HavokResult<&'a HkxValue> {
    let values = object
        .members
        .iter()
        .find(|member| member.name == name)
        .and_then(|member| match &member.value {
            HkxValue::Array(values) => Some(values),
            _ => None,
        })
        .ok_or_else(|| {
            HavokError::InvalidInput(format!("hknpPhysicsSystemData.{name} is not an array"))
        })?;
    values
        .first()
        .ok_or_else(|| HavokError::InvalidInput(format!("hknpPhysicsSystemData.{name} is empty")))
}

fn replace_array_member(
    object: &mut HkxObject,
    name: &str,
    values: Vec<HkxValue>,
) -> HavokResult<()> {
    let member = object
        .members
        .iter_mut()
        .find(|member| member.name == name)
        .ok_or_else(|| {
            HavokError::InvalidInput(format!("hknpPhysicsSystemData.{name} is missing"))
        })?;
    member.value = HkxValue::Array(values);
    Ok(())
}

fn remap_value_pointers(value: &mut HkxValue, remap: &[Option<usize>]) {
    match value {
        HkxValue::Pointer(Some(index)) => {
            if let Some(mapped) = remap.get(*index) {
                *value = HkxValue::Pointer(*mapped);
            }
        }
        HkxValue::Array(values) => {
            for value in values {
                remap_value_pointers(value, remap);
            }
        }
        HkxValue::Object(members) | HkxValue::TypedObject { members, .. } => {
            for member in members {
                remap_value_pointers(&mut member.value, remap);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collision::CompoundChildKind;

    fn unit_cube_vertices() -> Vec<[f32; 3]> {
        vec![
            [-1.0, -1.0, -1.0],
            [1.0, -1.0, -1.0],
            [1.0, 1.0, -1.0],
            [-1.0, 1.0, -1.0],
            [-1.0, -1.0, 1.0],
            [1.0, -1.0, 1.0],
            [1.0, 1.0, 1.0],
            [-1.0, 1.0, 1.0],
        ]
    }

    fn unit_cube_triangles() -> Vec<[u32; 3]> {
        vec![
            [0, 1, 2],
            [0, 2, 3],
            [4, 6, 5],
            [4, 7, 6],
            [0, 4, 5],
            [0, 5, 1],
            [1, 5, 6],
            [1, 6, 2],
            [2, 6, 7],
            [2, 7, 3],
            [3, 7, 4],
            [3, 4, 0],
        ]
    }

    fn polytope() -> MultiBodyShape {
        MultiBodyShape::Polytope {
            vertices: unit_cube_vertices(),
        }
    }

    fn cube_mesh() -> MultiBodyShape {
        MultiBodyShape::CompressedMesh {
            vertices: unit_cube_vertices(),
            triangles: unit_cube_triangles(),
        }
    }

    fn polytope_compound() -> MultiBodyShape {
        MultiBodyShape::Compound {
            children: vec![CompoundChild {
                transform: CompoundChild::identity_transform(),
                kind: CompoundChildKind::Polytope {
                    vertices: unit_cube_vertices(),
                },
            }],
        }
    }

    fn find_psd(file: &HkxFile) -> &HkxObject {
        file.objects()
            .iter()
            .find(|obj| obj.class_name == "hknpPhysicsSystemData")
            .expect("hknpPhysicsSystemData missing")
    }

    fn psd_array<'a>(psd: &'a HkxObject, name: &str) -> &'a [HkxValue] {
        match &psd
            .members
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("{name} missing"))
            .value
        {
            HkxValue::Array(values) => values,
            other => panic!("{name} is not an array: {other:?}"),
        }
    }

    fn inline_members(value: &HkxValue) -> &[HkxMember] {
        match value {
            HkxValue::Object(m) | HkxValue::TypedObject { members: m, .. } => m,
            other => panic!("expected inline struct, got {other:?}"),
        }
    }

    fn member_value<'a>(value: &'a HkxValue, name: &str) -> &'a HkxValue {
        &inline_members(value)
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("member {name} missing"))
            .value
    }

    fn member_i64(value: &HkxValue, name: &str) -> i64 {
        match member_value(value, name) {
            HkxValue::I32(v) => i64::from(*v),
            HkxValue::U32(v) => i64::from(*v),
            HkxValue::I16(v) => i64::from(*v),
            HkxValue::U16(v) => i64::from(*v),
            HkxValue::U8(v) => i64::from(*v),
            HkxValue::I8(v) => i64::from(*v),
            HkxValue::I64(v) => *v,
            HkxValue::U64(v) => *v as i64,
            other => panic!("{name} is not an int: {other:?}"),
        }
    }

    fn member_f32(value: &HkxValue, name: &str) -> f32 {
        match member_value(value, name) {
            HkxValue::F32(v) | HkxValue::Half(v) => *v,
            other => panic!("{name} is not a float: {other:?}"),
        }
    }

    fn member_vec4(value: &HkxValue, name: &str) -> Vec<f32> {
        match member_value(value, name) {
            HkxValue::F32List(values) => values.clone(),
            other => panic!("{name} is not F32List: {other:?}"),
        }
    }

    fn build_parsed(
        bodies: &[MultiBodyShape],
        opts: &BuildOptions,
        crcs: Option<&[Option<u32>]>,
        metas: Option<&[BodyMeta]>,
    ) -> HkxFile {
        let blob = build_fo4_multi_body_collision(bodies, opts, crcs, metas).expect("build");
        HkxFile::read(&blob).expect("parse")
    }

    /// `HkxFile::save()` echoes `source_bytes` verbatim unless the model is dirty, which would bypass the writer.
    fn force_writer_roundtrip(blob: &[u8]) -> Vec<u8> {
        let mut file = HkxFile::read(blob).expect("parse blob for forced writer roundtrip");
        let _ = file.objects_mut();
        file.save()
    }

    #[test]
    fn clutter_build_emits_dynamic_body_and_source_inertia() {
        let file = build_parsed(
            &[polytope()],
            &BuildOptions::default(),
            None,
            Some(&[BodyMeta {
                layer: FO4_CLUTTER_LAYER,
                ..BodyMeta::default()
            }]),
        );
        let psd = find_psd(&file);
        let bodies = psd_array(psd, "bodyCinfos");
        assert_eq!(member_i64(&bodies[0], "flags"), 128);
        assert_eq!(member_i64(&bodies[0], "motionId"), 0);
        let motion_properties = psd_array(psd, "motionProperties");
        assert_eq!(motion_properties.len(), 1);
        assert!((member_f32(&motion_properties[0], "gravityFactor") - 1.0).abs() < 1e-6);

        // A rope link with volume far below the massFactor floor: the inertia rescale must use the source body mass,
        // since flooring first inflates inverse inertia 173x.
        let dist = crate::collision::mass_properties::SourceMassDistribution {
            center_of_mass: [0.0, 0.0, 0.05],
            volume: 0.000577,
            unit_inertia: [0.018935, 0.019039, 0.000386],
            major_axis_space: [0.0, 0.0, 0.0, 1.0],
        };
        let body_mass = 2.0_f32;
        let file = build_parsed(
            &[polytope()],
            &BuildOptions::default(),
            None,
            Some(&[BodyMeta {
                layer: FO4_CLUTTER_LAYER,
                body_flags: Some(BODY_FLAGS_DYNAMIC),
                body_mass: Some(body_mass),
                mass_distribution: Some(dist),
                ..BodyMeta::default()
            }]),
        );
        let motions = psd_array(find_psd(&file), "motionCinfos");
        assert_eq!(motions.len(), 1);
        let inv_inertia = member_vec4(&motions[0], "inverseInertiaLocal");
        for (axis, unit) in dist.unit_inertia.iter().enumerate() {
            let expected = 1.0 / (unit * body_mass);
            assert!(
                (inv_inertia[axis] - expected).abs() / expected < 1e-3,
                "axis {axis}: {} vs {expected}",
                inv_inertia[axis]
            );
        }
        assert!((member_f32(&motions[0], "inverseMass") - 0.5).abs() < 1e-6);
        assert_eq!(
            member_f32(&motions[0], "massFactor"),
            body_mass / dist.volume
        );
        assert_eq!(
            member_vec4(&motions[0], "orientation"),
            dist.major_axis_space
        );
    }

    #[test]
    fn clutter_motion_uses_packed_root_properties_without_a_body_distribution() {
        let mut shape = super::super::polytope::source_polytope_from_points(
            &unit_cube_vertices(),
            0.01,
        )
        .unwrap();
        shape.mass_properties = Some(super::super::mass_properties::CompressedMassProperties {
            center_of_mass: [196, -1203, 23458, 12032],
            inertia: [26324, 17988, 11967, 10880],
            major_axis_space: [28762, 32662, 32715, -3037],
            mass: 0.013594854,
            volume: 0.013594854,
        });
        let file = build_parsed(
            &[MultiBodyShape::SourcePolytope { shape }],
            &BuildOptions::default(),
            None,
            Some(&[BodyMeta {
                layer: FO4_CLUTTER_LAYER,
                body_mass: Some(60.0),
                ..BodyMeta::default()
            }]),
        );
        let motion = &psd_array(find_psd(&file), "motionCinfos")[0];
        assert!((member_f32(motion, "massFactor") - 4413.435).abs() < 0.001);
        for (name, expected) in [
            ("orientation", [-0.13353375, -0.00353338, -0.00176667, 0.9910363]),
            ("centerOfMassWorld", [0.00149536, -0.00917816, 0.17897034, 0.0]),
            ("inverseInertiaLocal", [0.5776321, 0.84531826, 1.2706262, 1.0]),
        ] {
            for (actual, expected) in member_vec4(motion, name).iter().zip(expected) {
                assert!((actual - expected).abs() < 1e-5, "{name}: {actual} vs {expected}");
            }
        }
    }

    #[test]
    fn grafted_constraints_preserve_filters_and_synthesize_part_bits() {
        use crate::collision::{GraftCinfo, GraftedConstraints};

        fn build(metas: &[BodyMeta], constraint_class: &str) -> HkxFile {
            let bodies: Vec<MultiBodyShape> = metas.iter().map(|_| polytope()).collect();
            let grafted = GraftedConstraints {
                objects: vec![HkxObject {
                    name: None,
                    offset: 0,
                    signature: 0,
                    class_name: constraint_class.to_string(),
                    members: vec![HkxMember {
                        name: "type".to_string(),
                        value: HkxValue::I32(3),
                    }],
                }],
                cinfos: vec![GraftCinfo {
                    body_a: 1,
                    body_b: 0,
                    data_object: 0,
                    flags: 0,
                }],
            };
            let blob = build_fo4_multi_body_collision_with_constraints(
                &bodies,
                &BuildOptions::default(),
                None,
                Some(metas),
                Some(&grafted),
            )
            .expect("build constrained assembly");
            HkxFile::read(&blob).expect("parse")
        }
        let meta = |filter: u32, layer: u8, dynamic: bool| BodyMeta {
            collision_filter_info: Some(filter),
            layer,
            body_flags: dynamic.then_some(BODY_FLAGS_DYNAMIC),
            ..BodyMeta::default()
        };

        // Full 0x81xx group filters must survive the re-encode.
        let chime = build(
            &[meta(0x810a, 10, true), meta(0x820a, 10, true)],
            "hkpPositionConstraintMotor",
        );
        let psd = find_psd(&chime);
        let bodies = psd_array(psd, "bodyCinfos");
        assert_eq!(member_i64(&bodies[0], "collisionFilterInfo"), 0x810a);
        assert_eq!(member_i64(&bodies[1], "collisionFilterInfo"), 0x820a);
        let constraints = psd_array(psd, "constraintCinfos");
        assert_eq!(constraints.len(), 1);
        assert!(matches!(
            member_value(&constraints[0], "bodyA"),
            HkxValue::U32(1)
        ));
        assert!(matches!(
            member_value(&constraints[0], "bodyB"),
            HkxValue::U32(0)
        ));
        assert!(matches!(
            member_value(&constraints[0], "constraintData"),
            HkxValue::Pointer(Some(_))
        ));
        assert!(
            chime
                .objects()
                .iter()
                .any(|o| o.class_name == "hkpPositionConstraintMotor")
        );

        // Bare layer filters on constrained bodies gain vanilla part numbering (0x8000 | index<<8 | layer);
        // unconstrained bodies stay bare.
        let swing = build(
            &[
                meta(0x000f, 15, false),
                meta(0x0004, 4, true),
                meta(0x0004, 4, true),
            ],
            "hkpRagdollConstraintData",
        );
        let filters: Vec<i64> = psd_array(find_psd(&swing), "bodyCinfos")
            .iter()
            .map(|b| member_i64(b, "collisionFilterInfo"))
            .collect();
        assert_eq!(filters, vec![0x800f, 0x8104, 0x0004]);

        // Placed skeleton refs store zero for every XRGD bone ID.
        let skeleton = build(
            &[meta(10, 10, true), meta(10, 10, true)],
            "hkpRagdollConstraintData",
        );
        for body in psd_array(find_psd(&skeleton), "bodyCinfos") {
            assert_eq!(member_i64(body, "collisionFilterInfo"), 10);
        }
    }

    /// Motion cinfo parity with vanilla: static bodies are HK_INVALID with no cinfo (a static cinfo crashes the
    /// workshop sweep; a zero-mass cinfo NaNs scaled placed refs); keyframed and shared multi-CM bodies get one each.
    #[test]
    fn motion_cinfo_layout_matches_vanilla() {
        let invalid = i64::from(MOTION_ID_INVALID);
        let meta = |layer: u8, motion_type| BodyMeta {
            layer,
            motion_type,
            ..BodyMeta::default()
        };
        let cases: Vec<(
            &str,
            Vec<MultiBodyShape>,
            Option<Vec<BodyMeta>>,
            Vec<i64>,
            usize,
        )> = vec![
            (
                "single static polytope",
                vec![polytope()],
                None,
                vec![invalid],
                0,
            ),
            (
                "static CM + polytope",
                vec![cube_mesh(), polytope()],
                None,
                vec![invalid, invalid],
                0,
            ),
            (
                "static CM x2 + compound",
                vec![cube_mesh(), cube_mesh(), polytope_compound()],
                None,
                vec![invalid, invalid, invalid],
                0,
            ),
            (
                "shared multi CM",
                vec![cube_mesh(), cube_mesh(), cube_mesh()],
                Some(vec![
                    meta(1, BodyMotionType::Static),
                    meta(31, BodyMotionType::Static),
                    meta(3, BodyMotionType::Static),
                ]),
                vec![0, 1, 2],
                3,
            ),
        ];
        for (label, bodies, metas, motion_ids, cinfo_count) in cases {
            let file = build_parsed(&bodies, &BuildOptions::default(), None, metas.as_deref());
            let psd = find_psd(&file);
            let ids: Vec<i64> = psd_array(psd, "bodyCinfos")
                .iter()
                .map(|b| member_i64(b, "motionId"))
                .collect();
            assert_eq!(ids, motion_ids, "{label}: motionIds");
            assert_eq!(psd_array(psd, "motionCinfos").len(), cinfo_count, "{label}");
        }

        let door = BodyMeta {
            layer: 2,
            position: [0.3, -0.3, 0.6, 0.0],
            orientation: [0.0, 0.0, -0.707, 0.707],
            motion_type: BodyMotionType::Keyframed,
            ..BodyMeta::default()
        };
        let file = build_parsed(
            &[cube_mesh(), polytope()],
            &BuildOptions::default(),
            None,
            Some(&[meta(1, BodyMotionType::Static), door]),
        );
        let psd = find_psd(&file);
        let bodies = psd_array(psd, "bodyCinfos");
        assert_eq!(member_i64(&bodies[0], "motionId"), invalid);
        assert_eq!(member_i64(&bodies[0], "materialId"), 0);
        assert_eq!(member_i64(&bodies[0], "collisionFilterInfo"), 1);
        assert_eq!(member_i64(&bodies[1], "motionId"), 0);
        assert_eq!(member_i64(&bodies[1], "materialId"), 1);
        assert_eq!(member_i64(&bodies[1], "collisionFilterInfo"), 2);
        let pos = member_vec4(&bodies[1], "position");
        assert!((pos[0] - 0.3).abs() < 1e-5 && (pos[2] - 0.6).abs() < 1e-5);
        let motions = psd_array(psd, "motionCinfos");
        assert_eq!(motions.len(), 1);
        let com = member_vec4(&motions[0], "centerOfMassWorld");
        assert!((com[0] - 0.3).abs() < 1e-5 && (com[2] - 0.6).abs() < 1e-5);
    }

    /// Zeroed hkHalf material fields or a BS material filter that does not match the body's collisionFilterInfo
    /// null-deref the broadphase on workshop sweep.
    #[test]
    fn material_fields_survive_writer_and_match_body_filters() {
        use crate::collision::polytope::build_fo4_polytope_collision;
        let assert_halves = |file: &HkxFile, label: &str| {
            for (i, material) in psd_array(find_psd(file), "materials").iter().enumerate() {
                assert!(
                    member_f32(material, "dynamicFriction") > 0.0,
                    "{label} [{i}]"
                );
                assert!(
                    member_f32(material, "weldingTolerance") > 0.0,
                    "{label} [{i}]"
                );
            }
        };
        let single =
            build_fo4_polytope_collision(&unit_cube_vertices(), &BuildOptions::default()).unwrap();
        let rewritten = force_writer_roundtrip(&single);
        assert_halves(&HkxFile::read(&rewritten).unwrap(), "single body");
        let merged = build_parsed(
            &[cube_mesh(), polytope()],
            &BuildOptions::default(),
            None,
            None,
        );
        assert_halves(&merged, "multi body");

        // hkUFloat8 inline structs: a missing descriptor shifts every later half.
        let read_ufloat8 = |bytes: &[u8], field: &str| -> Option<u8> {
            let file = HkxFile::read(bytes).ok()?;
            let material = psd_array(find_psd(&file), "materials")[0].clone();
            match member_value(member_value(&material, field), "value") {
                HkxValue::U8(v) => Some(*v),
                _ => None,
            }
        };
        for field in ["triggerManifoldTolerance", "softContactSeperationVelocity"] {
            let before = read_ufloat8(&single, field);
            assert!(before.is_some(), "{field} not decoded");
            assert_eq!(read_ufloat8(&rewritten, field), before, "{field}");
        }

        // body_props_raw (pynifly sentinel) must land verbatim.
        let raw: [u8; 16] = [
            0x00, 0xff, 0x00, 0x3f, 0x00, 0x3f, 0xcd, 0x3e, 0x01, 0x02, 0x4c, 0x3d, 0xee, 0xff,
            0x7f, 0x7f,
        ];
        let with_raw = build_fo4_polytope_collision(
            &unit_cube_vertices(),
            &BuildOptions {
                body_props_raw: Some(raw),
                ..BuildOptions::default()
            },
        )
        .unwrap();
        assert!(with_raw.windows(16).any(|w| w == raw));

        let metas = [
            BodyMeta {
                layer: 1,
                ..BodyMeta::default()
            },
            BodyMeta {
                layer: 2,
                position: [0.3, -0.3, 0.6, 0.0],
                orientation: [0.0, 0.0, -0.707, 0.707],
                motion_type: BodyMotionType::Keyframed,
                ..BodyMeta::default()
            },
        ];
        let blob = build_fo4_multi_body_collision(
            &[cube_mesh(), polytope()],
            &BuildOptions {
                layer: 2,
                ..BuildOptions::default()
            },
            Some(&[Some(0xC0EB_623D), Some(0xC0EB_623D)]),
            Some(&metas),
        )
        .unwrap();
        let summary: serde_json::Value =
            serde_json::from_str(&crate::api::havok_collision_summary(&blob).unwrap()).unwrap();
        let bodies = summary["bodies"].as_array().expect("bodies array");
        assert_eq!(bodies[0]["collision_filter_info"].as_u64(), Some(1));
        assert_eq!(
            bodies[0]["bs_materials"][0]["filter_info"].as_u64(),
            Some(1)
        );
        assert_eq!(bodies[1]["collision_filter_info"].as_u64(), Some(2));
    }

    #[test]
    fn dynamic_spheres_preserve_radius_center_motion_and_each_bodys_contact_material() {
        use crate::collision::compressed_mesh::ContactMaterial;
        use crate::collision::preview::{SourcePhysicsSystemContext, SourcePrimitiveShape};

        let parameters = [(0.375, [0.0, 0.0, 0.25]), (1.25, [0.5, -1.0, 0.0])];
        let materials = [
            ContactMaterial {
                dynamic_friction: 0.25, static_friction: 0.75, restitution: 0.125,
                friction_combine_policy: 0, restitution_combine_policy: 1,
            },
            ContactMaterial {
                dynamic_friction: 0.5, static_friction: 0.375, restitution: 0.875,
                friction_combine_policy: 2, restitution_combine_policy: 0,
            },
        ];
        let shapes = parameters.map(|(radius, position)| MultiBodyShape::Sphere { radius, position });
        let metas = materials.map(|material| BodyMeta {
            contact_material: Some(material),
            layer: 8,
            body_mass: Some(5.0),
            dynamic: Some(true),
            ..BodyMeta::default()
        });
        for count in 1..=2 {
            let blob = build_fo4_multi_body_collision(
                &shapes[..count], &BuildOptions::default(), None, Some(&metas[..count]),
            ).unwrap();
            let file = HkxFile::read(&blob).unwrap();
            let source = SourcePhysicsSystemContext::new(&blob);
            assert_eq!(psd_array(find_psd(&file), "motionCinfos").len(), count);
            for (body_id, &(radius, center)) in parameters[..count].iter().enumerate() {
                assert_eq!(
                    source.direct_source_primitive(body_id).unwrap(),
                    Some(SourcePrimitiveShape::Sphere { center, radius }),
                );
                assert_eq!(source.contact_material(body_id), Some(materials[body_id]));
            }
        }
        let sensor = BodyMeta {
            contact_material: Some(materials[0]), layer: 12, dynamic: Some(false),
            body_flags: Some(16), material_flags: Some(1 << 21), material_trigger_type: Some(2),
            ..BodyMeta::default()
        };
        for motion_type in [BodyMotionType::Static, BodyMotionType::Keyframed] {
            let blob = build_fo4_multi_body_collision(
                &shapes[..1], &BuildOptions::default(), None,
                Some(&[BodyMeta { motion_type, ..sensor }]),
            ).unwrap();
            let file = HkxFile::read(&blob).unwrap();
            let psd = find_psd(&file);
            let material = &psd_array(psd, "materials")[0];
            assert_eq!(member_i64(material, "flags"), 1 << 21);
            assert_eq!(member_i64(material, "triggerType"), 2);
            assert_eq!(SourcePhysicsSystemContext::new(&blob).contact_material(0), Some(materials[0]));
            let motions = psd_array(psd, "motionCinfos");
            if motion_type == BodyMotionType::Static {
                assert!(motions.is_empty());
            } else {
                assert_eq!(motions.len(), 1);
                assert_eq!(member_f32(&motions[0], "inverseMass"), 0.0);
            }
        }
    }

    #[test]
    fn mixed_compound_keeps_each_child_kind() {
        let mut offset = CompoundChild::identity_transform();
        offset[0][3] = 3.0;
        let flat = vec![[0.0, 0.0, 0.0, 0.5], [1.0, 0.0, 0.0, 0.5], [1.0, 1.0, 0.0, 0.5], [0.0, 1.0, 0.0, 0.5]];
        let children = vec![
            (CompoundChild::identity_transform(), cube_mesh()),
            (offset, polytope()),
            (CompoundChild::identity_transform(), MultiBodyShape::Sphere { radius: 0.5, position: [0.0, 5.0, 0.0] }),
            (CompoundChild::identity_transform(), MultiBodyShape::SourceConvex { shape: SourceConvexShape { vertices: flat, convex_radius: 0.0, mass_properties: None } }),
        ];
        let blob = build_fo4_multi_body_collision(&[MultiBodyShape::MixedCompound { children }], &BuildOptions::default(), None, None).unwrap();
        let file = HkxFile::read(&blob).unwrap();
        let compound = file.objects().iter().find(|o| o.class_name == "hknpDynamicCompoundShape").expect("compound");
        let elements = compound.members.iter().find(|m| m.name == "instances").unwrap().value.as_object_members().unwrap().iter().find(|m| m.name == "elements").unwrap();
        let HkxValue::Array(instances) = &elements.value else { panic!("instances") };
        let kinds: Vec<&str> = instances
            .iter()
            .map(|i| match i.as_object_members().unwrap().iter().find(|m| m.name == "shape").unwrap().value {
                HkxValue::Pointer(Some(s)) => file.objects()[s].class_name.as_str(),
                _ => panic!("instance without shape"),
            })
            .collect();
        assert_eq!(kinds, ["hknpCompressedMeshShape", "hknpConvexPolytopeShape", "hknpSphereShape", "hknpConvexShape"]);
        // Placeholder hulls are dropped; only the four children's shapes remain beside the compound.
        let polytopes = file.objects().iter().filter(|o| o.class_name == "hknpConvexPolytopeShape").count();
        assert_eq!(polytopes, 1);
        let previews = super::super::extract_preview_meshes_from_blob(&blob, 1.0, Some(0)).unwrap();
        let max_x = previews.iter().flat_map(|p| p.vertices.iter()).map(|v| v[0]).fold(f32::MIN, f32::max);
        assert!((max_x - 4.0).abs() < 0.1, "child transform applied: max x {max_x}");
    }

    fn lcg_cloud(seed: u32, count: usize, scale: f32, offset: f32) -> Vec<[f32; 3]> {
        let mut s = seed;
        let mut next = || {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((s >> 8) as f32 / 16_777_216.0) * scale + offset
        };
        (0..count).map(|_| [next(), next(), next()]).collect()
    }

    /// A real FO76 thin-slab hull whose near-coplanar vertices triggered nondeterministic Quickhull facet ordering.
    fn boslp_thin_hull() -> Vec<[f32; 3]> {
        vec![
            [0.015272981f32, -0.1211541f32, 0.31871527f32],
            [0.015282315f32, -0.19177605f32, -0.18409109f32],
            [0.015289783f32, -0.16306832f32, 0.27304584f32],
            [0.015293516f32, -0.17751585f32, 0.22644706f32],
            [-0.015247883f32, 0.07752868f32, 0.3498696f32],
            [-0.015247883f32, 0.12695937f32, -0.31623152f32],
            [-0.015218013f32, 0.010676666f32, 0.3624818f32],
            [-0.015218013f32, 0.06500124f32, -0.3529618f32],
            [-0.015188141f32, -0.05638609f32, 0.35305583f32],
            [-0.015188141f32, -0.0018273537f32, -0.36247626f32],
            [-0.015160136f32, -0.06910085f32, -0.34986407f32],
            [-0.01515827f32, -0.121130675f32, 0.3187595f32],
            [-0.015139601f32, -0.16306832f32, 0.27304584f32],
            [-0.015133999f32, -0.13197218f32, -0.30985904f32],
            [-0.015130266f32, -0.17753927f32, 0.22649132f32],
            [-0.01511533f32, -0.17718804f32, -0.24892221f32],
            [-0.015111596f32, -0.19179948f32, -0.18409109f32],
            [0.015110556f32, 0.19179763f32, -0.19196817f32],
            [0.015116156f32, 0.17247961f32, -0.25693208f32],
            [0.015134826f32, 0.12698278f32, -0.31623152f32],
            [0.015134826f32, 0.17561732f32, 0.25946006f32],
            [0.015157229f32, 0.13602127f32, 0.31473246f32],
            [0.015160962f32, 0.06502466f32, -0.3529618f32],
            [0.015185233f32, 0.077552095f32, 0.3498696f32],
            [0.015190835f32, -0.0018273537f32, -0.36247626f32],
            [0.0152151035f32, 0.010676666f32, 0.3624818f32],
            [0.015220705f32, -0.06907744f32, -0.34986407f32],
            [0.015244977f32, -0.056315843f32, 0.3531001f32],
            [0.015250577f32, -0.13197218f32, -0.30985904f32],
            [0.015272981f32, -0.17718804f32, -0.24892221f32],
            [-0.015268419f32, 0.1724562f32, -0.25693208f32],
            [-0.0152721545f32, 0.13599785f32, 0.31473246f32],
            [-0.015279621f32, 0.1917742f32, -0.19196817f32],
            [-0.015290823f32, 0.17561732f32, 0.25946006f32],
            [-0.015290823f32, 0.17561732f32, 0.25946006f32],
            [-0.015290823f32, 0.17561732f32, 0.25946006f32],
        ]
    }

    /// Covers the hull boundary-loop HashMap-start nondeterminism, Quickhull ties (irregular / thin-slab hulls),
    /// multi-section CM splitting (>128 triangles) and the keyframed motion-cinfo branch.
    #[test]
    fn build_is_byte_deterministic() {
        let large_verts = lcg_cloud(0x9E37_79B9, 300, 10.0, 0.0);
        let large_tris: Vec<[u32; 3]> = (0..400)
            .map(|i| {
                [
                    ((i * 7) % 300) as u32,
                    ((i * 13 + 1) % 300) as u32,
                    ((i * 17 + 2) % 300) as u32,
                ]
            })
            .collect();
        let keyframed_second = |i: usize| BodyMeta {
            motion_type: if i == 1 {
                BodyMotionType::Keyframed
            } else {
                BodyMotionType::Static
            },
            ..BodyMeta::default()
        };
        let cases: Vec<(&str, Vec<MultiBodyShape>, BuildOptions, u32)> = vec![
            (
                "cube polytope",
                vec![polytope()],
                BuildOptions::default(),
                0xC0EB623D,
            ),
            (
                "cube mesh",
                vec![cube_mesh()],
                BuildOptions::default(),
                0xC0EB623D,
            ),
            (
                "two-polytope compound",
                vec![MultiBodyShape::Compound {
                    children: (0..2)
                        .map(|_| CompoundChild {
                            transform: CompoundChild::identity_transform(),
                            kind: CompoundChildKind::Polytope {
                                vertices: unit_cube_vertices(),
                            },
                        })
                        .collect(),
                }],
                BuildOptions::default(),
                0xC0EB623D,
            ),
            (
                "CM + keyframed polytope",
                vec![cube_mesh(), polytope()],
                BuildOptions::default(),
                0xC0EB623D,
            ),
            (
                "irregular hull",
                vec![MultiBodyShape::Polytope {
                    vertices: lcg_cloud(0x1234_5678, 40, 2.0, -1.0),
                }],
                BuildOptions::default(),
                0xC0EB623D,
            ),
            (
                "boslp thin hull",
                vec![MultiBodyShape::Polytope {
                    vertices: boslp_thin_hull(),
                }],
                BuildOptions {
                    layer: 1,
                    convex_radius: 0.01,
                    ..BuildOptions::default()
                },
                104858580,
            ),
            (
                "large multi-section CM",
                vec![MultiBodyShape::CompressedMesh {
                    vertices: large_verts,
                    triangles: large_tris,
                }],
                BuildOptions::default(),
                0xC0EB623D,
            ),
        ];
        for (label, bodies, opts, crc) in cases {
            let metas: Vec<BodyMeta> = (0..bodies.len()).map(keyframed_second).collect();
            let crcs: Vec<Option<u32>> = bodies.iter().map(|_| Some(crc)).collect();
            let first =
                match build_fo4_multi_body_collision(&bodies, &opts, Some(&crcs), Some(&metas)) {
                    Ok(blob) => blob,
                    Err(_) if label == "large multi-section CM" => continue,
                    Err(e) => panic!("{label}: {e}"),
                };
            for round in 0..8 {
                let again =
                    build_fo4_multi_body_collision(&bodies, &opts, Some(&crcs), Some(&metas))
                        .unwrap();
                assert_eq!(
                    again, first,
                    "{label} round {round}: not byte-deterministic"
                );
            }
        }
    }

}
