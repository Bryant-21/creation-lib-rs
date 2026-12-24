//! Starfield creature ragdolls: a [`CreatureRagdollIr`] written into the `bhkRagdollSystem` TAG0 of a vanilla
//! Starfield `skeleton_ref.nif`. The template's arrays are resized to the IR's counts and its items cloned per
//! element and filled by field name, in metres. Vanilla bodies sit at the origin and follow their bone, so shapes,
//! mass centres and constraint frames are in their animation bone's space. [`read_starfield_ragdoll`] is the inverse.

use std::collections::HashMap;
use std::f32::consts::FRAC_PI_2;
use std::ops::Range;

use havok_native::convert::creature_ragdoll::{
    BoneMappingIr, ConstraintIr, ConstraintKindIr, ConvexHullIr, CreatureRagdollIr, LimitedHingeIr, MassPropertiesIr, QsTransformIr,
    RagdollLimitsIr, RagdollShapeIr, RigBoneIr, RigSkeletonIr, RigidBodyIr, ir_in_havok_units, validate_creature_ragdoll_ir,
};
use havok_native::hkx::tag0_rewrite::{Tag0, Tag0Item};
use havok_native::hkx::types::HkxValue;
use havok_native::hkx::{HkxFile, HkxMember, HkxObject};

use crate::model::{NifFile, NifValue};

#[derive(Debug, Clone)]
pub struct StarfieldRagdoll {
    pub binary_data: Vec<u8>,
    /// The animation bone each body follows (Body ID = index): its `bhkNPCollisionObject` node.
    pub body_bones: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RagdollSummary {
    pub bodies: usize,
    /// (bodyA, bodyB) per constraint.
    pub constraints: Vec<(usize, usize)>,
    pub bone_to_body: Vec<i32>,
}

type Res<T> = Result<T, String>;

pub fn ragdoll_blob(nif: &NifFile) -> Option<Vec<u8>> {
    let block = nif.blocks.iter().find(|b| b.type_name == "bhkRagdollSystem")?;
    crate::cloth::byte_array_to_bytes(block.fields.get("Binary Data")?).ok()
}

/// `(Body ID, node name)` of every `bhkNPCollisionObject` that points at the ragdoll system.
pub fn ragdoll_body_nodes(nif: &NifFile) -> Vec<(usize, String)> {
    let Some(system) = nif.blocks.iter().position(|b| b.type_name == "bhkRagdollSystem") else { return Vec::new() };
    nif.blocks
        .iter()
        .filter(|b| b.type_name == "bhkNPCollisionObject" && matches!(b.fields.get("Data"), Some(NifValue::Ref(d)) if *d as usize == system))
        .filter_map(|b| {
            let id = match b.fields.get("Body ID")? {
                NifValue::UInt(id) => *id as usize,
                NifValue::Int(id) => usize::try_from(*id).ok()?,
                _ => return None,
            };
            let Some(NifValue::Ref(target)) = b.fields.get("Target") else { return None };
            match nif.blocks.get(usize::try_from(*target).ok()?)?.fields.get("Name") {
                Some(NifValue::String(name)) => Some((id, name.clone())),
                _ => None,
            }
        })
        .collect()
}

fn u32_at(data: &[u8], at: usize) -> usize {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize
}

fn put(data: &mut [u8], at: usize, bytes: &[u8]) {
    data[at..at + bytes.len()].copy_from_slice(bytes);
}

fn put_f32s(data: &mut [u8], at: usize, values: &[f32]) {
    for (i, v) in values.iter().enumerate() {
        put(data, at + 4 * i, &v.to_le_bytes());
    }
}

/// (offset, type) of a dotted field path inside `type_id`, searching parents at each step.
fn field(tag: &Tag0, type_id: usize, path: &str) -> Res<(usize, usize)> {
    let (mut at, mut ty) = (0, type_id);
    for name in path.split('.') {
        let mut t = ty;
        let found = loop {
            let Some(def) = tag.registry.types.get(t) else { break None };
            if let Some(f) = def.fields.iter().find(|f| f.name == name) {
                break Some((f.offset, f.type_id));
            }
            if def.parent_id == 0 || def.parent_id == t {
                break None;
            }
            t = def.parent_id;
        };
        let (offset, next) = found.ok_or_else(|| format!("{} has no field {name} (in {path})", tag.type_name(ty)))?;
        at += offset;
        ty = next;
    }
    Ok((at, ty))
}

fn at(tag: &Tag0, type_id: usize, path: &str) -> Res<usize> {
    field(tag, type_id, path).map(|(at, _)| at)
}

struct Snapshot {
    items: Vec<Tag0Item>,
    /// Old item -> (PTCH group, offset) of its pointer sites.
    sites: HashMap<usize, Vec<(usize, usize)>>,
    dropped: Vec<bool>,
    remap: Vec<Option<usize>>,
}

impl Snapshot {
    /// A deep copy of old item `old` appended to `tag`: dropped items it points at are copied too,
    /// kept ones re-pointed.
    fn clone_item(&self, tag: &mut Tag0, old: usize) -> Res<usize> {
        let mut item = self.items[old].clone();
        item.lead.clear();
        let new = tag.items.len();
        tag.items.push(item);
        self.copy_sites(tag, old, 0..self.items[old].data.len(), new, 0, false)?;
        Ok(new)
    }

    /// Copies the sites of old item `old` inside `range` to `dst` at `dst_at`. With `leave_dropped`,
    /// sites at dropped items are nulled and returned as (group, offset) for the caller to fill.
    fn copy_sites(&self, tag: &mut Tag0, old: usize, range: Range<usize>, dst: usize, dst_at: usize, leave_dropped: bool) -> Res<Vec<(usize, usize)>> {
        let mut left = Vec::new();
        for &(group, site) in self.sites.get(&old).into_iter().flatten().filter(|(_, site)| range.contains(site)) {
            let to = dst_at + site - range.start;
            let target = u32_at(&self.items[old].data, site);
            let new_target = match (self.dropped[target], leave_dropped) {
                (true, true) => {
                    left.push((group, to));
                    put(&mut tag.items[dst].data, to, &0u32.to_le_bytes());
                    continue;
                }
                (true, false) => self.clone_item(tag, target)?,
                (false, _) => self.remap[target].ok_or_else(|| format!("item {target} was not kept"))?,
            };
            put(&mut tag.items[dst].data, to, &(new_target as u32).to_le_bytes());
            tag.patches[group].sites.push((dst, to));
        }
        Ok(left)
    }

    /// Array item `dst` rebuilt from old (item, element) pairs; per element, the sites left for the caller.
    fn rebuild_array(&self, tag: &mut Tag0, dst: usize, sources: &[(usize, usize)]) -> Res<Vec<Vec<(usize, usize)>>> {
        let size = tag.type_size(tag.items[dst].type_id);
        for group in &mut tag.patches {
            group.sites.retain(|(item, _)| *item != dst);
        }
        tag.items[dst].data = vec![0; size * sources.len()];
        tag.items[dst].count = sources.len();
        sources
            .iter()
            .enumerate()
            .map(|(k, &(old, index))| {
                let range = index * size..(index + 1) * size;
                let bytes = self.items[old].data.get(range.clone()).ok_or_else(|| format!("template element {index} out of range"))?.to_vec();
                put(&mut tag.items[dst].data, k * size, &bytes);
                self.copy_sites(tag, old, range, dst, k * size, true)
            })
            .collect()
    }
}

fn point(tag: &mut Tag0, group: usize, item: usize, offset: usize, target: usize) {
    put(&mut tag.items[item].data, offset, &(target as u32).to_le_bytes());
    tag.patches[group].sites.push((item, offset));
}

fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let [x1, y1, z1, w1] = a;
    let [x2, y2, z2, w2] = b;
    [
        w1 * x2 + x1 * w2 + y1 * z2 - z1 * y2,
        w1 * y2 - x1 * z2 + y1 * w2 + z1 * x2,
        w1 * z2 + x1 * y2 - y1 * x2 + z1 * w2,
        w1 * w2 - x1 * x2 - y1 * y2 - z1 * z2,
    ]
}

fn rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let p = quat_mul(quat_mul(q, [v[0], v[1], v[2], 0.0]), [-q[0], -q[1], -q[2], q[3]]);
    [p[0], p[1], p[2]]
}

fn compose(a: &QsTransformIr, b: &QsTransformIr) -> QsTransformIr {
    let t = rotate(a.rotation, b.translation);
    QsTransformIr {
        translation: [a.translation[0] + t[0], a.translation[1] + t[1], a.translation[2] + t[2]],
        rotation: quat_mul(a.rotation, b.rotation),
        scale: [1.0; 3],
    }
}

fn inverse(a: &QsTransformIr) -> QsTransformIr {
    let q = [-a.rotation[0], -a.rotation[1], -a.rotation[2], a.rotation[3]];
    let t = rotate(q, a.translation);
    QsTransformIr { translation: [-t[0], -t[1], -t[2]], rotation: q, scale: [1.0; 3] }
}

fn apply(a: &QsTransformIr, p: [f32; 3]) -> [f32; 3] {
    let r = rotate(a.rotation, p);
    [r[0] + a.translation[0], r[1] + a.translation[1], r[2] + a.translation[2]]
}

/// Rotation columns then translation (hkTransform), w lanes untouched.
fn put_transform(data: &mut [u8], base: usize, t: &QsTransformIr) {
    let [x, y, z, w] = t.rotation;
    let columns = [
        [1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y + w * z), 2.0 * (x * z - w * y)],
        [2.0 * (x * y - w * z), 1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z + w * x)],
        [2.0 * (x * z + w * y), 2.0 * (y * z - w * x), 1.0 - 2.0 * (x * x + y * y)],
    ];
    for (i, column) in columns.iter().enumerate() {
        put_f32s(data, base + 16 * i, column);
    }
    put_f32s(data, base + 48, &t.translation);
}

fn bounds(shape: &RagdollShapeIr, out: &mut ([f32; 3], [f32; 3])) {
    let mut add = |p: [f32; 3], r: f32| {
        for i in 0..3 {
            out.0[i] = out.0[i].min(p[i] - r);
            out.1[i] = out.1[i].max(p[i] + r);
        }
    };
    match shape {
        RagdollShapeIr::Capsule { vertex_a, vertex_b, radius } => {
            add(*vertex_a, *radius);
            add(*vertex_b, *radius);
        }
        RagdollShapeIr::Sphere { center, radius } => add(*center, *radius),
        RagdollShapeIr::ConvexHull(hull) => hull.vertices.iter().for_each(|v| add(*v, hull.convex_radius)),
        RagdollShapeIr::Box { half_extents, convex_radius } => {
            add(half_extents.map(|h| -h), *convex_radius);
            add(*half_extents, *convex_radius);
        }
        RagdollShapeIr::Compound { children } => children.iter().for_each(|c| bounds(c, out)),
    }
}

/// shortcut: hulls, boxes and compounds become the capsule along their longest box axis; a Starfield
/// polytope/compound template would keep them exact.
fn sf_shape(shape: &RagdollShapeIr, t: &QsTransformIr) -> (Vec<[f32; 3]>, f32, bool) {
    match shape {
        RagdollShapeIr::Capsule { vertex_a, vertex_b, radius } => (vec![apply(t, *vertex_a), apply(t, *vertex_b)], *radius, false),
        RagdollShapeIr::Sphere { center, radius } => (vec![apply(t, *center)], *radius, false),
        other => {
            let mut b = ([f32::MAX; 3], [f32::MIN; 3]);
            bounds(other, &mut b);
            let half = [0, 1, 2].map(|i| (b.1[i] - b.0[i]) / 2.0);
            let center = [0, 1, 2].map(|i| (b.1[i] + b.0[i]) / 2.0);
            let long = (0..3).max_by(|i, j| half[*i].total_cmp(&half[*j])).unwrap();
            let radius = (0..3).filter(|i| *i != long).map(|i| half[i]).fold(0.0, f32::max);
            let reach = (half[long] - radius).max(0.0);
            let end = |sign: f32| {
                let mut p = center;
                p[long] += sign * reach;
                apply(t, p)
            };
            (vec![end(1.0), end(-1.0)], radius, true)
        }
    }
}

/// A cone-limit atom's `minAngle`/`maxAngle` (`which` = "Min"/"Max") with its cached 1/cos and tan.
fn limit_cache(data: &mut [u8], tag: &Tag0, ty: usize, atom: &str, which: &str, angle: f32) -> Res<()> {
    let path = |f: String| at(tag, ty, &format!("atoms.{atom}.{f}"));
    put_f32s(data, path(format!("{}Angle", which.to_lowercase()))?, &[angle]);
    put_f32s(data, path(format!("invCos{which}Angle"))?, &[angle.cos().recip()]);
    put_f32s(data, path(format!("tan{which}Angle"))?, &[angle.tan()]);
    Ok(())
}

/// `template` is a vanilla Starfield `skeleton_ref.nif` ragdoll blob (one capsule body, ragdoll
/// constraint and mass distribution at least); `ir` is in game units.
pub fn write_starfield_ragdoll(template: &[u8], ir: &CreatureRagdollIr) -> Res<StarfieldRagdoll> {
    validate_creature_ragdoll_ir(ir).map_err(|e| e.to_string())?;
    let ir = ir_in_havok_units(ir);
    let mut tag = Tag0::parse(template).map_err(|e| format!("template: {e}"))?;
    let typed = |tag: &Tag0, name: &str| tag.items.iter().position(|i| tag.type_name(i.type_id) == name);
    let root = typed(&tag, "hknpRagdollData").ok_or("template has no hknpRagdollData")?;
    let pointer =|tag: &Tag0, item: usize, path: &str| -> Res<usize> {
        let ty = tag.items[item].type_id;
        Ok(u32_at(&tag.items[item].data, at(tag, ty, path)?))
    };
    let [bodies, cinfos, materials, motions, bone_map, skeleton] =
        ["bodyCinfos", "constraintCinfos", "materials", "motionProperties", "boneToBodyMap", "skeleton"].map(|f| pointer(&tag, root, f));
    let (bodies, cinfos, materials, motions, bone_map, skeleton) = (bodies?, cinfos?, materials?, motions?, bone_map?, skeleton?);
    let [parents, bones, poses] = ["parentIndices", "bones", "referencePose"].map(|f| pointer(&tag, skeleton, f));
    let (parents, bones, poses) = (parents?, bones?, poses?);

    let mut sites: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
    for (group, g) in tag.patches.iter().enumerate() {
        for &(item, offset) in &g.sites {
            sites.entry(item).or_default().push((group, offset));
        }
    }
    let target = |item: usize, offset: usize| u32_at(&tag.items[item].data, offset);
    let mut dropped = vec![false; tag.items.len()];
    let mut pending: Vec<usize> = [bodies, cinfos].iter().flat_map(|i| sites.get(i).into_iter().flatten().map(|(_, o)| target(*i, *o))).collect();
    while let Some(item) = pending.pop() {
        if item == 0 || std::mem::replace(&mut dropped[item], true) {
            continue;
        }
        for &(group, offset) in sites.get(&item).into_iter().flatten() {
            if tag.type_name(tag.patches[group].type_id as usize) == "hkRelArray" {
                pending.push(target(item, offset));
            }
        }
    }
    let body_ty = tag.items[bodies].type_id;
    let body_size = tag.type_size(body_ty);
    let template_bodies = tag.items[bodies].count;
    let body_field = |tag: &Tag0, index: usize, path: &str| -> Res<usize> { Ok(at(tag, body_ty, path)? + index * body_size) };
    let u16_of = |tag: &Tag0, index: usize, path: &str| -> Res<usize> {
        let o = body_field(tag, index, path)?;
        Ok(usize::from(u16::from_le_bytes(tag.items[bodies].data[o..o + 2].try_into().unwrap())))
    };
    // shortcut: the root body copies template body 0's filter/material/motion, every other body template body 1's.
    let proto_body = |root: bool| if root || template_bodies < 2 { 0 } else { 1 };
    let mass_proto = target(bodies, body_field(&tag, proto_body(false), "massDistribution")?);
    let (capsule, sphere) = (typed(&tag, "hknpCapsuleShape").ok_or("template has no hknpCapsuleShape")?, typed(&tag, "hknpSphereShape"));
    let (ragdoll_proto, hinge_proto) = (typed(&tag, "hkpRagdollConstraintData").ok_or("template has no hkpRagdollConstraintData")?, typed(&tag, "hkpLimitedHingeConstraintData"));
    if mass_proto == 0 {
        return Err("template body has no massDistribution".into());
    }
    let mut proto_ids = Vec::new();
    for e in [proto_body(true), proto_body(false)] {
        proto_ids.push((u16_of(&tag, e, "materialId")?, u16_of(&tag, e, "motionPropertiesId")?));
    }
    let snapshot_items = tag.items.clone();
    for group in &mut tag.patches {
        group.sites.retain(|(item, _)| *item != bodies && *item != cinfos);
    }
    let remap = tag.remove_items(&dropped).map_err(|e| e.to_string())?;
    let snap = Snapshot { items: snapshot_items, sites, dropped, remap };
    let new = |old: usize| snap.remap[old].unwrap();
    let (bodies_old, cinfos_old, materials_old, motions_old, bones_old, poses_old) = (bodies, cinfos, materials, motions, bones, poses);
    let [bodies, cinfos, materials, motions, bone_map, parents, bones, poses] =
        [bodies, cinfos, materials, motions, bone_map, parents, bones, poses].map(new);

    let model = animation_model_transforms(&ir)?;
    let animation_bone: HashMap<&str, &str> = ir.mappings.iter().map(|m| (m.ragdoll_bone.as_str(), m.animation_bone.as_str())).collect();
    let ragdoll_index: HashMap<&str, usize> = ir.ragdoll_skeleton.bones.iter().enumerate().map(|(i, b)| (b.name.as_str(), i)).collect();
    let mut notes = Vec::new();
    let mut body_bones = Vec::new();
    let mut deltas = Vec::new();
    let mut is_root = Vec::new();
    for body in &ir.bodies {
        let bone = animation_bone[body.ragdoll_bone.as_str()];
        let (_, bone_model) = model.get(bone).ok_or_else(|| format!("animation bone {bone} missing"))?;
        deltas.push(compose(&inverse(bone_model), &body.world_from_body));        body_bones.push(bone.to_string());
        is_root.push(ir.ragdoll_skeleton.bones[ragdoll_index[body.ragdoll_bone.as_str()]].parent.is_none());
    }

    let n = ir.bodies.len();
    let sources = |old: usize, pick: &dyn Fn(usize) -> usize| (0..n).map(|i| (old, pick(i))).collect::<Vec<_>>();
    let ids = |i: usize| &proto_ids[usize::from(!is_root[i])];
    snap.rebuild_array(&mut tag, materials, &sources(materials_old, &|i| ids(i).0))?;
    snap.rebuild_array(&mut tag, motions, &sources(motions_old, &|i| ids(i).1))?;
    let left = snap.rebuild_array(&mut tag, bodies, &sources(bodies_old, &|i| proto_body(is_root[i])))?;
    let (shape_at, mass_at) = (at(&tag, body_ty, "shape")?, at(&tag, body_ty, "massDistribution")?);
    for (i, body) in ir.bodies.iter().enumerate() {
        let delta = &deltas[i];
        let (points, radius, fitted) = sf_shape(&body.shape, delta);
        if fitted {
            notes.push(format!("body {}: FO4 shape written as a fitted capsule", body.name));
        }
        let (proto, points) = match (points.len(), sphere) {
            (1, Some(sphere)) => (sphere, points),
            (1, None) => (capsule, vec![points[0], points[0]]),
            _ => (capsule, points),
        };
        let shape = snap.clone_item(&mut tag, proto)?;
        let shape_ty = tag.items[shape].type_id;
        let radius_at = at(&tag, shape_ty, "convexRadius")?;
        put_f32s(&mut tag.items[shape].data, radius_at, &[radius]);
        let hull = u32_at(&tag.items[shape].data, at(&tag, shape_ty, "hull.vertices")?);
        if tag.items[hull].count != points.len() {
            return Err(format!("template {} hull has {} vertices, need {}", tag.type_name(shape_ty), tag.items[hull].count, points.len()));
        }
        let stride = tag.type_size(tag.items[hull].type_id);
        for (k, p) in points.iter().enumerate() {
            put_f32s(&mut tag.items[hull].data, k * stride, p);
        }

        let mass = snap.clone_item(&mut tag, mass_proto)?;
        let mass_ty = tag.items[mass].type_id;
        let m = &body.mass_properties;
        let (com_at, inertia_at) = (at(&tag, mass_ty, "massDistribution.centerOfMassAndVolume")?, at(&tag, mass_ty, "massDistribution.inertiaTensor")?);
        put_f32s(&mut tag.items[mass].data, com_at, &apply(delta, m.center_of_mass));
        // shortcut: inertia stored per unit mass along the bone axes and the template's volume kept; exact only for bone-aligned bodies.
        put_f32s(&mut tag.items[mass].data, inertia_at, &m.inertia_diagonal.map(|v| v / m.mass));

        let base = i * body_size;
        for &(group, offset) in &left[i] {
            match offset - base {
                o if o == shape_at => point(&mut tag, group, bodies, offset, shape),
                o if o == mass_at => point(&mut tag, group, bodies, offset, mass),
                o => return Err(format!("template body pointer at +{o} has no counterpart")),
            }
        }
        let (material_at, motion_at, mass_value_at) = (at(&tag, body_ty, "materialId")?, at(&tag, body_ty, "motionPropertiesId")?, at(&tag, body_ty, "mass")?);
        let data = &mut tag.items[bodies].data;
        put(data, base + material_at, &(i as u16).to_le_bytes());
        put(data, base + motion_at, &(i as u16).to_le_bytes());
        put_f32s(data, base + mass_value_at, &[m.mass]);
    }

    let body_index: HashMap<&str, usize> = ir.bodies.iter().enumerate().map(|(i, b)| (b.name.as_str(), i)).collect();
    let left = snap.rebuild_array(&mut tag, cinfos, &vec![(cinfos_old, 0); ir.constraints.len()])?;
    let cinfo_ty = tag.items[cinfos].type_id;
    let cinfo_size = tag.type_size(cinfo_ty);
    for (i, constraint) in ir.constraints.iter().enumerate() {
        let (a, b) = (body_index[constraint.body_a.as_str()], body_index[constraint.body_b.as_str()]);
        let (frames, hinge) = match &constraint.kind {
            ConstraintKindIr::Ragdoll(r) => ((&r.frame_a, &r.frame_b), None),
            ConstraintKindIr::LimitedHinge(h) => ((&h.frame_a, &h.frame_b), Some(h)),
            other => return Err(format!("constraint {}: no Starfield template for {other:?}", constraint.name)),
        };
        let proto = match (hinge, hinge_proto) {
            (Some(_), Some(hinge_proto)) => hinge_proto,
            (Some(_), None) => {
                notes.push(format!("constraint {}: limited hinge written as a ragdoll constraint (template has none)", constraint.name));
                ragdoll_proto
            }
            (None, _) => ragdoll_proto,
        };
        let data_item = snap.clone_item(&mut tag, proto)?;
        let ty = tag.items[data_item].type_id;
        let mut data = std::mem::take(&mut tag.items[data_item].data);
        put_transform(&mut data, at(&tag, ty, "atoms.transforms.transformA")?, &compose(&deltas[a], frames.0));
        put_transform(&mut data, at(&tag, ty, "atoms.transforms.transformB")?, &compose(&deltas[b], frames.1));
        let set = |data: &mut Vec<u8>, path: &str, v: f32| -> Res<()> {
            put_f32s(data, at(&tag, ty, path)?, &[v]);
            Ok(())
        };
        let ragdoll = match (&constraint.kind, proto == ragdoll_proto) {
            (ConstraintKindIr::Ragdoll(r), _) => Some((r.twist_min, r.twist_max, r.cone_limit, r.plane_min, r.plane_max, r.max_friction_torque)),
            // A hinge as a ragdoll: free twist over its range about the same axis 0, cone and planes nearly shut.
            (ConstraintKindIr::LimitedHinge(h), true) => Some((h.min_angle, h.max_angle, 0.01, -0.01, 0.01, h.max_friction_torque)),
            _ => None,
        };
        if let Some((twist_min, twist_max, cone, plane_min, plane_max, friction)) = ragdoll {
            set(&mut data, "atoms.twistLimit.minAngle", twist_min)?;
            set(&mut data, "atoms.twistLimit.maxAngle", twist_max)?;
            limit_cache(&mut data, &tag, ty, "coneLimit", "Max", cone)?;
            // FO4 measures the plane limits from perpendicular; Starfield's cone atom has no mode and measures from aligned
            // (vanilla planes sit around pi/2), so the limits become pi/2 - angle, which swaps min and max.
            let (min, max) = (FRAC_PI_2 - plane_max, FRAC_PI_2 - plane_min);
            limit_cache(&mut data, &tag, ty, "planesLimit", "Min", min)?;
            limit_cache(&mut data, &tag, ty, "planesLimit", "Max", max)?;
            set(&mut data, "atoms.angFriction.maxFrictionTorque", friction)?;
        } else if let Some(h) = hinge {
            set(&mut data, "atoms.angLimit.minAngle", h.min_angle)?;
            set(&mut data, "atoms.angLimit.maxAngle", h.max_angle)?;
            set(&mut data, "atoms.angFriction.maxFrictionTorque", h.max_friction_torque)?;
        }
        tag.items[data_item].data = data;
        let base = i * cinfo_size;
        let data_at = at(&tag, cinfo_ty, "constraintData")?;
        for &(group, offset) in &left[i] {
            if offset - base != data_at {
                return Err(format!("template constraint pointer at +{} has no counterpart", offset - base));
            }
            point(&mut tag, group, cinfos, offset, data_item);
        }
        let (a_at, b_at) = (at(&tag, cinfo_ty, "bodyA")?, at(&tag, cinfo_ty, "bodyB")?);
        put(&mut tag.items[cinfos].data, base + a_at, &(a as u32).to_le_bytes());
        put(&mut tag.items[cinfos].data, base + b_at, &(b as u32).to_le_bytes());
    }

    let ragdoll_bones = &ir.ragdoll_skeleton.bones;
    let count = ragdoll_bones.len();
    tag.items[parents].data = ragdoll_bones.iter().flat_map(|b| b.parent.map_or(-1, |p| p as i16).to_le_bytes()).collect();
    tag.items[parents].count = count;
    let bone_of_body: HashMap<&str, i32> = ir.bodies.iter().enumerate().map(|(i, b)| (b.ragdoll_bone.as_str(), i as i32)).collect();
    tag.items[bone_map].data = ragdoll_bones.iter().flat_map(|b| bone_of_body.get(b.name.as_str()).copied().unwrap_or(-1).to_le_bytes()).collect();
    tag.items[bone_map].count = count;
    snap.rebuild_array(&mut tag, bones, &vec![(bones_old, 0); count])?;
    let (bone_ty, pose_ty) = (tag.items[bones].type_id, tag.items[poses].type_id);
    let (bone_size, pose_size) = (tag.type_size(bone_ty), tag.type_size(pose_ty));
    let lock_at = at(&tag, bone_ty, "lockTranslation")?;
    for (i, bone) in ragdoll_bones.iter().enumerate() {
        tag.items[bones].data[i * bone_size + lock_at] = u8::from(bone.lock_translation);
    }
    snap.rebuild_array(&mut tag, poses, &vec![(poses_old, 0); count])?;
    if pose_size != 48 {
        return Err(format!("template referencePose element is {pose_size} bytes, expected an hkQsTransform"));
    }
    for (i, bone) in ragdoll_bones.iter().enumerate() {
        let pose = &bone.reference_pose;
        let data = &mut tag.items[poses].data;
        put_f32s(data, i * 48, &pose.translation);
        put_f32s(data, i * 48 + 16, &pose.rotation);
        put_f32s(data, i * 48 + 32, &pose.scale);
    }

    let binary_data = tag.write().map_err(|e| e.to_string())?;
    Tag0::parse(&binary_data).map_err(|e| format!("written ragdoll does not reparse: {e}"))?;
    Ok(StarfieldRagdoll { binary_data, body_bones, notes })
}

/// Animation bone name -> (index, model-space transform), Havok units.
fn animation_model_transforms(ir: &CreatureRagdollIr) -> Res<HashMap<String, (usize, QsTransformIr)>> {
    let bones = &ir.animation_skeleton.bones;
    let mut model: Vec<Option<QsTransformIr>> = vec![None; bones.len()];
    fn resolve(bones: &[havok_native::convert::creature_ragdoll::RigBoneIr], model: &mut [Option<QsTransformIr>], i: usize, depth: usize) -> Res<QsTransformIr> {
        if let Some(t) = &model[i] {
            return Ok(t.clone());
        }
        if depth > bones.len() {
            return Err("animation skeleton has a parent cycle".into());
        }
        let local = &bones[i].reference_pose;
        let t = match bones[i].parent {
            Some(p) => compose(&resolve(bones, model, p, depth + 1)?, local),
            None => QsTransformIr { scale: [1.0; 3], ..local.clone() },
        };
        model[i] = Some(t.clone());
        Ok(t)
    }
    (0..bones.len()).map(|i| Ok((bones[i].name.clone(), (i, resolve(bones, &mut model, i, 0)?)))).collect()
}

pub fn summarize_starfield_ragdoll(blob: &[u8]) -> Res<RagdollSummary> {
    let tag = Tag0::parse(blob).map_err(|e| e.to_string())?;
    let root = tag.items.iter().position(|i| tag.type_name(i.type_id) == "hknpRagdollData").ok_or("no hknpRagdollData")?;
    let root_ty = tag.items[root].type_id;
    let item = |path: &str| -> Res<&Tag0Item> { Ok(&tag.items[u32_at(&tag.items[root].data, at(&tag, root_ty, path)?)]) };
    let cinfos = item("constraintCinfos")?;
    let size = tag.type_size(cinfos.type_id);
    let (a_at, b_at) = (at(&tag, cinfos.type_id, "bodyA")?, at(&tag, cinfos.type_id, "bodyB")?);
    Ok(RagdollSummary {
        bodies: item("bodyCinfos")?.count,
        constraints: (0..cinfos.count).map(|i| (u32_at(&cinfos.data, i * size + a_at), u32_at(&cinfos.data, i * size + b_at))).collect(),
        bone_to_body: item("boneToBodyMap")?.data.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap())).collect(),
    })
}

const GAME_UNITS_PER_METRE: f32 = 69.99125;

fn member<'a>(members: &'a [HkxMember], name: &str) -> Res<&'a HkxValue> {
    members.iter().find(|m| m.name == name).map(|m| &m.value).ok_or_else(|| format!("missing member {name}"))
}

fn object<'a>(value: &'a HkxValue, what: &str) -> Res<&'a [HkxMember]> {
    match value {
        HkxValue::Object(members) | HkxValue::TypedObject { members, .. } => Ok(members),
        other => Err(format!("{what}: expected a struct, found {}", other.variant_name())),
    }
}

fn object_member<'a>(members: &'a [HkxMember], name: &str) -> Res<&'a [HkxMember]> {
    object(member(members, name)?, name)
}

fn list<'a>(members: &'a [HkxMember], name: &str) -> Res<&'a [HkxValue]> {
    match member(members, name)? {
        HkxValue::Array(values) => Ok(values),
        other => Err(format!("{name}: expected an array, found {}", other.variant_name())),
    }
}

fn number(value: &HkxValue, what: &str) -> Res<f64> {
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
        other => return Err(format!("{what}: expected a number, found {}", other.variant_name())),
    })
}

fn num(members: &[HkxMember], name: &str) -> Res<f64> {
    number(member(members, name)?, name)
}

/// Starfield materials keep friction/restitution as hkHalf16: the top 16 bits of an f32.
fn half16(members: &[HkxMember], name: &str) -> Res<f32> {
    match member(members, name)? {
        HkxValue::U16(v) => Ok(f32::from_bits(u32::from(*v) << 16)),
        other => number(other, name).map(|v| v as f32),
    }
}

fn floats<'a>(members: &'a [HkxMember], name: &str, len: usize) -> Res<&'a [f32]> {
    match member(members, name)? {
        HkxValue::F32List(values) if values.len() >= len => Ok(values),
        other => Err(format!("{name}: expected {len} floats, found {}", other.variant_name())),
    }
}

fn target<'a>(objects: &'a [HkxObject], members: &[HkxMember], name: &str) -> Res<&'a HkxObject> {
    match member(members, name)? {
        HkxValue::Pointer(Some(index)) => objects.get(*index).ok_or_else(|| format!("{name} points past the objects ({index})")),
        other => Err(format!("{name}: expected a pointer, found {other:?}")),
    }
}

fn game_units(v: &[f32]) -> [f32; 3] {
    [v[0], v[1], v[2]].map(|x| x * GAME_UNITS_PER_METRE)
}

/// An hkTransform (rotation columns, then translation) with its translation in game units.
fn transform_from_matrix(v: &[f32]) -> QsTransformIr {
    let m = |row: usize, column: usize| v[4 * column + row];
    let trace = m(0, 0) + m(1, 1) + m(2, 2);
    let q = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        [(m(2, 1) - m(1, 2)) / s, (m(0, 2) - m(2, 0)) / s, (m(1, 0) - m(0, 1)) / s, 0.25 * s]
    } else if m(0, 0) > m(1, 1) && m(0, 0) > m(2, 2) {
        let s = (1.0 + m(0, 0) - m(1, 1) - m(2, 2)).sqrt() * 2.0;
        [0.25 * s, (m(0, 1) + m(1, 0)) / s, (m(0, 2) + m(2, 0)) / s, (m(2, 1) - m(1, 2)) / s]
    } else if m(1, 1) > m(2, 2) {
        let s = (1.0 + m(1, 1) - m(0, 0) - m(2, 2)).sqrt() * 2.0;
        [(m(0, 1) + m(1, 0)) / s, 0.25 * s, (m(1, 2) + m(2, 1)) / s, (m(0, 2) - m(2, 0)) / s]
    } else {
        let s = (1.0 + m(2, 2) - m(0, 0) - m(1, 1)).sqrt() * 2.0;
        [(m(0, 2) + m(2, 0)) / s, (m(1, 2) + m(2, 1)) / s, 0.25 * s, (m(1, 0) - m(0, 1)) / s]
    };
    let length = q.iter().map(|c| c * c).sum::<f32>().sqrt();
    QsTransformIr { translation: game_units(&v[12..15]), rotation: q.map(|c| c / length), scale: [1.0; 3] }
}

fn read_shape(object_: &HkxObject) -> Res<RagdollShapeIr> {
    let m = &object_.members[..];
    let radius = num(m, "convexRadius")? as f32 * GAME_UNITS_PER_METRE;
    let vertices = list(object_member(m, "hull")?, "vertices")?
        .iter()
        .map(|v| match v {
            HkxValue::F32List(v) if v.len() >= 3 => Ok(game_units(v)),
            other => {
                let p = object(other, "hull vertex")?;
                Ok(game_units(&[num(p, "x")? as f32, num(p, "y")? as f32, num(p, "z")? as f32]))
            }
        })
        .collect::<Res<Vec<_>>>()?;
    let need = |n: usize| if vertices.len() >= n { Ok(()) } else { Err(format!("{} has {} hull vertices", object_.class_name, vertices.len())) };
    Ok(match object_.class_name.as_str() {
        "hknpCapsuleShape" => {
            need(2)?;
            RagdollShapeIr::Capsule { vertex_a: vertices[0], vertex_b: vertices[1], radius }
        }
        "hknpSphereShape" => {
            need(1)?;
            RagdollShapeIr::Sphere { center: vertices[0], radius }
        }
        // The IR box has no offset and vanilla boxes sit off-centre, so the box keeps its 8 corners as a hull.
        "hknpBoxShape" => {
            need(8)?;
            let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
            for v in &vertices {
                for i in 0..3 {
                    lo[i] = lo[i].min(v[i]);
                    hi[i] = hi[i].max(v[i]);
                }
            }
            let corner = |v: &[f32; 3]| (0..3).all(|i| (v[i] - lo[i]).abs() < 1e-3 || (v[i] - hi[i]).abs() < 1e-3);
            // shortcut: axis-aligned boxes only (every vanilla creature box checked is); a rotated one needs planes from its faces.
            if !vertices.iter().all(corner) {
                return Err("rotated hknpBoxShape".into());
            }
            let planes = (0..3)
                .flat_map(|i| {
                    let mut n = [0.0; 3];
                    n[i] = 1.0;
                    [[n[0], n[1], n[2], -hi[i]], [-n[0], -n[1], -n[2], lo[i]]]
                })
                .collect();
            RagdollShapeIr::ConvexHull(ConvexHullIr { vertices, planes, convex_radius: radius })
        }
        // shortcut: no polytope/compound body in the vanilla creature ragdolls checked; read them when one turns up.
        other => return Err(format!("unsupported Starfield ragdoll shape {other}")),
    })
}

/// The `bhkRagdollSystem` of a vanilla Starfield `skeleton_ref.nif` as an IR in game units. `animation_skeleton` is
/// the family `.rig` in game units; bodies, ragdoll bones and mappings take its spelling of each body's bone, and
/// constraints are `constraint_<i>`.
pub fn read_starfield_ragdoll(nif: &NifFile, animation_skeleton: RigSkeletonIr) -> Res<CreatureRagdollIr> {
    let blob = ragdoll_blob(nif).ok_or("no bhkRagdollSystem")?;
    let file = HkxFile::read(&blob).map_err(|e| format!("ragdoll blob: {e}"))?;
    let objects = file.objects();
    let root = &objects.iter().find(|o| o.class_name == "hknpRagdollData").ok_or("no hknpRagdollData")?.members[..];
    let body_cinfos = list(root, "bodyCinfos")?;
    let mut nodes = ragdoll_body_nodes(nif);
    nodes.sort();
    if nodes.len() != body_cinfos.len() || nodes.iter().enumerate().any(|(i, (id, _))| *id != i) {
        return Err(format!("{} bodies, bound Body IDs {:?}", body_cinfos.len(), nodes.iter().map(|(id, _)| id).collect::<Vec<_>>()));
    }
    let body_bones = nodes
        .into_iter()
        .map(|(_, node)| {
            let bone = animation_skeleton.bones.iter().find(|b| b.name.eq_ignore_ascii_case(&node));
            bone.map(|b| b.name.clone()).ok_or_else(|| format!("body node {node} is not a .rig bone"))
        })
        .collect::<Res<Vec<_>>>()?;
    let (materials, motion_properties) = (list(root, "materials")?, list(root, "motionProperties")?);
    let pick = |values: &[HkxValue], index: f64, what: &str| -> Res<Vec<HkxMember>> {
        values.get(index as usize).ok_or_else(|| format!("{what} {index} out of range")).and_then(|v| object(v, what)).map(<[HkxMember]>::to_vec)
    };

    let mut ir = CreatureRagdollIr {
        name: animation_skeleton.name.clone(),
        animation_skeleton,
        ragdoll_skeleton: RigSkeletonIr { name: "ragdoll".into(), bones: Vec::new() },
        bodies: Vec::new(),
        constraints: Vec::new(),
        mappings: Vec::new(),
    };
    let model = animation_model_transforms(&ir)?;
    for (body, name) in body_cinfos.iter().zip(&body_bones) {
        let b = object(body, "bodyCinfo")?;
        let o = floats(b, "orientation", 4)?;
        let local = QsTransformIr { translation: game_units(floats(b, "position", 3)?), rotation: [o[0], o[1], o[2], o[3]], scale: [1.0; 3] };
        let mass = num(b, "mass")? as f32;
        let distribution = object_member(&target(objects, b, "massDistribution")?.members, "massDistribution")?;
        let inertia = floats(distribution, "inertiaTensor", 3)?;
        let material = pick(materials, num(b, "materialId")?, "material")?;
        let properties = pick(motion_properties, num(b, "motionPropertiesId")?, "motionProperties")?;
        ir.bodies.push(RigidBodyIr {
            name: name.clone(),
            ragdoll_bone: name.clone(),
            shape: read_shape(target(objects, b, "shape")?).map_err(|e| format!("body {name}: {e}"))?,
            world_from_body: compose(&model[name].1, &local),
            mass_properties: MassPropertiesIr {
                mass,
                center_of_mass: game_units(floats(distribution, "centerOfMassAndVolume", 3)?),
                // shortcut: per-unit-mass inertia read along the body axes, majorAxisSpace ignored (the writer's inverse); exact for bone-aligned bodies.
                inertia_diagonal: [0, 1, 2].map(|i| inertia[i] * mass * GAME_UNITS_PER_METRE * GAME_UNITS_PER_METRE),
            },
            friction: half16(&material, "dynamicFriction")?,
            restitution: half16(&material, "restitution")?,
            linear_damping: num(&properties, "linearDamping")? as f32,
            angular_damping: num(&properties, "angularDamping")? as f32,
            collision_filter_info: num(b, "collisionFilterInfo")? as u32,
            biped_part: None,
        });
    }

    let body_name = |members: &[HkxMember], field: &str| -> Res<String> {
        // hknpBodyId: index in the low 24 bits, serial above.
        let index = num(object_member(members, field)?, "serialAndIndex")? as usize & 0x00FF_FFFF;
        body_bones.get(index).cloned().ok_or_else(|| format!("constraint {field} {index} out of range"))
    };
    for (index, cinfo) in list(root, "constraintCinfos")?.iter().enumerate() {
        let c = object(cinfo, "constraintCinfo")?;
        let data = target(objects, c, "constraintData")?;
        let atoms = object_member(&data.members, "atoms")?;
        let transforms = object_member(atoms, "transforms")?;
        let frame_a = transform_from_matrix(floats(transforms, "transformA", 16)?);
        let frame_b = transform_from_matrix(floats(transforms, "transformB", 16)?);
        let limit = |atom: &str, field: &str| -> Res<f32> { Ok(num(object_member(atoms, atom)?, field)? as f32) };
        let max_friction_torque = limit("angFriction", "maxFrictionTorque")?;
        let kind = match data.class_name.as_str() {
            "hkpRagdollConstraintData" => ConstraintKindIr::Ragdoll(RagdollLimitsIr {
                frame_a,
                frame_b,
                cone_limit: limit("coneLimit", "maxAngle")?,
                // The writer's plane mapping undone: Starfield measures from aligned, FO4 from perpendicular.
                plane_min: FRAC_PI_2 - limit("planesLimit", "maxAngle")?,
                plane_max: FRAC_PI_2 - limit("planesLimit", "minAngle")?,
                twist_min: limit("twistLimit", "minAngle")?,
                twist_max: limit("twistLimit", "maxAngle")?,
                max_friction_torque,
            }),
            "hkpLimitedHingeConstraintData" => ConstraintKindIr::LimitedHinge(LimitedHingeIr {
                frame_a,
                frame_b,
                min_angle: limit("angLimit", "minAngle")?,
                max_angle: limit("angLimit", "maxAngle")?,
                max_friction_torque,
            }),
            other => return Err(format!("constraint {index}: unsupported {other}")),
        };
        ir.constraints.push(ConstraintIr { name: format!("constraint_{index}"), body_a: body_name(c, "bodyA")?, body_b: body_name(c, "bodyB")?, kind });
    }

    let skeleton = &target(objects, root, "skeleton")?.members[..];
    let bone_to_body = list(root, "boneToBodyMap")?;
    let (parents, poses, bones) = (list(skeleton, "parentIndices")?, list(skeleton, "referencePose")?, list(skeleton, "bones")?);
    if parents.len() != bones.len() || poses.len() != bones.len() || bone_to_body.len() != bones.len() {
        return Err("ragdoll skeleton arrays differ in length".into());
    }
    for (index, ((bone, parent), pose)) in bones.iter().zip(parents).zip(poses).enumerate() {
        let pose = match pose {
            HkxValue::F32List(p) if p.len() >= 12 => p,
            other => return Err(format!("referencePose: {}", other.variant_name())),
        };
        let name = match usize::try_from(number(&bone_to_body[index], "boneToBodyMap")? as i64) {
            Ok(body) => body_bones.get(body).cloned().ok_or_else(|| format!("boneToBodyMap {body} out of range"))?,
            Err(_) => format!("ragdoll_bone_{index}"),
        };
        ir.ragdoll_skeleton.bones.push(RigBoneIr {
            name,
            parent: usize::try_from(number(parent, "parentIndices")? as i64).ok(),
            reference_pose: QsTransformIr { translation: game_units(pose), rotation: [pose[4], pose[5], pose[6], pose[7]], scale: [pose[8], pose[9], pose[10]] },
            lock_translation: num(object(bone, "bone")?, "lockTranslation")? != 0.0,
        });
    }
    ir.mappings = body_bones
        .iter()
        .map(|bone| BoneMappingIr { ragdoll_bone: bone.clone(), animation_bone: bone.clone(), ragdoll_from_animation: QsTransformIr::identity() })
        .collect();
    validate_creature_ragdoll_ir(&ir).map_err(|e| e.to_string())?;
    Ok(ir)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use havok_native::convert::creature_ragdoll::{
        extract_fo4_hknp_creature_ragdoll, lower_primitive_shapes_to_fo4_convex_hulls, reconstruct_fo4_embedded_creature_ragdoll,
    };
    use havok_native::starfield_anim::rig::parse_rig_bytes;

    use super::*;

    fn rig_skeleton(path: &Path) -> RigSkeletonIr {
        let rig = parse_rig_bytes(&source_vfs::read(path).unwrap()).unwrap();
        let bones = (0..rig.bone_names.len())
            .map(|i| {
                let pose = &rig.reference_pose[i];
                RigBoneIr {
                    name: rig.bone_names[i].clone(),
                    parent: usize::try_from(rig.parent_indices[i]).ok(),
                    reference_pose: QsTransformIr { translation: game_units(&pose.translation), rotation: pose.rotation_xyzw, scale: [1.0; 3] },
                    lock_translation: false,
                }
            })
            .collect();
        RigSkeletonIr { name: rig.name, bones }
    }

    #[test]
    fn vanilla_starfield_ragdolls_read_and_rebuild_as_fo4() {
        for family in ["terrormorph", "quadrupeda", "modela"] {
            let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../extracted/starfield/meshes/actors")).join(family).join("characterassets");
            let (nif_path, rig_path) = (dir.join("skeleton_ref.nif"), dir.join("skeleton.rig"));
            if !source_vfs::exists(&nif_path) || !source_vfs::exists(&rig_path) {
                eprintln!("skipping {family}: extracted files absent");
                continue;
            }
            let nif = NifFile::from_bytes(&source_vfs::read(&nif_path).unwrap(), None).unwrap();
            let ir = read_starfield_ragdoll(&nif, rig_skeleton(&rig_path)).unwrap_or_else(|e| panic!("{family}: {e}"));
            validate_creature_ragdoll_ir(&ir).unwrap();
            let blob = ragdoll_blob(&nif).unwrap();
            let vanilla = summarize_starfield_ragdoll(&blob).unwrap();
            assert_eq!(ir.bodies.len(), vanilla.bodies, "{family} bodies");
            assert_eq!(ir.constraints.len(), vanilla.constraints.len(), "{family} constraints");

            // FO4 embedded ragdolls take hulls only, so capsules and spheres are convexified first.
            let lowered = lower_primitive_shapes_to_fo4_convex_hulls(&ir, 8).unwrap();
            let fo4 = reconstruct_fo4_embedded_creature_ragdoll(&lowered).unwrap_or_else(|e| panic!("{family} FO4: {e}"));
            let reread = HkxFile::read(&fo4.binary_data).unwrap();
            let body_names: Vec<String> = ir.bodies.iter().map(|b| b.name.clone()).collect();
            let (back, _) = extract_fo4_hknp_creature_ragdoll(&reread, &body_names, ir.animation_skeleton.clone())
                .unwrap_or_else(|e| panic!("{family} FO4 reread: {e}"));
            assert_eq!(back.bodies.len(), ir.bodies.len(), "{family} FO4 bodies");
            assert_eq!(back.constraints.len(), ir.constraints.len(), "{family} FO4 constraints");

            let written = write_starfield_ragdoll(&blob, &ir).unwrap_or_else(|e| panic!("{family} rewrite: {e}"));
            let round = summarize_starfield_ragdoll(&written.binary_data).unwrap();
            assert_eq!(round.bodies, vanilla.bodies, "{family} round-trip bodies");
            assert_eq!(round.constraints, vanilla.constraints, "{family} round-trip constraint pairs");
            println!("{family}: {} bodies, {} constraints; rewrite notes {:?}", ir.bodies.len(), ir.constraints.len(), written.notes);
        }
    }
}
