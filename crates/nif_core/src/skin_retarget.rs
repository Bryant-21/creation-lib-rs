//! Fit a translated humanoid skin to the target skeleton's proportions before it is rebound.
//!
//! The rebind renders a translated mesh as authored, so an FNV/FO3/Skyrim outfit keeps its source proportions while
//! FO4 places the head and hands at FO4 joints. Each vertex follows its bones from the source joints to the target
//! joints: a limb segment is moved, turned and stretched onto the target segment; other bones only move with their joint.

mod body_conform;
pub(crate) use body_conform::closest_on_triangle;
mod body_morph;
mod body_part_segments;
mod head_gear;
mod layers;
mod pipboy_sleeve;
mod power_armor;

pub use body_morph::{adopt_seam_weights, transfer_body_morph_weights};
pub use head_gear::HeadGearFit;
pub(crate) use power_armor::rigid_vertex_desc;
pub use power_armor::{EnvelopeReport, PowerArmorPiece, add_power_armor_connect_points, cut_to_power_armor_piece, fit_power_armor_envelope, piece_of_bone, power_armor_ground_model, ride_vanilla_piece_bones};

use std::collections::{HashMap, HashSet};

use crate::model::{NifBlock, NifFile, NifValue};
use crate::skeleton_repose::{BindMatrix, local_of, mat4_affine_inverse, mat4_mul, node_order_and_parents, set_local};

/// FO4 limb bone -> the joints that can end its segment, best first (a sleeve skin without hand weights has no
/// source hand joint, so its wrist twist ends the segment). Torso bones stay as authored: source and FO4 spines
/// split differently, so their joints do not correspond.
const SEGMENTS: &[(&str, &[&str])] = &[
    ("larm_collarbone", &["larm_upperarm"]),
    ("larm_upperarm", &["larm_forearm1"]),
    ("larm_forearm1", &["larm_hand", "larm_forearm3"]),
    ("rarm_collarbone", &["rarm_upperarm"]),
    ("rarm_upperarm", &["rarm_forearm1"]),
    ("rarm_forearm1", &["rarm_hand", "rarm_forearm3"]),
    ("lleg_thigh", &["lleg_calf"]),
    ("lleg_calf", &["lleg_foot"]),
    ("lleg_foot", &["lleg_toe1"]),
    ("rleg_thigh", &["rleg_calf"]),
    ("rleg_calf", &["rleg_foot"]),
    ("rleg_foot", &["rleg_toe1"]),
];

/// Twist bones sit anywhere along their limb, so they move with the limb segment they twist.
const TWISTS: &[(&str, &str)] = &[
    ("larm_uppertwist1", "larm_upperarm"),
    ("larm_uppertwist2", "larm_upperarm"),
    ("larm_forearm2", "larm_forearm1"),
    ("larm_forearm3", "larm_forearm1"),
    ("rarm_uppertwist1", "rarm_upperarm"),
    ("rarm_uppertwist2", "rarm_upperarm"),
    ("rarm_forearm2", "rarm_forearm1"),
    ("rarm_forearm3", "rarm_forearm1"),
];

/// Major joints that move with their own position only. Toes have none: they follow the foot.
const ANCHORS: &[&str] = &["larm_hand", "rarm_hand"];

/// Finger joints also move with their own position: left on the source hand they pivot around FO4 finger joints
/// up to 10 units away.
fn is_finger(name: &str) -> bool {
    ["larm_finger", "rarm_finger"].iter().any(|side| name.strip_prefix(side).is_some_and(|rest| rest.len() == 2 && rest.bytes().all(|b| b.is_ascii_digit())))
}

/// Bones whose vertices are never moved: the face phase fits the head, and source collars already meet it.
const HEAD_BONES: &[&str] = &["head", "neck", "neck1"];

/// The major joint a bone moves with: itself, its `_skin` twin (Skyrim translates onto FO4's skin helpers), or
/// the nearest major ancestor in the target skeleton. Torso helpers end at none and stay put.
fn major_joint(bone: &str, target_parents: &HashMap<String, String>) -> Option<String> {
    let is_major = |name: &str| ANCHORS.contains(&name) || is_finger(name) || HEAD_BONES.contains(&name) || SEGMENTS.iter().any(|(bone, _)| *bone == name);
    let mut current = bone.to_string();
    for _ in 0..64 {
        let stripped = current.strip_suffix("_skin").unwrap_or(&current);
        if let Some((_, limb)) = TWISTS.iter().find(|(twist, _)| *twist == stripped) {
            return Some(limb.to_string());
        }
        if is_major(stripped) {
            return Some(stripped.to_string());
        }
        current = target_parents.get(&current)?.clone();
    }
    None
}

fn joint<'a, T>(joints: &'a HashMap<String, T>, name: &str) -> Option<&'a T> {
    joints.get(name).or_else(|| joints.get(&format!("{name}_skin")))
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct RetargetReport {
    pub shapes: usize,
    pub vertices: usize,
    pub max_shift: f64,
    pub neck_vertices: usize,
    pub wrist_vertices: usize,
    pub conformed_vertices: usize,
    pub pipboy_sleeve_triangles: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct BoneFit {
    source_joint: [f64; 3],
    target_joint: [f64; 3],
    /// Unit source/target segment directions, the rotation between them and the length ratio.
    segment: Option<([f64; 3], [f64; 3], [[f64; 3]; 3], f64)>,
}

impl BoneFit {
    fn apply(&self, p: [f64; 3]) -> [f64; 3] {
        let local = sub(p, self.source_joint);
        let Some((source_dir, target_dir, rotation, stretch)) = self.segment else {
            return add(self.target_joint, local);
        };
        let along = dot(local, source_dir);
        let turned = mat_vec(&rotation, local);
        add(add(self.target_joint, turned), scale(target_dir, (stretch - 1.0) * along))
    }

    fn turn(&self, v: [f64; 3]) -> [f64; 3] {
        self.segment.map_or(v, |(_, _, rotation, _)| mat_vec(&rotation, v))
    }
}

/// Normal, tangent and bitangent follow the blended turn, or a turned finger shades as if lit from the wrong side.
fn turn_frame(fields: &mut indexmap::IndexMap<String, NifValue>, blend: &[(BoneFit, f64)]) {
    let turn = |v: [f64; 3]| {
        let sum = blend.iter().fold([0.0; 3], |acc, (fit, w)| add(acc, scale(fit.turn(v), *w)));
        let len = length(sum);
        if len > 1e-9 { scale(sum, 1.0 / len) } else { v }
    };
    for key in ["Normal", "Tangent"] {
        if let Some(value) = fields.get_mut(key)
            && let Some(v) = point(value)
        {
            set_point(value, turn(v));
        }
    }
    let keys = ["Bitangent X", "Bitangent Y", "Bitangent Z"];
    if let [Some(x), Some(y), Some(z)] = keys.map(|k| number(fields.get(k))) {
        let b = turn([x, y, z]);
        for (k, c) in keys.iter().zip(b) {
            fields.insert(k.to_string(), NifValue::Float(c));
        }
    }
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn scale(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn length(a: [f64; 3]) -> f64 {
    dot(a, a).sqrt()
}
fn mat_vec(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [dot(m[0], v), dot(m[1], v), dot(m[2], v)]
}
fn mat_mul(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}
fn translation(m: &BindMatrix) -> [f64; 3] {
    [m[0][3], m[1][3], m[2][3]]
}

fn rotation_between(from: [f64; 3], to: [f64; 3]) -> [[f64; 3]; 3] {
    let axis = cross(from, to);
    let (s, c) = (length(axis), dot(from, to));
    if s < 1e-9 {
        // Parallel; an anti-parallel segment is not a proportion difference, leave it unturned.
        return [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    }
    let k = scale(axis, 1.0 / s);
    let t = 1.0 - c;
    [
        [c + k[0] * k[0] * t, k[0] * k[1] * t - k[2] * s, k[0] * k[2] * t + k[1] * s],
        [k[1] * k[0] * t + k[2] * s, c + k[1] * k[1] * t, k[1] * k[2] * t - k[0] * s],
        [k[2] * k[0] * t - k[1] * s, k[2] * k[1] * t + k[0] * s, c + k[2] * k[2] * t],
    ]
}

fn world_by_name(nif: &NifFile) -> HashMap<String, BindMatrix> {
    let (order, parents) = node_order_and_parents(nif);
    let mut world: HashMap<usize, BindMatrix> = HashMap::new();
    let mut by_name = HashMap::new();
    for id in order {
        let block = &nif.blocks[id];
        let current = match parents.get(&id).and_then(|parent| world.get(parent)) {
            Some(parent) => mat4_mul(parent, &local_of(block)),
            None => local_of(block),
        };
        world.insert(id, current);
        if let Some(NifValue::String(name)) = block.get_field("Name") {
            by_name.entry(name.trim_end_matches('\0').to_ascii_lowercase()).or_insert(current);
        }
    }
    by_name
}

fn parent_names(nif: &NifFile) -> HashMap<String, String> {
    let name = |id: usize| match nif.blocks[id].get_field("Name") {
        Some(NifValue::String(name)) => Some(name.trim_end_matches('\0').to_ascii_lowercase()),
        _ => None,
    };
    let (_, parents) = node_order_and_parents(nif);
    parents.into_iter().filter_map(|(child, parent)| Some((name(child)?, name(parent)?))).collect()
}

fn number(value: Option<&NifValue>) -> Option<f64> {
    match value? {
        NifValue::Float(v) => Some(*v),
        NifValue::UInt(v) => Some(*v as f64),
        NifValue::Int(v) => Some(*v as f64),
        _ => None,
    }
}

fn point(value: &NifValue) -> Option<[f64; 3]> {
    match value {
        NifValue::Vec3(v) => Some([v[0] as f64, v[1] as f64, v[2] as f64]),
        NifValue::Struct(f) => Some([number(f.get("x"))?, number(f.get("y"))?, number(f.get("z"))?]),
        _ => None,
    }
}

fn set_point(value: &mut NifValue, p: [f64; 3]) {
    match value {
        NifValue::Vec3(v) => *v = [p[0] as f32, p[1] as f32, p[2] as f32],
        NifValue::Struct(f) => {
            for (key, v) in [("x", p[0]), ("y", p[1]), ("z", p[2])] {
                f.insert(key.to_string(), NifValue::Float(v));
            }
        }
        _ => {}
    }
}

fn bind_matrix(entry: &NifValue) -> Option<BindMatrix> {
    let NifValue::Struct(fields) = entry else { return None };
    let t = fields.get("Translation").and_then(point).unwrap_or([0.0; 3]);
    let r = match fields.get("Rotation") {
        Some(NifValue::Matrix33(a)) => a.map(|row| row.map(f64::from)),
        Some(NifValue::Struct(m)) => {
            let g = |key: &str, default: f64| number(m.get(key)).unwrap_or(default);
            [
                [g("m11", 1.0), g("m21", 0.0), g("m31", 0.0)],
                [g("m12", 0.0), g("m22", 1.0), g("m32", 0.0)],
                [g("m13", 0.0), g("m23", 0.0), g("m33", 1.0)],
            ]
        }
        _ => [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
    };
    Some([[r[0][0], r[0][1], r[0][2], t[0]], [r[1][0], r[1][1], r[1][2], t[1]], [r[2][0], r[2][1], r[2][2], t[2]], [0.0, 0.0, 0.0, 1.0]])
}

#[derive(Clone)]
struct SkinnedShape {
    shape: usize,
    bones: Vec<String>,
}

fn is_skin_textured(nif: &NifFile, shape: &SkinnedShape) -> bool {
    let diffuse = diffuse_path(nif, shape);
    let stem = diffuse.rsplit('/').next().unwrap_or_default().trim_end_matches(".dds");
    diffuse.contains("/characters/")
        && (stem.contains("upperbody") || stem.contains("lowerbody") || ["hand", "foot", "feet"].iter().any(|part| stem.starts_with(part)))
}

/// `actors/character/{male,female,..}/{male,female,..}hands*`.
fn is_skyrim_bare_hand(nif: &NifFile, shape: &SkinnedShape) -> bool {
    let diffuse = diffuse_path(nif, shape);
    diffuse.contains("actors/character/") && diffuse.rsplit('/').next().is_some_and(|file| file.contains("hands"))
}

/// Lowercase with `/`; empty without one.
fn diffuse_path(nif: &NifFile, shape: &SkinnedShape) -> String {
    let reference = |block: &crate::model::NifBlock, field: &str| match block.get_field(field) {
        Some(NifValue::Ref(id)) if *id >= 0 => nif.get_block(*id as usize),
        _ => None,
    };
    let Some(NifValue::Array(textures)) = reference(&nif.blocks[shape.shape], "Shader Property")
        .and_then(|shader| reference(shader, "Texture Set"))
        .and_then(|set| set.get_field("Textures"))
    else {
        return String::new();
    };
    match textures.first() {
        Some(NifValue::String(diffuse)) => diffuse.to_ascii_lowercase().replace('\\', "/"),
        _ => String::new(),
    }
}

fn skinned_shapes(nif: &NifFile) -> Vec<SkinnedShape> {
    let reference = |value: Option<&NifValue>| match value {
        Some(NifValue::Ref(id)) if *id >= 0 => Some(*id as usize),
        _ => None,
    };
    nif.blocks
        .iter()
        .filter_map(|shape| {
            let skin = nif.get_block(reference(shape.get_field("Skin"))?)?;
            if skin.type_name != "BSSkin::Instance" {
                return None;
            }
            let Some(NifValue::Array(bones)) = skin.get_field("Bones") else { return None };
            let bones = bones
                .iter()
                .map(|bone| match reference(Some(bone)).and_then(|id| nif.get_block(id)).and_then(|b| b.get_field("Name")) {
                    Some(NifValue::String(name)) => name.trim_end_matches('\0').to_ascii_lowercase(),
                    _ => String::new(),
                })
                .collect();
            Some(SkinnedShape { shape: shape.block_id, bones })
        })
        .collect()
}

fn bone_data_id(nif: &NifFile, shape: usize) -> Option<usize> {
    let skin = match nif.blocks[shape].get_field("Skin") {
        Some(NifValue::Ref(id)) if *id >= 0 => *id as usize,
        _ => return None,
    };
    match nif.get_block(skin)?.get_field("Data") {
        Some(NifValue::Ref(id)) if *id >= 0 => Some(*id as usize),
        _ => None,
    }
}

/// Source joint per bone: the bind pose the vertices were authored in (inverse bind), falling back to the mesh's
/// own node for joints no shape is weighted to (segment ends such as the hand). A `_skin` bind also answers for
/// its plain name: the skin conversion adds FO4's plain parent nodes at FO4 rest positions.
fn source_joints(nif: &NifFile, shapes: &[SkinnedShape]) -> HashMap<String, [f64; 3]> {
    // Every shape's bind votes for its joints. The skeleton maps merge helpers into one FO4 bone (FNV `Bip01
    // LPauldron` -> `LArm_Collarbone`), so a pauldron's bind would name a joint 12 units from the clavicle if taken first.
    let mut candidates: HashMap<String, Vec<([f64; 3], usize)>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut fingers: HashMap<String, BindMatrix> = HashMap::new();
    for shape in shapes {
        let Some(NifValue::Array(list)) = bone_data_id(nif, shape.shape).and_then(|id| nif.blocks[id].get_field("Bone List")) else {
            continue;
        };
        for (name, entry) in shape.bones.iter().zip(list) {
            let Some(world) = bind_matrix(entry).as_ref().and_then(mat4_affine_inverse) else { continue };
            let position = translation(&world);
            if is_finger(name.strip_suffix("_skin").unwrap_or(name)) {
                fingers.entry(name.clone()).or_insert(world);
            }
            for key in [name.as_str(), name.strip_suffix("_skin").unwrap_or(name)] {
                let votes = candidates.entry(key.to_string()).or_insert_with(|| {
                    order.push(key.to_string());
                    Vec::new()
                });
                match votes.iter_mut().find(|(p, _)| length(sub(*p, position)) < JOINT_MATCH) {
                    Some((_, count)) => *count += 1,
                    None => votes.push((position, 1)),
                }
                if key == name.strip_suffix("_skin").unwrap_or(name) {
                    break;
                }
            }
        }
    }
    let mut joints: HashMap<String, [f64; 3]> = HashMap::new();
    for key in order {
        // Most votes; on a tie the first shape's.
        let best = candidates[&key].iter().fold(None::<([f64; 3], usize)>, |best, &(p, n)| if best.is_none_or(|(_, b)| n > b) { Some((p, n)) } else { best });
        if let Some((position, _)) = best {
            joints.insert(key, position);
        }
    }
    for (name, world) in world_by_name(nif) {
        let position = translation(&world);
        joints.entry(name.clone()).or_insert(position);
        joints.entry(name.strip_suffix("_skin").unwrap_or(&name).to_string()).or_insert(position);
    }
    joints.extend(finger_tips(&fingers));
    joints
}

const TIP: u8 = 4;

/// A point one unit past each last finger joint, the way its bone lies. FO4's fingertips rest bent 30-50 degrees
/// past the phalanx before them, so a straight FNV tip bends backwards once an animation straightens the finger.
fn finger_tips(worlds: &HashMap<String, BindMatrix>) -> Vec<(String, [f64; 3])> {
    let mut tips = Vec::new();
    for side in ["larm", "rarm"] {
        for finger in 1..=5 {
            let bone = |phalanx: u8| joint(worlds, &format!("{side}_finger{finger}{phalanx}"));
            let (Some(middle), Some(last)) = (bone(2), bone(3)) else { continue };
            let along = sub(translation(last), translation(middle));
            let axis = |m: &BindMatrix, i: usize| [m[0][i], m[1][i], m[2][i]];
            let Some((i, lie)) = (0..3)
                .map(|i| (i, dot(axis(middle, i), along) / (length(axis(middle, i)) * length(along))))
                .find(|(_, lie)| lie.abs() > 0.9)
            else {
                continue;
            };
            let tip = axis(last, i);
            tips.push((format!("{side}_finger{finger}{TIP}"), add(translation(last), scale(tip, lie.signum() / length(tip)))));
        }
    }
    tips
}

const JOINT_MATCH: f64 = 0.1;

const MIRROR_TOLERANCE: f64 = 0.5;

fn mirrored(p: [f64; 3]) -> [f64; 3] {
    [-p[0], p[1], p[2]]
}

/// A segment joint the skin never weights on one side takes its twin's joint mirrored, when the other end of the
/// segment mirrors its twin.
fn mirror_missing_segment_joints(source: &mut HashMap<String, [f64; 3]>) {
    let twin = |name: &str| {
        let (side, rest) = name.split_at(name.find('_').unwrap_or(0));
        let other = match side {
            "larm" => "rarm",
            "rarm" => "larm",
            "lleg" => "rleg",
            "rleg" => "lleg",
            _ => return None,
        };
        Some(format!("{other}{rest}"))
    };
    for (bone, ends) in SEGMENTS {
        if joint(source, bone).is_some() {
            continue;
        }
        let Some(twin_bone) = twin(bone) else { continue };
        let Some(&twin_start) = joint(source, &twin_bone) else { continue };
        let mirrors = ends.iter().any(|end| {
            let (Some(&own), Some(other)) = (joint(source, end), twin(end).and_then(|t| joint(source, &t).copied())) else { return false };
            length(sub(own, mirrored(other))) < MIRROR_TOLERANCE
        });
        if mirrors {
            source.insert(bone.to_string(), mirrored(twin_start));
        }
    }
    // Likewise a missing segment end: FNV outfits weight `Bip01 L Hand` but never the right hand, which would leave
    // the right forearm unturned.
    for (bone, ends) in SEGMENTS {
        let (Some(&start), Some(twin_bone)) = (joint(source, bone), twin(bone)) else { continue };
        if ends.iter().any(|end| joint(source, end).is_some()) {
            continue;
        }
        let Some(&twin_start) = joint(source, &twin_bone) else { continue };
        if length(sub(start, mirrored(twin_start))) >= MIRROR_TOLERANCE {
            continue;
        }
        if let Some((end, twin_end)) = ends.iter().find_map(|end| Some((*end, *joint(source, &twin(end)?)?))) {
            source.insert(end.to_string(), mirrored(twin_end));
        }
    }
}

/// FNV/FO3 rest-pose forearm -> hand joints (both games share `characters/_male/skeleton.nif`).
const LEGACY_REST_FOREARMS: &[(&str, &str, [f64; 3], [f64; 3])] = &[
    ("larm_forearm1", "larm_hand", [-29.0237, -3.6800, 94.3773], [-44.3271, -0.2265, 85.2929]),
    ("rarm_forearm1", "rarm_hand", [29.0238, -3.6800, 94.3773], [44.3271, -0.2264, 85.2929]),
    // The rig the power armor gauntlets are bound to: same wrist, elbow 2 units further out.
    ("larm_forearm1", "larm_hand", [-30.8500, -3.0400, 93.6500], [-44.3300, -0.3400, 85.1400]),
    ("rarm_forearm1", "rarm_hand", [30.8500, -3.0400, 93.6500], [44.3300, -0.3400, 85.1400]),
];

/// A forearm whose skin weights neither hand has no segment end on either side; translated only, its sleeve keeps
/// the FNV forearm angle and ends 7 units off the FO4 wrist. A forearm on the FNV/FO3 rest joint takes that
/// skeleton's hand, offset like its own bind.
fn fill_legacy_rest_forearm_ends(source: &mut HashMap<String, [f64; 3]>) {
    for (bone, end, rest_start, rest_end) in LEGACY_REST_FOREARMS {
        let Some(&start) = joint(source, bone) else { continue };
        let ends = SEGMENTS.iter().find(|(name, _)| name == bone).map_or(&[][..], |(_, ends)| *ends);
        if ends.iter().any(|end| joint(source, end).is_some()) || length(sub(start, *rest_start)) >= MIRROR_TOLERANCE {
            continue;
        }
        source.insert(end.to_string(), add(start, sub(*rest_end, *rest_start)));
    }
}

fn bone_fits(source: &HashMap<String, [f64; 3]>, target: &HashMap<String, BindMatrix>) -> HashMap<String, BoneFit> {
    let tips = finger_tips(target);
    let target: HashMap<String, [f64; 3]> = target.iter().map(|(name, world)| (name.clone(), translation(world))).chain(tips).collect();
    let mut fits = HashMap::new();
    // Finger phalanges are segments too (knuckle -> next knuckle), so a straight glove finger follows FO4's finger
    // direction.
    let mut segments: Vec<(String, Vec<String>)> = SEGMENTS.iter().map(|(bone, ends)| (bone.to_string(), ends.iter().map(|e| e.to_string()).collect())).collect();
    for side in ["larm", "rarm"] {
        // The palm reaches from the wrist to the knuckles; turned with the forearm only, it misses FO4's bend at the wrist.
        segments.push((format!("{side}_hand"), vec![format!("{side}_finger31")]));
        for finger in 1..=5 {
            segments.push((format!("{side}_finger{finger}1"), vec![format!("{side}_finger{finger}2")]));
            segments.push((format!("{side}_finger{finger}2"), vec![format!("{side}_finger{finger}3")]));
            segments.push((format!("{side}_finger{finger}3"), vec![format!("{side}_finger{finger}{TIP}")]));
        }
    }
    for name in segments.iter().map(|(bone, _)| bone.as_str()) {
        let (Some(&source_joint), Some(&target_joint)) = (joint(source, name), joint(&target, name)) else { continue };
        let segment = segments.iter().find(|(bone, _)| bone == name).and_then(|(_, ends)| {
            let (source_end, target_end) = ends.iter().find_map(|end| Some((*joint(source, end)?, *joint(&target, end)?)))?;
            let source_vec = sub(source_end, source_joint);
            let target_vec = sub(target_end, target_joint);
            let (source_len, target_len) = (length(source_vec), length(target_vec));
            let stretch = target_len / source_len;
            (source_len > 1e-3 && (0.5..=2.0).contains(&stretch)).then(|| {
                let (from, to) = (scale(source_vec, 1.0 / source_len), scale(target_vec, 1.0 / target_len));
                (from, to, rotation_between(from, to), stretch)
            })
        });
        fits.insert(name.to_string(), BoneFit { source_joint, target_joint, segment });
    }
    // A skin without the segment's own bone (an FNV glove weights only ForeTwist and the hand) still lies on the
    // limb: twist -> end gives the source direction, and the segment turns about its end.
    for (bone, ends) in SEGMENTS {
        if fits.contains_key(*bone) {
            continue;
        }
        let Some(&target_start) = joint(&target, bone) else { continue };
        let Some((end, source_end, target_end)) = ends.iter().find_map(|end| Some((*end, *joint(source, end)?, *joint(&target, end)?))) else { continue };
        let Some(&twist) = TWISTS.iter().filter(|(twist, limb)| limb == bone && twist != &end).find_map(|(twist, _)| joint(source, twist)) else { continue };
        let (from, to) = (sub(source_end, twist), sub(target_end, target_start));
        if length(from) < 1e-3 || length(to) < 1e-3 {
            continue;
        }
        let (from, to) = (scale(from, 1.0 / length(from)), scale(to, 1.0 / length(to)));
        fits.insert(bone.to_string(), BoneFit { source_joint: source_end, target_joint: target_end, segment: Some((from, to, rotation_between(from, to), 1.0)) });
    }
    // Skyrim's Toe0 is FO4's Toe1 and the foot -> toe fit holds, but FNV's Toe0 sits near the toe tip; a foot whose
    // toe joint does not correspond stays rigid (`rigid_foot`).
    for foot in ["lleg_foot", "rleg_foot"] {
        let corresponds = |fit: &BoneFit| fit.segment.is_some_and(|(.., stretch)| (FOOT_MATCH..=1.0 / FOOT_MATCH).contains(&stretch));
        if let Some(fit) = fits.get_mut(foot).filter(|fit| !corresponds(fit)) {
            rigid_foot(fit);
        }
    }
    for side in ["larm", "rarm"] {
        let hand = format!("{side}_hand");
        // A hand with no knuckles to turn onto turns with the forearm, or its palm keeps the source wrist angle.
        if let Some((from, to, rotation, _)) = fits.get(&format!("{side}_forearm1")).and_then(|fit| fit.segment) {
            if let Some(fit) = fits.get_mut(&hand).filter(|fit| fit.segment.is_none()) {
                fit.segment = Some((from, to, rotation, 1.0));
            }
        }
        // Each phalanx turns on from the joint it hangs from: turned straight from the source, a finger rolls up to 30
        // degrees about its own length.
        for finger in 1..=5 {
            let mut parent = fits.get(&hand).and_then(|fit| fit.segment);
            for phalanx in 1..=3 {
                let Some(fit) = fits.get_mut(&format!("{side}_finger{finger}{phalanx}")) else { continue };
                fit.segment = match (fit.segment, parent) {
                    (Some((from, to, _, stretch)), Some((_, _, turn, _))) => Some((from, to, mat_mul(&rotation_between(mat_vec(&turn, from), to), &turn), stretch)),
                    (None, Some((from, to, turn, _))) => Some((from, to, turn, 1.0)),
                    (own, None) => own,
                };
                parent = fit.segment;
            }
        }
    }
    fits
}

/// FNV/FO3 model space of raw FaceGen head space: the head's (and every head-gear mesh's) skin
/// transform is a translation of (0, -0.29, -112.84).
pub(crate) const LEGACY_HEAD_ORIGIN: [f64; 3] = [0.0, 0.29, 112.84];

/// The share of each vertex weighted to the head moves the way the NPC's FaceGen face and rigid hats are placed
/// in FO4 (`bake` takes raw head space, whose origin is model-space `origin`, to FO4 model space). The retarget
/// never moves head weights, so a skinned helmet would stay under the converted face. Takes model-space vertices.
pub fn place_legacy_head_share(nif: &mut NifFile, origin: [f64; 3], bake: impl Fn([f64; 3]) -> [f64; 3]) -> usize {
    let mut moved = 0;
    for shape in skinned_shapes(nif) {
        let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
        for vertex in vertices.iter_mut() {
            let NifValue::Struct(fields) = vertex else { continue };
            let (Some(NifValue::Array(weights)), Some(NifValue::Array(indices))) = (fields.get("Bone Weights"), fields.get("Bone Indices")) else { continue };
            let head: f64 = weights
                .iter()
                .zip(indices)
                .filter(|(_, i)| number(Some(i)).and_then(|i| shape.bones.get(i as usize)).is_some_and(|b| b == "head"))
                .filter_map(|(w, _)| number(Some(w)))
                .sum();
            let Some(value) = fields.get_mut("Vertex").filter(|_| head > 0.0) else { continue };
            let Some(p) = point(value) else { continue };
            set_point(value, add(p, scale(sub(bake(sub(p, origin)), p), head.min(1.0))));
            moved += 1;
        }
    }
    moved
}

const FOOT_MATCH: f64 = 0.9;

/// The foot stays rigid, scaled vertically about the ground so the sole stays at z 0 and the ankle
/// lands on the target's.
fn rigid_foot(fit: &mut BoneFit) {
    if fit.source_joint[2] > 1e-3 {
        let up = [0.0, 0.0, 1.0];
        let stretch = (fit.target_joint[2] / fit.source_joint[2]).clamp(0.5, 2.0);
        fit.segment = Some((up, up, [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]], stretch));
    }
}

pub(crate) struct SkinReference {
    worlds: HashMap<String, BindMatrix>,
    parents: HashMap<String, String>,
    neck: Option<Seam>,
    wrists: Vec<Seam>,
    outfit: Option<OutfitReference>,
    head_gear: Option<head_gear::HeadEnvelope>,
    weights: std::sync::OnceLock<body_morph::WeightReference>,
}

struct OutfitReference {
    body: body_conform::ReferenceSurface,
    head: Option<body_conform::ReferenceSurface>,
    feet: [Option<Footprint>; 2],
    forearm: Option<pipboy_sleeve::Forearm>,
}

impl SkinReference {
    pub(crate) fn new(skeleton: &NifFile, body: Option<&NifFile>, head: &[&NifFile], hands: Option<&NifFile>, pipboy: Option<&NifFile>, race_skin: bool) -> Self {
        let worlds = world_by_name(skeleton);
        let neck = body.and_then(|body| neck_seam(body, &worlds));
        // A race skin wears its own hands and replaces the target body.
        let wrists = hands.filter(|_| !race_skin).map_or_else(Vec::new, |hands| wrist_seams(hands, &worlds));
        let outfit = body.filter(|_| !race_skin).map(|body| OutfitReference {
            body: body_conform::ReferenceSurface::new(&[body], &worlds),
            head: (!head.is_empty()).then(|| body_conform::ReferenceSurface::new(head, &worlds)),
            feet: ["l", "r"].map(|side| reference_footprint(body, &worlds, side)),
            forearm: pipboy_sleeve::body_forearm(body, skeleton, pipboy),
        });
        let head_gear = head_gear::HeadEnvelope::new(head, &worlds);
        Self { worlds, parents: parent_names(skeleton), neck, wrists, outfit, head_gear, weights: Default::default() }
    }
}

/// Fits head-only shapes (hat, helmet, mask; power armor helmets follow the frame's head) over the heads
/// converted FO3/FNV NPCs wear ([`head_gear`]).
pub(crate) fn fit_head_gear(nif: &mut NifFile, reference: &SkinReference) -> HeadGearFit {
    let Some(envelope) = &reference.head_gear else { return HeadGearFit::default() };
    let drawn = crate::skin::first_person::reachable_from_root(nif);
    let shapes: Vec<SkinnedShape> = skinned_shapes(nif)
        .into_iter()
        .filter(|shape| {
            let majors: Vec<String> = shape.bones.iter().filter_map(|bone| major_joint(bone, &reference.parents)).collect();
            drawn.contains(&shape.shape) && !majors.is_empty() && majors.iter().all(|major| HEAD_BONES.contains(&major.as_str()))
        })
        .collect();
    if shapes.is_empty() {
        return HeadGearFit::default();
    }
    head_gear::fit(nif, &shapes, envelope)
}

/// Moves every body-skin vertex onto the target skeleton's proportions. Vertices stay in model space (the
/// rebind's `world @ bind == I` contract). Shapes weighted only to head bones are skipped; with `power_armor`
/// the target is the power armor skeleton, so the torso and head follow its trunk and head too.
#[allow(clippy::too_many_arguments)]
pub fn retarget_skin_to_skeleton(nif: &mut NifFile, skeleton: &NifFile, body: Option<&NifFile>, head: &[&NifFile], hands: Option<&NifFile>, pipboy: Option<&NifFile>, race_skin: bool, power_armor: bool) -> RetargetReport {
    let reference = SkinReference::new(skeleton, body, head, hands, pipboy, race_skin);
    retarget_with_reference(nif, &reference, power_armor)
}

pub(crate) fn retarget_with_reference(nif: &mut NifFile, reference: &SkinReference, power_armor: bool) -> RetargetReport {
    let shapes = skinned_shapes(nif);
    let mut source = source_joints(nif, &shapes);
    // Drawn shapes only: unlinked meat caps and the PipBoyOn twin are not layers anyone sees.
    let drawn = crate::skin::first_person::reachable_from_root(nif);
    let seamed: Vec<_> = shapes.iter().filter(|shape| drawn.contains(&shape.shape)).cloned().collect();
    body_morph::weld_seam_weights(nif, &seamed, &reference.parents);
    body_morph::settle_stray_weights(nif, &seamed, &reference.parents);
    let shapes = skinned_shapes(nif);
    let under_skin = if reference.outfit.is_some() {
        let shown: Vec<_> = shapes.iter().filter(|shape| drawn.contains(&shape.shape)).cloned().collect();
        layers::drop_cloth_under_skin(nif, &shown, reference.neck.as_ref().map_or(&[], |seam| &seam.points))
    } else {
        HashSet::new()
    };
    let layered: Vec<_> = shapes.iter().filter(|shape| drawn.contains(&shape.shape) && !is_skin_textured(nif, shape)).cloned().collect();
    let (layer_pins, fold_pins) = if reference.outfit.is_some() { (layers::pin_layers(nif, &layered), layers::pin_folds(nif, &layered)) } else { Default::default() };
    let mut retargeted = Vec::new();
    mirror_missing_segment_joints(&mut source);
    fill_legacy_rest_forearm_ends(&mut source);
    if power_armor {
        power_armor::pin_legacy_collarbones(&mut source);
    }
    let mut fits = bone_fits(&source, &reference.worlds);
    if power_armor {
        power_armor::add_trunk_and_head_fits(&mut fits, &reference.worlds);
        power_armor::keep_feet_level(&mut fits);
    }
    let mut report = RetargetReport::default();
    for shape in shapes {
        let majors: Vec<Option<String>> = shape.bones.iter().map(|bone| major_joint(bone, &reference.parents)).collect();
        if !power_armor && !majors.iter().flatten().any(|major| !HEAD_BONES.contains(&major.as_str())) {
            continue;
        }
        let fit_of: Vec<Option<BoneFit>> = majors
            .iter()
            .map(|major| match power_armor {
                true => power_armor::fit_for(major.as_deref(), &fits),
                false => major.as_ref().filter(|m| !HEAD_BONES.contains(&m.as_str())).and_then(|m| fits.get(m).copied()),
            })
            .collect();
        let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
        for vertex in vertices.iter_mut() {
            let NifValue::Struct(fields) = vertex else { continue };
            let (Some(NifValue::Array(weights)), Some(NifValue::Array(indices))) = (fields.get("Bone Weights"), fields.get("Bone Indices")) else {
                continue;
            };
            let Some(p) = fields.get("Vertex").and_then(point) else { continue };
            let mut moved = [0.0; 3];
            let mut total = 0.0;
            let mut blend = Vec::new();
            for (weight, index) in weights.iter().zip(indices) {
                let (Some(weight), Some(index)) = (number(Some(weight)), number(Some(index))) else { continue };
                if weight <= 0.0 {
                    continue;
                }
                let fit = fit_of.get(index as usize).copied().flatten();
                let target = fit.map_or(p, |fit| fit.apply(p));
                blend.push((fit.unwrap_or(BoneFit { source_joint: [0.0; 3], target_joint: [0.0; 3], segment: None }), weight));
                moved = add(moved, scale(target, weight));
                total += weight;
            }
            if total <= 0.0 {
                continue;
            }
            let moved = scale(moved, 1.0 / total);
            report.max_shift = report.max_shift.max(length(sub(moved, p)));
            if let Some(value) = fields.get_mut("Vertex") {
                set_point(value, moved);
            }
            turn_frame(fields, &blend);
            report.vertices += 1;
        }
        report.shapes += 1;
        retargeted.push(shape);
    }
    let (skin, cloth): (Vec<_>, Vec<_>) = retargeted.iter().cloned().partition(|shape| is_skin_textured(nif, shape));
    let mut skin_covers = Vec::new();
    let mut before_conform = HashMap::new();
    if reference.outfit.is_some() && !skin.is_empty() {
        skin_covers = layers::pin_covers(nif, &retargeted, layers::LOOSE_REACH);
        let lining: HashSet<(usize, usize)> = under_skin.iter().flat_map(|&(shape, t)| t.map(|v| (shape, v))).collect();
        skin_covers.retain(|cover| lining.contains(&cover.vertex()) && skin.iter().any(|s| s.shape == cover.over()));
        before_conform = layers::positions(nif, &cloth);
    }
    // A race-skin body replaces the FO4 body rather than covering it, so it is not conformed to it.
    if let Some(outfit) = &reference.outfit {
        fit_feet(nif, &retargeted, &outfit.feet);
        // Trousers in one mesh with the coat over them: FO4's wider hips push them out through the coat, so they are
        // pushed back under it. Under its own shape only from the waist down (higher, a shirt collar's folds would
        // move a bandana); under another shape up to `LOOSE_REACH`.
        let views: HashMap<usize, Vec<VertexView>> = cloth.iter().map(|s| (s.shape, vertex_views(nif, s.shape))).collect();
        let mut covers = layers::pin_covers(nif, &cloth, layers::LOOSE_REACH);
        covers.retain(|cover| {
            let (shape, vertex) = cover.vertex();
            let names = cloth.iter().find(|s| s.shape == shape).map(|s| &s.bones);
            !cover.under_own_shape() || views.get(&shape).and_then(|v| v.get(vertex)).zip(names).is_some_and(|(view, names)| lower_body_share(&view.bones, names) >= 0.5)
        });
        let before = layers::positions(nif, &cloth);
        report.conformed_vertices = body_conform::conform_to_body(nif, &cloth, &outfit.body, body_conform::CLEARANCE);
        report.conformed_vertices += layers::keep_covered(nif, &cloth, &covers, &before);
        // The bare skin an outfit embeds lies on the body itself, under the cloth's clearance. Left at its source girth, it
        // stands off the armholes and neckline of the cloth that was pushed out.
        report.conformed_vertices += body_conform::conform_to_body(nif, &skin, &outfit.body, 0.0);
    }
    if let Some(seam) = &reference.neck {
        // Where an outfit's bare skin closes the neck itself, the necklines, straps and collars over it have no gap to close:
        // welded too, they slide up over the bare chest.
        let bare: usize = skin.iter().map(|shape| snap_ring(nif, shape, seam, true, NECK_LOOP_MAX_MEAN, |_| true).unwrap_or(0)).sum();
        report.neck_vertices += bare;
        if bare == 0 || reference.outfit.is_none() {
            for shape in &cloth {
                report.neck_vertices += snap_neck_ring(nif, shape, seam);
            }
        }
    }
    let mut on_seams = reference.neck.as_ref().map_or_else(Vec::new, |seam| seam_vertices(nif, &retargeted, seam));
    // A model with its own hands (gauntlets, Skyrim's bandit gloves with their bare hand) meets those, not the target's.
    let own_hands = retargeted.iter().any(|shape| vertex_views(nif, shape.shape).iter().any(|v| v.bones.iter().any(|&(bone, _)| shape.bones.get(bone).is_some_and(|name| is_finger(name)))));
    for shape in retargeted.iter().filter(|_| !own_hands) {
        for wrist in &reference.wrists {
            report.wrist_vertices += snap_wrist_ring(nif, shape, wrist);
        }
    }
    on_seams.extend(reference.wrists.iter().flat_map(|seam| seam_vertices(nif, &skin, seam)));
    // After the weld, so a collar raised over the seam is kept out of the head's neck.
    if let Some(head) = reference.outfit.as_ref().and_then(|outfit| outfit.head.as_ref()) {
        let mut covers = layers::pin_covers(nif, &layered, layers::LAYER_REACH);
        covers.retain(|cover| !cover.under_own_shape());
        let before = layers::positions(nif, &layered);
        report.conformed_vertices += body_conform::conform_to_head(nif, &retargeted, head);
        report.conformed_vertices += layers::keep_covered(nif, &layered, &covers, &before);
    }
    if reference.outfit.is_some() {
        report.conformed_vertices += layers::keep_covered(nif, &cloth, &skin_covers, &before_conform);
        report.conformed_vertices += body_conform::tuck_skin_behind_cloth(nif, &skin, &cloth, &under_skin);
    }
    report.conformed_vertices += layers::restore_layers(nif, &layered, &layer_pins, &fold_pins);
    // The head conform pushes the welded ring off the neck it meets, and the coat's lining shows through the gap.
    for (shape, vertex, position) in on_seams {
        let Some(NifValue::Array(vertices)) = nif.blocks[shape].fields.get_mut("Vertex Data") else { continue };
        let Some(NifValue::Struct(fields)) = vertices.get_mut(vertex) else { continue };
        if let Some(value) = fields.get_mut("Vertex") {
            set_point(value, position);
        }
    }
    // Skyrim's bare hand (in cuffs, in the bandit gloves) begins where its bare forearms end, and those were welded to the wrist above.
    // Last, or the layers put the part under a cuff back.
    for shape in &retargeted {
        if own_hands && is_skyrim_bare_hand(nif, shape) {
            for wrist in &reference.wrists {
                report.wrist_vertices += snap_wrist_ring(nif, shape, wrist);
            }
        }
    }
    // Head gear too, which the retarget above leaves alone; before the sleeves, which cut the left arm further.
    for shape in skinned_shapes(nif) {
        body_part_segments::split_by_body_part(nif, &shape);
    }
    // A naked race-skin body has no 60/160 sleeve, like vanilla malebody.nif.
    if let Some(forearm) = reference.outfit.as_ref().and_then(|outfit| outfit.forearm.as_ref()) {
        let worn: Vec<_> = retargeted.iter().filter(|shape| drawn.contains(&shape.shape)).cloned().collect();
        pipboy_sleeve::smooth_shape_seams(nif, &worn, forearm);
        let sleeve_seam = pipboy_sleeve::sleeve_seam(nif, &retargeted, forearm);
        for shape in &retargeted {
            report.pipboy_sleeve_triangles += pipboy_sleeve::add_pipboy_sleeve(nif, shape, forearm, &sleeve_seam);
        }
    }
    report
}

fn foot_share(bones: &[(usize, f64)], names: &[String], side: &str) -> f64 {
    bones
        .iter()
        .filter(|(b, _)| names.get(*b).is_some_and(|n| n.to_ascii_lowercase().strip_prefix(side).is_some_and(|rest| rest.starts_with("leg_foot") || rest.starts_with("leg_toe"))))
        .map(|(_, w)| w)
        .sum()
}

/// Share of a vertex's weight on the pelvis, legs, buttocks and lower spine; a waistband hangs mostly from the
/// last three.
fn lower_body_share(bones: &[(usize, f64)], names: &[String]) -> f64 {
    bones.iter().filter(|(b, _)| names.get(*b).is_some_and(|n| ["pelvis", "lleg", "rleg", "lbuttfat", "rbuttfat", "spine1", "belly"].iter().any(|p| n.to_ascii_lowercase().starts_with(p)))).map(|(_, w)| w).sum()
}

type Footprint = ([f64; 2], [f64; 2]);

fn ground_box(points: impl Iterator<Item = [f64; 3]>) -> Option<Footprint> {
    points.fold(None, |acc, p| {
        let (lo, hi) = acc.unwrap_or(([p[0], p[1]], [p[0], p[1]]));
        Some(([lo[0].min(p[0]), lo[1].min(p[1])], [hi[0].max(p[0]), hi[1].max(p[1])]))
    })
}

fn reference_footprint(body: &NifFile, worlds: &HashMap<String, BindMatrix>, side: &str) -> Option<Footprint> {
    ground_box(skinned_shapes(body).iter().flat_map(|shape| {
        let views = vertex_views(body, shape.shape);
        posed_vertices(body, shape, worlds).into_iter().zip(views).filter(|(_, v)| foot_share(&v.bones, &shape.bones, side) > 0.5).filter_map(|(p, _)| p).collect::<Vec<_>>()
    }))
}

/// Source feet are smaller than FO4's, so a boot fitted at its joints looks small. Each side's foot-weighted
/// cloth is scaled and moved in the ground plane to the FO4 bare foot's footprint, blended by foot weight (the
/// shaft eases into the calf).
fn fit_feet(nif: &mut NifFile, shapes: &[SkinnedShape], targets: &[Option<Footprint>; 2]) {
    for (side, &target) in ["l", "r"].into_iter().zip(targets) {
        let cloth = ground_box(shapes.iter().flat_map(|shape| {
            vertex_views(nif, shape.shape).into_iter().filter(|v| foot_share(&v.bones, &shape.bones, side) > 0.5).map(|v| v.position).collect::<Vec<_>>()
        }));
        let (Some((t_lo, t_hi)), Some((c_lo, c_hi))) = (target, cloth) else { continue };
        let fit = |k: usize| {
            let (t, c) = (t_hi[k] - t_lo[k], c_hi[k] - c_lo[k]);
            let s = if c > 1e-3 { (t / c).clamp(0.8, 1.35) } else { 1.0 };
            (s, (c_lo[k] + c_hi[k]) / 2.0, (t_lo[k] + t_hi[k]) / 2.0)
        };
        let axes = [fit(0), fit(1)];
        for shape in shapes {
            let views = vertex_views(nif, shape.shape);
            let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { continue };
            for (vertex, view) in vertices.iter_mut().zip(&views) {
                let share = foot_share(&view.bones, &shape.bones, side).min(1.0);
                let NifValue::Struct(fields) = vertex else { continue };
                if share <= 0.0 {
                    continue;
                }
                let mut p = view.position;
                for (k, &(s, from, to)) in axes.iter().enumerate() {
                    p[k] += share * (to + s * (p[k] - from) - p[k]);
                }
                if let Some(value) = fields.get_mut("Vertex") {
                    set_point(value, p);
                }
            }
        }
    }
}

/// An opening of the target body an outfit's matching opening is welded to (the neck, or a hand's wrist):
/// model-space points in ring order and each point's skin weights by bone name.
#[derive(Debug, Clone, PartialEq)]
struct Seam {
    points: Vec<[f64; 3]>,
    weights: Vec<Vec<(String, f64)>>,
    /// Two unit axes across the opening; the ring is ordered and cut into sectors in their plane, and
    /// their cross product points out of the limb.
    plane: [[f64; 3]; 2],
}

const HORIZONTAL: [[f64; 3]; 2] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];

const NECK_SEAM_RADIUS: f64 = 12.0;
const NECK_LOOP_MAX_MEAN: f64 = 5.0;
/// How much further than the nearest edge point beside it a patch's neck side runs off the seam.
const PATCH_RIM: f64 = 1.5;
/// Vertices this far from the snapped loop follow it partly (smoothstep), so the collar or sleeve is not sheared.
const NECK_FALLOFF: f64 = 6.0;
/// Cloth standing this far over a neck ring's vertex, this close beside it, is a collar with the ring as its lining's lower edge.
const LINING_RISE: f64 = 1.0;
const LINING_REACH: f64 = 3.0;
/// The hands' wrist opening: their open-edge vertices this close to the hand joint (FO4's sits ~3.6 away).
const WRIST_SEAM_RADIUS: f64 = 6.0;
/// Skyrim sleeves end ~2 short of FO4's wrist; a loop averaging further off is a sleeve or bracer not meant to
/// meet the hand.
const WRIST_LOOP_MAX_MEAN: f64 = 3.0;
/// A sleeve opening is welded to the wrist only when it is about as wide as the wrist: a loose cuff pulled onto
/// the skin would be pinched.
const WRIST_RADIUS_TOLERANCE: f64 = 1.25;

fn transform(m: &BindMatrix, p: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|r| m[r][0] * p[0] + m[r][1] * p[1] + m[r][2] * p[2] + m[r][3])
}

fn triangles(shape: &crate::model::NifBlock) -> Vec<[usize; 3]> {
    let Some(NifValue::Array(tris)) = shape.get_field("Triangles") else { return Vec::new() };
    tris.iter()
        .filter_map(|tri| match tri {
            NifValue::Struct(f) => Some([number(f.get("v1"))? as usize, number(f.get("v2"))? as usize, number(f.get("v3"))? as usize]),
            _ => None,
        })
        .collect()
}

fn open_edges(tris: &[[usize; 3]]) -> Vec<(usize, usize)> {
    let mut count: HashMap<(usize, usize), usize> = HashMap::new();
    for t in tris {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            *count.entry((a.min(b), a.max(b))).or_default() += 1;
        }
    }
    count.into_iter().filter(|(_, n)| *n == 1).map(|(e, _)| e).collect()
}

fn open_loops(tris: &[[usize; 3]]) -> Vec<Vec<usize>> {
    let mut adjacent: HashMap<usize, Vec<usize>> = HashMap::new();
    for (a, b) in open_edges(tris) {
        adjacent.entry(a).or_default().push(b);
        adjacent.entry(b).or_default().push(a);
    }
    let mut seen = HashSet::new();
    let mut loops = Vec::new();
    let mut starts: Vec<usize> = adjacent.keys().copied().collect();
    starts.sort_unstable();
    for start in starts {
        if !seen.insert(start) {
            continue;
        }
        let mut members = vec![start];
        let mut pending = vec![start];
        while let Some(v) = pending.pop() {
            for &n in &adjacent[&v] {
                if seen.insert(n) {
                    members.push(n);
                    pending.push(n);
                }
            }
        }
        loops.push(members);
    }
    loops
}

/// Triangles re-indexed onto one id per position: UV seams split vertices, which would make every
/// seam an open edge.
fn welded(tris: &[[usize; 3]], positions: &[[f64; 3]]) -> (Vec<[usize; 3]>, Vec<usize>) {
    let mut first: HashMap<[i64; 3], usize> = HashMap::new();
    let canon: Vec<usize> = positions.iter().enumerate().map(|(i, p)| *first.entry(p.map(|c| (c * 1000.0).round() as i64)).or_insert(i)).collect();
    (tris.iter().map(|t| t.map(|v| canon.get(v).copied().unwrap_or(v))).collect(), canon)
}

struct VertexView {
    position: [f64; 3],
    bones: Vec<(usize, f64)>,
}

fn vertex_views(nif: &NifFile, shape: usize) -> Vec<VertexView> {
    let Some(NifValue::Array(vertices)) = nif.blocks[shape].get_field("Vertex Data") else { return Vec::new() };
    vertices
        .iter()
        .map(|vertex| {
            let NifValue::Struct(f) = vertex else { return VertexView { position: [0.0; 3], bones: Vec::new() } };
            let position = f.get("Vertex").and_then(point).unwrap_or([0.0; 3]);
            let bones = match (f.get("Bone Weights"), f.get("Bone Indices")) {
                (Some(NifValue::Array(w)), Some(NifValue::Array(i))) => {
                    w.iter().zip(i).filter_map(|(w, i)| Some((number(Some(i))? as usize, number(Some(w))?))).filter(|(_, w)| *w > 0.0).collect()
                }
                _ => Vec::new(),
            };
            VertexView { position, bones }
        })
        .collect()
}

/// The body's vertices posed on the skeleton (its vertex data is not in model space), `None` where
/// no weighted bone is in the skeleton.
fn posed_vertices(body: &NifFile, shape: &SkinnedShape, worlds: &HashMap<String, BindMatrix>) -> Vec<Option<[f64; 3]>> {
    let Some(NifValue::Array(list)) = bone_data_id(body, shape.shape).and_then(|id| body.blocks[id].get_field("Bone List")) else { return Vec::new() };
    let skins: Vec<Option<BindMatrix>> =
        shape.bones.iter().zip(list).map(|(name, entry)| Some(mat4_mul(worlds.get(name)?, &bind_matrix(entry)?))).collect();
    vertex_views(body, shape.shape)
        .iter()
        .map(|v| {
            let (mut sum, mut total) = ([0.0; 3], 0.0);
            for &(bone, weight) in &v.bones {
                if let Some(Some(m)) = skins.get(bone) {
                    sum = add(sum, scale(transform(m, v.position), weight));
                    total += weight;
                }
            }
            (total > 0.0).then(|| scale(sum, 1.0 / total))
        })
        .collect()
}

pub(crate) struct BodyWeight {
    pub bone: String,
    /// `bone`, or the animated bone a `_skin` helper hangs from.
    pub core: String,
    pub weight: f64,
}

/// [`posed_body_weights`] with the `_skin` helpers HumanRace scales by NPC weight folded into the bone they hang from.
pub(crate) fn posed_body_core_weights(body: &NifFile, skeleton: &NifFile) -> Vec<([f64; 3], Vec<(String, f64)>)> {
    posed_body_weights(body, skeleton)
        .into_iter()
        .map(|(position, weights)| (position, weights.into_iter().map(|w| (w.core, w.weight)).collect()))
        .collect()
}

/// The body's vertices posed on `skeleton` (model space) with their weights by lowercase bone name.
pub(crate) fn posed_body_weights(body: &NifFile, skeleton: &NifFile) -> Vec<([f64; 3], Vec<BodyWeight>)> {
    let worlds = world_by_name(skeleton);
    let parents = parent_names(skeleton);
    let core = |bone: &str| {
        let mut core = bone;
        while let Some(parent) = core.ends_with("_skin").then(|| parents.get(core)).flatten() {
            core = parent;
        }
        core.to_string()
    };
    skinned_shapes(body)
        .iter()
        .flat_map(|shape| {
            let views = vertex_views(body, shape.shape);
            posed_vertices(body, shape, &worlds)
                .into_iter()
                .zip(views)
                .filter_map(|(position, view)| {
                    let weights = view.bones.iter().filter_map(|&(bone, weight)| { let bone = shape.bones.get(bone)?; Some(BodyWeight { bone: bone.clone(), core: core(bone), weight }) }).collect();
                    Some((position?, weights))
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

fn neck_seam(body: &NifFile, worlds: &HashMap<String, BindMatrix>) -> Option<Seam> {
    seam_near(body, worlds, translation(joint(worlds, "neck")?), NECK_SEAM_RADIUS, HORIZONTAL)
}

fn wrist_seams(hands: &NifFile, worlds: &HashMap<String, BindMatrix>) -> Vec<Seam> {
    ["larm", "rarm"]
        .iter()
        .filter_map(|side| {
            let hand = translation(joint(worlds, &format!("{side}_hand"))?);
            let elbow = translation(joint(worlds, &format!("{side}_forearm1"))?);
            seam_near(hands, worlds, hand, WRIST_SEAM_RADIUS, across(sub(hand, elbow)))
        })
        .collect()
}

/// Two unit axes perpendicular to `axis`, ordered so their cross product is `axis`.
fn across(axis: [f64; 3]) -> [[f64; 3]; 2] {
    let axis = scale(axis, 1.0 / length(axis).max(1e-12));
    let helper = if axis[2].abs() < 0.9 { [0.0, 0.0, 1.0] } else { [1.0, 0.0, 0.0] };
    let u = cross(helper, axis);
    let u = scale(u, 1.0 / length(u));
    [u, cross(axis, u)]
}

/// The mesh shape with the most open-edge vertices within `radius` of `at`, posed on the skeleton.
fn seam_near(mesh: &NifFile, worlds: &HashMap<String, BindMatrix>, at: [f64; 3], radius: f64, plane: [[f64; 3]; 2]) -> Option<Seam> {
    let mut best: Option<Seam> = None;
    for shape in skinned_shapes(mesh) {
        let views = vertex_views(mesh, shape.shape);
        let posed_all = posed_vertices(mesh, &shape, worlds);
        let posed = |v: usize| posed_all.get(v).copied().flatten();
        // Welded first: FO4's hands split their UVs up the hand, and those open edges put the wrist seam 2.5 into the hand.
        let positions: Vec<[f64; 3]> = (0..views.len()).map(|v| posed(v).unwrap_or([f64::MAX; 3])).collect();
        let mut ring: Vec<([f64; 3], Vec<(String, f64)>)> = open_edges(&welded(&triangles(&mesh.blocks[shape.shape]), &positions).0)
            .into_iter()
            .flat_map(|(a, b)| [a, b])
            .collect::<HashSet<_>>()
            .into_iter()
            .filter_map(|v| {
                let view = views.get(v)?;
                let p = posed(v)?;
                (length(sub(p, at)) < radius).then(|| (p, view.bones.iter().map(|&(b, w)| (shape.bones[b].clone(), w)).collect()))
            })
            .collect();
        if ring.len() < 3 || best.as_ref().is_some_and(|b| b.points.len() >= ring.len()) {
            continue;
        }
        let centre = scale(ring.iter().fold([0.0; 3], |acc, (p, _)| add(acc, *p)), 1.0 / ring.len() as f64);
        ring.sort_by(|(a, _), (b, _)| angle(*a, centre, &plane).total_cmp(&angle(*b, centre, &plane)));
        let (points, weights) = ring.into_iter().unzip();
        best = Some(Seam { points, weights, plane });
    }
    best
}

fn angle(p: [f64; 3], centre: [f64; 3], plane: &[[f64; 3]; 2]) -> f64 {
    let d = sub(p, centre);
    dot(d, plane[1]).atan2(dot(d, plane[0]))
}

fn closest_on_segment(p: [f64; 3], a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    let ab = sub(b, a);
    let t = (dot(sub(p, a), ab) / dot(ab, ab).max(1e-12)).clamp(0.0, 1.0);
    add(a, scale(ab, t))
}

fn closest_on_seam(p: [f64; 3], seam: &[[f64; 3]]) -> [f64; 3] {
    (0..seam.len())
        .map(|i| closest_on_segment(p, seam[i], seam[(i + 1) % seam.len()]))
        .min_by(|a, b| length(sub(*a, p)).total_cmp(&length(sub(*b, p))))
        .unwrap_or(p)
}

/// `(shape, vertex, position)` of every vertex lying on the seam.
fn seam_vertices(nif: &NifFile, shapes: &[SkinnedShape], seam: &Seam) -> Vec<(usize, usize, [f64; 3])> {
    let on_seam = |p: [f64; 3]| length(sub(closest_on_seam(p, &seam.points), p)) < 1e-3;
    shapes
        .iter()
        .flat_map(|shape| vertex_views(nif, shape.shape).into_iter().enumerate().map(move |(vertex, view)| (shape.shape, vertex, view.position)))
        .filter(|&(_, _, position)| on_seam(position))
        .collect()
}

fn nearest(p: [f64; 3], points: &[[f64; 3]]) -> Option<(usize, f64)> {
    points.iter().enumerate().map(|(i, q)| (i, length(sub(*q, p)))).min_by(|a, b| a.1.total_cmp(&b.1))
}

const COLLAR_SECTORS: usize = 16;
/// The collar should reach this far over the seam, as vanilla collars overlap the head's neck.
const COLLAR_OVERLAP: f64 = 0.5;
/// Collars fall short of the FO4 seam by up to ~2.5; a sector this far under it is lifted fully,
/// twice as far not at all.
const COLLAR_MAX_LIFT: f64 = 3.0;

fn rings_the_neck(sectors: usize) -> bool {
    sectors >= COLLAR_SECTORS * 3 / 4
}

fn sector(p: [f64; 3], centre: [f64; 3], plane: &[[f64; 3]; 2]) -> usize {
    let angle = angle(p, centre, plane) + std::f64::consts::PI;
    ((angle / std::f64::consts::TAU * COLLAR_SECTORS as f64) as usize).min(COLLAR_SECTORS - 1)
}

/// A collar with no open neck edge (folded or turtleneck) cannot be welded: per sector around the neck its top
/// is raised to just over the seam, and the collar below follows with the same falloff.
fn lift_closed_collar(nif: &mut NifFile, shape: usize, views: &[VertexView], seam: &Seam, centre: [f64; 3]) -> usize {
    let sector = |p: [f64; 3], centre: [f64; 3]| sector(p, centre, &HORIZONTAL);
    let horizontal = |p: [f64; 3]| ((p[0] - centre[0]).powi(2) + (p[1] - centre[1]).powi(2)).sqrt();
    let seam_radius = seam.points.iter().map(|p| horizontal(*p)).fold(0.0, f64::max);
    let mut seam_z = [f64::MIN; COLLAR_SECTORS];
    for p in &seam.points {
        let s = sector(*p, centre);
        seam_z[s] = seam_z[s].max(p[2]);
    }
    let in_band = |p: [f64; 3]| horizontal(p) < seam_radius + NECK_FALLOFF && (centre[2] - 2.0 * NECK_FALLOFF..centre[2] + NECK_FALLOFF).contains(&p[2]);
    let mut rim_z = [f64::MIN; COLLAR_SECTORS];
    for v in views.iter().filter(|v| in_band(v.position)) {
        let s = sector(v.position, centre);
        rim_z[s] = rim_z[s].max(v.position[2]);
    }
    // Only a shape that rings the neck is a collar; arm or shoulder pieces near it are not lifted.
    if !rings_the_neck(rim_z.iter().filter(|z| **z > f64::MIN).count()) {
        return 0;
    }
    // A coarse collar spans a sector with one edge, leaving the sector's top vertex on the cloth under it (a vest
    // back under the seam would be lifted alone into a spike). Only edges running around the neck count.
    let flat = |p: [f64; 3]| [p[0], p[1], centre[2]];
    for t in triangles(&nif.blocks[shape]) {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            let (Some(a), Some(b)) = (views.get(a).map(|v| v.position), views.get(b).map(|v| v.position)) else { continue };
            if !in_band(a) || !in_band(b) || horizontal(closest_on_segment(centre, flat(a), flat(b))) < seam_radius / 2.0 {
                continue;
            }
            let (sa, sb) = (sector(a, centre), sector(b, centre));
            let steps = (sb + COLLAR_SECTORS - sa) % COLLAR_SECTORS;
            let (from, span) = if steps <= COLLAR_SECTORS / 2 { (sa, steps) } else { (sb, COLLAR_SECTORS - steps) };
            for s in (1..span).map(|k| (from + k) % COLLAR_SECTORS) {
                if rim_z[s] > f64::MIN {
                    rim_z[s] = rim_z[s].max(a[2].min(b[2]));
                }
            }
        }
    }
    // A sector whose top sits far under the seam is a scooped opening (tank top back, V front), not a collar short
    // of the neck: lifting it would pull a flap of the back panel up.
    let reach = |lift: f64| {
        let t = ((2.0 * COLLAR_MAX_LIFT - lift) / COLLAR_MAX_LIFT).clamp(0.0, 1.0);
        lift * t * t * (3.0 - 2.0 * t)
    };
    let lift: Vec<f64> = (0..COLLAR_SECTORS)
        .map(|s| if seam_z[s] > f64::MIN && rim_z[s] > f64::MIN { reach((seam_z[s] + COLLAR_OVERLAP - rim_z[s]).max(0.0)) } else { 0.0 })
        .collect();
    if lift.iter().all(|l| *l <= 0.0) {
        return 0;
    }
    let Some(NifValue::Array(vertices)) = nif.blocks[shape].fields.get_mut("Vertex Data") else { return 0 };
    let mut moved = 0;
    for (vertex, view) in vertices.iter_mut().zip(views) {
        let p = view.position;
        let s = sector(p, centre);
        if !in_band(p) || lift[s] <= 0.0 {
            continue;
        }
        let below = rim_z[s] - p[2];
        if below >= NECK_FALLOFF {
            continue;
        }
        let t = 1.0 - below.max(0.0) / NECK_FALLOFF;
        let NifValue::Struct(fields) = vertex else { continue };
        if let Some(value) = fields.get_mut("Vertex") {
            set_point(value, [p[0], p[1], p[2] + lift[s] * t * t * (3.0 - 2.0 * t)]);
            moved += 1;
        }
    }
    moved
}

/// The neck edge of the FO4 body a converted head has to end on.
pub struct BodyNeck(Seam);

/// Height over the seam up to which a head's neck is drawn onto it.
const NECK_JOIN: f64 = 5.0;

impl BodyNeck {
    pub fn read(body: &NifFile, skeleton: &NifFile) -> Option<Self> {
        neck_seam(body, &world_by_name(skeleton)).map(Self)
    }

    /// The seam's point and weights in `p`'s direction from the seam's centre, and `p`'s distance over the seam's there.
    fn towards(&self, p: [f64; 3]) -> ([f64; 3], Vec<(String, f64)>, f64) {
        let Seam { points, weights, plane } = &self.0;
        let centre = centre_of(points);
        let at = angle(p, centre, plane);
        let n = points.len();
        let hi = points.iter().position(|q| angle(*q, centre, plane) > at).unwrap_or(0);
        let lo = (hi + n - 1) % n;
        let from = angle(points[lo], centre, plane);
        let span = (angle(points[hi], centre, plane) - from).rem_euclid(std::f64::consts::TAU);
        let t = if span > 1e-6 { ((at - from).rem_euclid(std::f64::consts::TAU) / span).clamp(0.0, 1.0) } else { 0.0 };
        let point = add(scale(points[lo], 1.0 - t), scale(points[hi], t));
        let mut mixed: Vec<(String, f64)> = Vec::new();
        for (side, share) in [(lo, 1.0 - t), (hi, t)] {
            for (bone, weight) in &weights[side] {
                add_weight(&mut mixed, bone, weight * share);
            }
        }
        let radius = |q: [f64; 3]| (q[0] - centre[0]).hypot(q[1] - centre[1]);
        (point, mixed, radius(p) / radius(point).max(1e-6))
    }
}

fn add_weight(weights: &mut Vec<(String, f64)>, bone: &str, weight: f64) {
    match weights.iter_mut().find(|(name, _)| name == bone) {
        Some((_, value)) => *value += weight,
        None => weights.push((bone.to_string(), weight)),
    }
}

/// Ends a converted head on the FO4 body's neck edge, on the same bones, as FO4's own heads do. Starfield's necks run on down
/// the chest and out over the shoulders: all of that folds onto the edge. Returns the vertices moved.
pub fn join_neck(nif: &mut NifFile, shape: usize, neck: &BodyNeck) -> Result<usize, String> {
    let skinned = skinned_shapes(nif).into_iter().find(|s| s.shape == shape).ok_or("head has no skin")?;
    let views = vertex_views(nif, shape);
    let mut bones = skinned.bones.clone();
    let mut joined: Vec<Option<([f64; 3], Vec<(usize, f64)>)>> = Vec::with_capacity(views.len());
    for view in &views {
        let head: f64 = view.bones.iter().filter(|(b, _)| skinned.bones[*b].starts_with("head")).map(|(_, w)| w).sum();
        let (point, weights, reach) = neck.towards(view.position);
        let rise = view.position[2] - point[2];
        let near = 1.0 - (rise / NECK_JOIN).clamp(0.0, 1.0);
        // Out over the shoulders the neck is past the edge however high it lies.
        let past = ((reach - 0.85) / 0.15).clamp(0.0, 1.0) * (near * 3.0).min(1.0);
        // The chin and jaw stay.
        let share = near.powi(2).max(past) * (1.0 - head / 0.3).max(0.0);
        if share <= 0.0 {
            joined.push(None);
            continue;
        }
        let mut mixed: Vec<(String, f64)> = Vec::new();
        for (bone, weight) in &view.bones {
            add_weight(&mut mixed, &skinned.bones[*bone], weight * (1.0 - share));
        }
        for (bone, weight) in &weights {
            add_weight(&mut mixed, bone, weight * share);
        }
        mixed.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        mixed.truncate(4);
        let total: f64 = mixed.iter().map(|(_, w)| w).sum();
        let slots = mixed
            .into_iter()
            .map(|(bone, weight)| {
                let index = bones.iter().position(|b| *b == bone).unwrap_or_else(|| {
                    bones.push(bone);
                    bones.len() - 1
                });
                (index, weight / total)
            })
            .collect();
        joined.push(Some((add(view.position, scale(sub(point, view.position), share)), slots)));
    }
    add_skin_bones(nif, shape, &bones[skinned.bones.len()..])?;
    let Some(NifValue::Array(vertices)) = nif.blocks[shape].fields.get_mut("Vertex Data") else { return Err("head has no vertices".into()) };
    let mut moved = 0;
    for (vertex, joined) in vertices.iter_mut().zip(joined) {
        let (NifValue::Struct(fields), Some((position, slots))) = (vertex, joined) else { continue };
        if let Some(value) = fields.get_mut("Vertex") {
            set_point(value, position);
        }
        for (field, pick) in [("Bone Weights", true), ("Bone Indices", false)] {
            let Some(NifValue::Array(values)) = fields.get_mut(field) else { return Err(format!("head vertex has no {field}")) };
            for (i, value) in values.iter_mut().enumerate() {
                let (bone, weight) = slots.get(i).copied().unwrap_or((0, 0.0));
                *value = match value {
                    NifValue::UInt(_) => NifValue::UInt(bone as u64),
                    NifValue::Int(_) => NifValue::Int(bone as i64),
                    _ => NifValue::Float(if pick { weight } else { bone as f64 }),
                };
            }
        }
        moved += 1;
    }
    Ok(moved)
}

/// Binds the shape's skin to more of the NIF's own nodes, by lowercase name.
fn add_skin_bones(nif: &mut NifFile, shape: usize, bones: &[String]) -> Result<(), String> {
    let id = |value: Option<&NifValue>| match value {
        Some(NifValue::Ref(id)) if *id >= 0 => Ok(*id as usize),
        _ => Err("head skin is incomplete".to_string()),
    };
    let instance = id(nif.blocks[shape].get_field("Skin"))?;
    let data = id(nif.blocks[instance].get_field("Data"))?;
    let worlds = world_by_name(nif);
    for bone in bones {
        let node = nif
            .blocks
            .iter()
            .position(|b| b.type_name == "NiNode" && matches!(b.get_field("Name"), Some(NifValue::String(n)) if n.trim_end_matches('\0').eq_ignore_ascii_case(bone)))
            .ok_or_else(|| format!("head has no {bone} node"))?;
        let bind = worlds.get(bone).and_then(mat4_affine_inverse).ok_or_else(|| format!("{bone} has no bind"))?;
        let mut entry = NifBlock::new(0, "NiNode");
        set_local(&mut entry, &bind);
        entry.set_field("Scale", NifValue::Float(1.0));
        let sphere = [("Center".to_string(), NifValue::Vec3([0.0; 3])), ("Radius".to_string(), NifValue::Float(NECK_SEAM_RADIUS))];
        entry.set_field("Bounding Sphere", NifValue::Struct(sphere.into_iter().collect()));
        for (block, list, count, value) in [(instance, "Bones", "Num Bones", NifValue::Ref(node as i32)), (data, "Bone List", "Num Bones", NifValue::Struct(entry.fields))] {
            let Some(NifValue::Array(values)) = nif.blocks[block].fields.get_mut(list) else { return Err(format!("head skin has no {list}")) };
            values.push(value);
            let n = values.len() as u64;
            nif.blocks[block].set_field(count, NifValue::UInt(n));
        }
    }
    Ok(())
}

/// Welds the shape's neck opening to the target body's neck seam, as vanilla FO4 bodies meet the head; a collar
/// with no open neck edge is lifted instead.
fn snap_neck_ring(nif: &mut NifFile, shape: &SkinnedShape, seam: &Seam) -> usize {
    snap_ring(nif, shape, seam, true, NECK_LOOP_MAX_MEAN, |_| true).unwrap_or_else(|| {
        let views = vertex_views(nif, shape.shape);
        lift_closed_collar(nif, shape.shape, &views, seam, centre_of(&seam.points))
    })
}

/// Welds the shape's sleeve opening to a hand's wrist seam, as FO4's body meets its hands: Skyrim sleeves stop
/// ~2 short and leave a see-through band. Only an opening about as wide as the wrist and short of it moves, and any end of a
/// bare forearm: FO3's run on over FO4's hand, where the rim stands off it.
fn snap_wrist_ring(nif: &mut NifFile, shape: &SkinnedShape, seam: &Seam) -> usize {
    let out_of_arm = cross(seam.plane[0], seam.plane[1]);
    let seam_centre = centre_of(&seam.points);
    let seam_radius = ring_radius(&seam.points, seam_centre, &seam.plane);
    let bare = is_skin_textured(nif, shape);
    snap_ring(nif, shape, seam, false, WRIST_LOOP_MAX_MEAN, |points| {
        let centre = centre_of(points);
        bare || dot(sub(seam_centre, centre), out_of_arm) > 0.0 && (ring_radius(points, centre, &seam.plane) - seam_radius).abs() <= WRIST_RADIUS_TOLERANCE
    })
    .unwrap_or(0)
}

fn centre_of(points: &[[f64; 3]]) -> [f64; 3] {
    scale(points.iter().fold([0.0; 3], |acc, p| add(acc, *p)), 1.0 / points.len().max(1) as f64)
}

fn ring_radius(points: &[[f64; 3]], centre: [f64; 3], plane: &[[f64; 3]; 2]) -> f64 {
    points.iter().map(|p| plane.iter().map(|axis| dot(sub(*p, centre), *axis).powi(2)).sum::<f64>().sqrt()).sum::<f64>() / points.len().max(1) as f64
}

/// Moves the open loop closest to the seam (averaging within `max_mean`, and `fits`) onto it, its
/// neighbours partly (none for a collar lining's edge), and gives the loop the seam's skin weights when the shape has those bones.
/// `None` when no loop qualifies.
fn snap_ring(nif: &mut NifFile, shape: &SkinnedShape, seam: &Seam, neck: bool, max_mean: f64, fits: impl Fn(&[[f64; 3]]) -> bool) -> Option<usize> {
    let views = vertex_views(nif, shape.shape);
    let seam_centre = centre_of(&seam.points);
    let positions: Vec<[f64; 3]> = views.iter().map(|v| v.position).collect();
    let (tris, canon) = welded(&triangles(&nif.blocks[shape.shape]), &positions);
    // The bare chest in an open coat is a patch with a single edge around it. Only the side at the neck belongs there, not its hem.
    let patch = neck && is_skin_textured(nif, shape);
    let (ring, _) = open_loops(&tris)
        .into_iter()
        .filter_map(|mut ring| {
            if patch {
                let off_seam = |v: usize| nearest(positions[v], &seam.points).map_or(f64::MAX, |(_, d)| d);
                let mut nearest_in = [f64::MAX; COLLAR_SECTORS];
                for &v in &ring {
                    let s = sector(positions[v], seam_centre, &seam.plane);
                    nearest_in[s] = nearest_in[s].min(off_seam(v));
                }
                ring.retain(|&v| off_seam(v) <= nearest_in[sector(positions[v], seam_centre, &seam.plane)] + PATCH_RIM);
            }
            let points: Vec<[f64; 3]> = ring.iter().map(|&v| views[v].position).collect();
            let mean = points.iter().map(|p| nearest(*p, &seam.points).map_or(f64::MAX, |(_, d)| d)).sum::<f64>() / points.len() as f64;
            // A sparse ring (12 vertices) cannot fill every sector; half rules out side cracks.
            let sectors = points.iter().map(|p| sector(*p, seam_centre, &seam.plane)).collect::<HashSet<_>>().len();
            (length(sub(centre_of(&points), seam_centre)) < max_mean + 1.0 && sectors >= COLLAR_SECTORS / if patch { 4 } else { 2 } && fits(&points)).then_some((ring, mean))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .filter(|(_, mean)| *mean <= max_mean)?;
    let ring: HashSet<usize> = ring.into_iter().collect();
    // Mirrored rim vertices can be equally near a midline vertex. Match ties in source vertex order.
    let ring_points: Vec<_> = views.iter().zip(&canon).filter(|(_, id)| ring.contains(*id)).map(|(v, _)| v.position).collect();
    let deltas: Vec<[f64; 3]> = ring_points.iter().map(|&p| sub(closest_on_seam(p, &seam.points), p)).collect();
    // A lining's edge meets the seam alone: it is hidden, and the collar standing over it folds into flaps when it follows.
    let stands_over = |at: [f64; 3], p: [f64; 3]| p[2] - at[2] > LINING_RISE && (p[0] - at[0]).hypot(p[1] - at[1]) < LINING_REACH;
    let under_collar = ring_points.iter().filter(|&&at| views.iter().zip(&canon).any(|(v, id)| !ring.contains(id) && stands_over(at, v.position))).count();
    let is_lining = neck && under_collar * 2 >= ring_points.len();
    let bone_index: HashMap<&str, usize> = shape.bones.iter().enumerate().map(|(i, b)| (b.as_str(), i)).collect();
    let Some(NifValue::Array(vertices)) = nif.blocks[shape.shape].fields.get_mut("Vertex Data") else { return Some(0) };
    let mut moved = 0;
    for (v, vertex) in vertices.iter_mut().enumerate() {
        let NifValue::Struct(fields) = vertex else { continue };
        let p = views[v].position;
        let Some((k, d)) = nearest(p, &ring_points) else { continue };
        let on_ring = ring.contains(&canon[v]);
        let factor = if on_ring {
            1.0
        } else if d < NECK_FALLOFF && !is_lining {
            let t = 1.0 - d / NECK_FALLOFF;
            t * t * (3.0 - 2.0 * t)
        } else {
            continue;
        };
        if let Some(value) = fields.get_mut("Vertex") {
            set_point(value, add(p, scale(deltas[k], factor)));
        }
        moved += 1;
        if !on_ring {
            continue;
        }
        let Some((s, _)) = nearest(add(p, deltas[k]), &seam.points) else { continue };
        let Some(mapped) = seam.weights[s].iter().map(|(bone, w)| Some((*bone_index.get(bone.as_str())?, *w))).collect::<Option<Vec<_>>>() else {
            continue;
        };
        let (Some(NifValue::Array(weights)), Some(NifValue::Array(indices))) = (fields.get("Bone Weights"), fields.get("Bone Indices")) else { continue };
        if mapped.len() > weights.len() {
            continue;
        }
        let as_like = |template: &NifValue, value: f64| match template {
            NifValue::UInt(_) => NifValue::UInt(value as u64),
            NifValue::Int(_) => NifValue::Int(value as i64),
            _ => NifValue::Float(value),
        };
        let (wt, it) = (weights[0].clone(), indices[0].clone());
        let slots = weights.len();
        let new_weights = (0..slots).map(|i| as_like(&wt, mapped.get(i).map_or(0.0, |m| m.1))).collect();
        let new_indices = (0..slots).map(|i| as_like(&it, mapped.get(i).map_or(0, |m| m.0) as f64)).collect();
        fields.insert("Bone Weights".to_string(), NifValue::Array(new_weights));
        fields.insert("Bone Indices".to_string(), NifValue::Array(new_indices));
    }
    Some(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bare_body_diffuse_textures_count_as_skin() {
        let mut nif = NifFile::new("fo4");
        let mut shape_with = |diffuse: &str| {
            let set = nif.add_block("BSShaderTextureSet", None);
            nif.blocks[set].set_field("Textures", NifValue::Array(vec![NifValue::String(diffuse.into())]));
            let shader = nif.add_block("BSLightingShaderProperty", None);
            nif.blocks[shader].set_field("Texture Set", NifValue::Ref(set as i32));
            let shape = nif.add_block("BSTriShape", None);
            nif.blocks[shape].set_field("Shader Property", NifValue::Ref(shader as i32));
            SkinnedShape { shape, bones: Vec::new() }
        };
        let skin = shape_with(r"textures\fnv\characters\male\upperbodymale.dds");
        let hand = shape_with(r"textures\fnv\characters\male\handmale.dds");
        let vest = shape_with(r"textures\fnv\armor\greatkhans\greatkhansoutfit.dds");
        let gauntlet = shape_with(r"textures\fnv\armor\handguard.dds");
        assert!(is_skin_textured(&nif, &skin) && is_skin_textured(&nif, &hand));
        assert!(!is_skin_textured(&nif, &vest) && !is_skin_textured(&nif, &gauntlet));
    }

    fn close(a: [f64; 3], b: [f64; 3]) -> bool {
        length(sub(a, b)) < 1e-9
    }

    fn world(p: [f64; 3]) -> BindMatrix {
        [[1.0, 0.0, 0.0, p[0]], [0.0, 1.0, 0.0, p[1]], [0.0, 0.0, 1.0, p[2]], [0.0, 0.0, 0.0, 1.0]]
    }

    #[test]
    fn a_fingertip_lies_along_its_bone_and_rolls_with_the_palm() {
        let source_worlds = HashMap::from([("larm_finger22".to_string(), mat_at([20.0, 0.0, 0.0])), ("larm_finger23".to_string(), mat_at([22.0, 0.0, 0.0]))]);
        let mut source: HashMap<_, _> = [("hand", 0.0), ("finger31", 7.0), ("finger21", 16.0), ("finger22", 20.0), ("finger23", 22.0)].map(|(n, x)| (format!("larm_{n}"), [x, 0.0, 0.0])).into();
        source.extend(finger_tips(&source_worlds));
        let mut middle = mat_at([0.0, 4.0, -16.0]);
        (middle[0], middle[1]) = ([0.0, -1.0, 0.0, 0.0], [1.0, 0.0, 0.0, 4.0]);
        let target = HashMap::from(
            [
                ("hand", mat_at([0.0; 3])),
                ("finger31", mat_at([0.0, 0.0, -7.0])),
                ("finger21", mat_at([0.0, 0.0, -16.0])),
                ("finger22", middle),
                ("finger23", mat_at([0.0, 6.0, -16.0])),
            ]
            .map(|(n, m)| (format!("larm_{n}"), m)),
        );
        let fits = bone_fits(&source, &target);
        assert!(close(fits["larm_finger23"].apply([25.0, 0.0, 0.0]), [3.0, 6.0, -16.0]));
        assert!(close(fits["larm_finger21"].turn([0.0, 0.0, 1.0]), [1.0, 0.0, 0.0]));
    }

    #[test]
    fn glove_without_its_forearm_bone_turns_its_cuff_and_hand_onto_the_target_forearm() {
        // FNV glove: only ForeTwist (at the elbow) and the hand. Source forearm along +X, target along +Y.
        let source = HashMap::from([("larm_forearm2".to_string(), [0.0, 0.0, 0.0]), ("larm_hand".to_string(), [10.0, 0.0, 0.0])]);
        let target = HashMap::from([
            ("larm_forearm1".to_string(), world([0.0, 0.0, 0.0])),
            ("larm_hand".to_string(), world([0.0, 8.0, 0.0])),
        ]);
        let fits = bone_fits(&source, &target);
        assert!(close(fits["larm_forearm1"].apply([8.0, 0.0, 0.0]), [0.0, 6.0, 0.0]));
        assert!(close(fits["larm_hand"].apply([12.0, 0.0, 0.0]), [0.0, 10.0, 0.0]));
    }

    #[test]
    fn a_foot_keeps_its_sole_on_the_ground_and_its_ankle_on_the_target() {
        let source = HashMap::from([("rleg_foot".to_string(), [6.6, -2.0, 7.1]), ("rleg_toe1".to_string(), [8.2, 9.6, 1.2])]);
        let target = HashMap::from([("rleg_foot".to_string(), world([12.6, -5.9, 6.1])), ("rleg_toe1".to_string(), world([15.0, 2.6, 0.1]))]);
        let foot = bone_fits(&source, &target)["rleg_foot"];
        assert!(close(foot.apply([6.6, -2.0, 7.1]), [12.6, -5.9, 6.1]));
        let toe_tip = foot.apply([8.0, 13.0, 0.0]);
        assert!(close(toe_tip, [14.0, 9.1, 0.0]), "{toe_tip:?}");
        let source = HashMap::from([("rleg_foot".to_string(), [12.7, -6.0, 6.1]), ("rleg_toe1".to_string(), [15.1, 2.5, 0.5])]);
        let foot = bone_fits(&source, &target)["rleg_foot"];
        assert!(close(foot.apply([15.1, 2.5, 0.5]), [15.0, 2.6, 0.1]));
    }

    #[test]
    fn a_forearm_weighted_on_one_side_only_takes_its_twin_mirrored() {
        let mut source = HashMap::from([
            ("larm_forearm1".to_string(), [-20.0, 0.0, 90.0]),
            ("larm_hand".to_string(), [-35.0, 5.0, 85.0]),
            ("rarm_forearm3".to_string(), [28.0, 2.0, 88.0]),
            ("rarm_hand".to_string(), [35.0, 5.0, 85.0]),
        ]);
        mirror_missing_segment_joints(&mut source);
        assert_eq!(source.get("rarm_forearm1"), Some(&[20.0, 0.0, 90.0]));
        let mut glove = HashMap::from([("larm_forearm1".to_string(), [-20.0, 0.0, 90.0]), ("larm_hand".to_string(), [-35.0, 5.0, 85.0]), ("rarm_hand".to_string(), [30.0, 9.0, 80.0])]);
        mirror_missing_segment_joints(&mut glove);
        assert!(!glove.contains_key("rarm_forearm1"));
    }

    fn mat_at(t: [f64; 3]) -> BindMatrix {
        [[1.0, 0.0, 0.0, t[0]], [0.0, 1.0, 0.0, t[1]], [0.0, 0.0, 1.0, t[2]], [0.0, 0.0, 0.0, 1.0]]
    }

    #[test]
    fn an_fnv_forearm_weighting_no_hand_takes_the_rest_pose_hand() {
        let mut source = HashMap::from([
            ("larm_forearm1".to_string(), [-29.0237, -3.7917, 94.4052]),
            ("rarm_forearm1".to_string(), [29.0238, -3.7917, 94.4052]),
            ("lleg_calf".to_string(), [0.0; 3]),
        ]);
        mirror_missing_segment_joints(&mut source);
        fill_legacy_rest_forearm_ends(&mut source);
        let hand = source["rarm_hand"];
        assert!(length(sub(hand, [44.3271, -0.3381, 85.3208])) < 1e-6, "{hand:?}");
        assert!(source.contains_key("larm_hand"));
        let fits = bone_fits(&source, &HashMap::from([
            ("rarm_forearm1".to_string(), mat_at([26.2, -2.7, 93.5])),
            ("rarm_hand".to_string(), mat_at([38.1, 7.7, 84.0])),
        ]));
        assert!(length(sub(fits["rarm_forearm1"].apply(hand), [38.1, 7.7, 84.0])) < 1e-6, "the sleeve end lands on the FO4 wrist");

        let mut older_rig = HashMap::from([("larm_forearm1".to_string(), [-30.85, -3.04, 93.83]), ("rarm_forearm1".to_string(), [30.85, -3.04, 93.65])]);
        fill_legacy_rest_forearm_ends(&mut older_rig);
        for (side, x) in [("larm_hand", -44.33), ("rarm_hand", 44.33)] {
            assert!(length(sub(older_rig[side], [x, -0.34, 85.14])) < 0.2, "{side}: {:?}", older_rig[side]);
        }

        let mut oblivion = HashMap::from([("rarm_forearm1".to_string(), [32.48, -3.28, 101.9])]);
        fill_legacy_rest_forearm_ends(&mut oblivion);
        assert!(!oblivion.contains_key("rarm_hand"));
        let mut gloved = HashMap::from([("rarm_forearm1".to_string(), [29.0238, -3.7917, 94.4052]), ("rarm_hand".to_string(), [1.0, 2.0, 3.0])]);
        fill_legacy_rest_forearm_ends(&mut gloved);
        assert_eq!(gloved["rarm_hand"], [1.0, 2.0, 3.0]);
    }

    #[test]
    fn a_joint_takes_the_bind_most_shapes_agree_on() {
        // Two shapes bind the FO4 collarbone at the clavicle; a pauldron's merged helper bone binds
        // it 12 units off and comes first.
        let mut nif = NifFile::new("fo4");
        let mut shape_with_bind = |at: [f64; 3]| {
            let bone = nif.add_block("NiNode", None);
            nif.blocks[bone].set_field("Name", NifValue::String("LArm_Collarbone".to_string()));
            let entry: indexmap::IndexMap<String, NifValue> = [
                ("Rotation".to_string(), NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]])),
                ("Translation".to_string(), NifValue::Vec3(at.map(|c| -c as f32))),
            ]
            .into_iter()
            .collect();
            let data = nif.add_block("BSSkin::BoneData", None);
            nif.blocks[data].set_field("Bone List", NifValue::Array(vec![NifValue::Struct(entry)]));
            let skin = nif.add_block("BSSkin::Instance", None);
            nif.blocks[skin].set_field("Data", NifValue::Ref(data as i32));
            nif.blocks[skin].set_field("Bones", NifValue::Array(vec![NifValue::Ref(bone as i32)]));
            let shape = nif.add_block("BSTriShape", None);
            nif.blocks[shape].set_field("Skin", NifValue::Ref(skin as i32));
        };
        shape_with_bind([-14.3, 9.1, 103.6]);
        shape_with_bind([-3.0, -1.0, 105.3]);
        shape_with_bind([-3.0, -1.0, 105.3]);
        let joint = source_joints(&nif, &skinned_shapes(&nif))["larm_collarbone"];
        assert!(length(sub(joint, [-3.0, -1.0, 105.3])) < 1e-5, "{joint:?}");
    }

    #[test]
    fn equidistant_collar_neighbours_follow_the_first_source_vertex() {
        let rim = [[-1.0, 2.0], [1.0, 2.0], [2.0, 1.0], [2.0, -1.0], [1.0, -2.0], [-1.0, -2.0], [-2.0, -1.0], [-2.0, 1.0]];
        let seam = Seam { points: rim.iter().map(|[x, y]| [x * 0.5, y * 0.5, 0.0]).collect(), weights: vec![vec![]; 8], plane: HORIZONTAL };
        let mut base = NifFile::new("fo4");
        let shape = base.add_block("BSTriShape", None);
        let points = rim.iter().map(|&[x, y]| [x, y, 0.0]).chain([[0.0, 2.0, -1.0]]);
        base.blocks[shape].set_field("Vertex Data", NifValue::Array(points.map(|p| {
            NifValue::Struct(indexmap::IndexMap::from([("Vertex".into(), NifValue::Vec3(p.map(|n| n as f32)))]))
        }).collect()));
        base.blocks[shape].set_field("Triangles", NifValue::Array((0..8).map(|i| NifValue::Struct(indexmap::IndexMap::from([
            ("v1".into(), NifValue::UInt(i)), ("v2".into(), NifValue::UInt((i + 1) % 8)), ("v3".into(), NifValue::UInt(8)),
        ]))).collect()));
        let shape = SkinnedShape { shape, bones: vec![] };
        for _ in 0..32 {
            let mut nif = base.clone();
            assert_eq!(snap_neck_ring(&mut nif, &shape, &seam), 9);
            assert!(vertex_views(&nif, shape.shape)[8].position[0] > 0.0, "the left rim vertex moves right towards the smaller seam");
        }
    }

    #[test]
    fn head_ends_on_the_body_neck_edge_with_its_bones() {
        let around = |z: f64, r: f64| (0..16).map(move |k| {
            let a = (k as f64 + 0.5) / 16.0 * std::f64::consts::TAU;
            [r * a.cos(), r * a.sin(), z]
        });
        let neck = BodyNeck(Seam { points: around(10.0, 5.0).collect(), weights: vec![vec![("neck_low_skin".to_string(), 1.0)]; 16], plane: HORIZONTAL });
        let mut nif = NifFile::new("fo4");
        let node = |nif: &mut NifFile, name: &str, z: f32| {
            nif.add_block("NiNode", Some(indexmap::IndexMap::from([("Name".to_string(), NifValue::String(name.into())), ("Translation".to_string(), NifValue::Vec3([0.0, 0.0, z]))])))
        };
        let bones = [node(&mut nif, "Chest", 0.0), node(&mut nif, "HEAD", 0.0)];
        let low = node(&mut nif, "Neck_Low_skin", 3.0);
        let bind = || NifValue::Struct(indexmap::IndexMap::from([("Translation".to_string(), NifValue::Vec3([0.0; 3]))]));
        let data = nif.add_block("BSSkin::BoneData", Some(indexmap::IndexMap::from([("Bone List".to_string(), NifValue::Array(vec![bind(), bind()]))])));
        let instance = nif.add_block(
            "BSSkin::Instance",
            Some(indexmap::IndexMap::from([
                ("Bones".to_string(), NifValue::Array(bones.iter().map(|b| NifValue::Ref(*b as i32)).collect())),
                ("Data".to_string(), NifValue::Ref(data as i32)),
            ])),
        );
        let vertex = |p: [f64; 3], bone: u64| {
            NifValue::Struct(indexmap::IndexMap::from([
                ("Vertex".to_string(), NifValue::Vec3(p.map(|v| v as f32))),
                ("Bone Weights".to_string(), NifValue::Array([1.0, 0.0, 0.0, 0.0].map(NifValue::Float).to_vec())),
                ("Bone Indices".to_string(), NifValue::Array([bone, 0, 0, 0].map(NifValue::UInt).to_vec())),
            ]))
        };
        // Under the edge, out over the shoulder above it, the chin, and the neck well above.
        let points = [([4.0, 0.0, 7.0], 0), ([8.0, 0.0, 12.0], 0), ([7.0, 0.0, 12.0], 1), ([4.0, 0.0, 16.0], 0)];
        let shape = nif.add_block(
            "BSTriShape",
            Some(indexmap::IndexMap::from([
                ("Skin".to_string(), NifValue::Ref(instance as i32)),
                ("Vertex Data".to_string(), NifValue::Array(points.iter().map(|(p, b)| vertex(*p, *b)).collect())),
            ])),
        );
        assert_eq!(join_neck(&mut nif, shape, &neck), Ok(2));
        let views = vertex_views(&nif, shape);
        for view in &views[..2] {
            assert!((view.position[2] - 10.0).abs() < 1e-4 && (view.position[0].hypot(view.position[1]) - 5.0).abs() < 0.2, "{:?}", view.position);
            assert_eq!(view.bones, vec![(2, 1.0)]);
        }
        assert_eq!((views[2].position, views[3].position), (points[2].0, points[3].0));
        assert_eq!(skinned_shapes(&nif)[0].bones, ["chest", "head", "neck_low_skin"]);
        let NifValue::Array(refs) = nif.blocks[instance].get_field("Bones").unwrap() else { panic!() };
        assert!(matches!(refs[2], NifValue::Ref(id) if id as usize == low));
    }

    #[test]
    fn neck_loop_lands_on_the_seam_and_its_neighbours_follow() {
        let around = |z: f64| (0..16).map(move |k| {
            let a = (k as f64 + 0.5) / 16.0 * std::f64::consts::TAU;
            [2f64.sqrt() * a.cos(), 2f64.sqrt() * a.sin(), z]
        });
        let seam = Seam { points: around(10.0).collect(), weights: vec![vec![("neck".to_string(), 1.0)]; 16], plane: HORIZONTAL };
        let mut nif = NifFile::new("fo4");
        let vertex = |p: [f64; 3]| {
            NifValue::Struct(indexmap::IndexMap::from([
                ("Vertex".to_string(), NifValue::Vec3([p[0] as f32, p[1] as f32, p[2] as f32])),
                ("Bone Weights".to_string(), NifValue::Array(vec![NifValue::Float(1.0), NifValue::Float(0.0)])),
                ("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(0), NifValue::UInt(0)])),
            ]))
        };
        let tri = |a: u64, b: u64, c: u64| NifValue::Struct(indexmap::IndexMap::from([("v1".to_string(), NifValue::UInt(a)), ("v2".to_string(), NifValue::UInt(b)), ("v3".to_string(), NifValue::UInt(c))]));
        let ring: Vec<[f64; 3]> = around(8.0).collect();
        let points: Vec<[f64; 3]> = ring.iter().copied().chain([[ring[0][0], ring[0][1], 5.0]]).collect();
        let shape = nif.add_block(
            "BSTriShape",
            Some(indexmap::IndexMap::from([
                ("Vertex Data".to_string(), NifValue::Array(points.iter().map(|p| vertex(*p)).collect())),
                ("Triangles".to_string(), NifValue::Array((0..16).map(|k| tri(k, (k + 1) % 16, 16)).collect())),
            ])),
        );
        let moved = snap_neck_ring(&mut nif, &SkinnedShape { shape, bones: vec!["chest".into(), "neck".into()] }, &seam);
        assert_eq!(moved, 17);
        let views = vertex_views(&nif, shape);
        assert!(length(sub(views[0].position, [ring[0][0], ring[0][1], 10.0])) < 1e-5, "{:?}", views[0].position);
        assert_eq!(views[0].bones, vec![(1, 1.0)], "ring vertices take the seam weights");
        assert!((views[16].position[2] - 6.0).abs() < 1e-5, "{:?}", views[16].position);
        assert_eq!(views[16].bones, vec![(0, 1.0)]);

        // The same ring as the lower edge of a lining, with a collar standing 2 over it.
        let collar: Vec<[f64; 3]> = around(10.0).map(|p| [p[0] * 1.5, p[1] * 1.5, p[2]]).collect();
        nif.blocks[shape].set_field("Vertex Data", NifValue::Array(points.iter().chain(&collar).map(|p| vertex(*p)).collect()));
        let bones = vec!["chest".into(), "neck".into()];
        assert_eq!(snap_neck_ring(&mut nif, &SkinnedShape { shape, bones }, &seam), 16);
        let views = vertex_views(&nif, shape);
        assert!((views[0].position[2] - 10.0).abs() < 1e-5, "{:?}", views[0].position);
        assert!(length(sub(views[17].position, collar[0])) < 1e-5, "the collar keeps its shape: {:?}", views[17].position);
    }

    #[test]
    fn only_a_tight_forearm_short_of_the_wrist_is_welded_to_it() {
        let around = |x: f64, r: f64| (0..16).map(move |k| {
            let a = (k as f64 + 0.5) / 16.0 * std::f64::consts::TAU;
            [x, r * a.cos(), r * a.sin()]
        });
        let seam = Seam { points: around(10.0, 2.0).collect(), weights: vec![Vec::new(); 16], plane: across([1.0, 0.0, 0.0]) };
        let sleeve = |x: f64, r: f64| {
            let mut nif = NifFile::new("fo4");
            let points: Vec<[f64; 3]> = around(x, r).chain([[x - 3.0, 0.0, 0.0]]).collect();
            let vertex = |p: &[f64; 3]| NifValue::Struct(indexmap::IndexMap::from([("Vertex".to_string(), NifValue::Vec3(p.map(|c| c as f32)))]));
            let tri = |a: u64, b: u64| NifValue::Struct(indexmap::IndexMap::from([("v1".to_string(), NifValue::UInt(a)), ("v2".to_string(), NifValue::UInt(b)), ("v3".to_string(), NifValue::UInt(16))]));
            let shape = nif.add_block(
                "BSTriShape",
                Some(indexmap::IndexMap::from([
                    ("Vertex Data".to_string(), NifValue::Array(points.iter().map(vertex).collect())),
                    ("Triangles".to_string(), NifValue::Array((0..16).map(|k| tri(k, (k + 1) % 16)).collect())),
                ])),
            );
            let moved = snap_wrist_ring(&mut nif, &SkinnedShape { shape, bones: Vec::new() }, &seam);
            (moved, vertex_views(&nif, shape))
        };
        // A bare forearm 1.9 short and 0.9 wider, up the taper.
        let (moved, views) = sleeve(8.1, 2.9);
        assert_eq!(moved, 17);
        assert!(length(sub(views[0].position, closest_on_seam(views[0].position, &seam.points))) < 1e-5, "{:?}", views[0].position);
        assert!((views[0].position[0] - 10.0).abs() < 1e-5);
        assert_eq!(sleeve(8.1, 4.0).0, 0, "a loose cuff is not pinched onto the wrist");
        assert_eq!(sleeve(11.5, 2.0).0, 0, "a sleeve over the hand already covers the wrist");
    }

    #[test]
    fn head_weighted_vertices_take_the_face_frame_by_their_head_share() {
        let mut nif = NifFile::new("fo4");
        let mut bone = |name: &str| {
            let id = nif.add_block("NiNode", None);
            nif.blocks[id].set_field("Name", NifValue::String(name.to_string()));
            NifValue::Ref(id as i32)
        };
        let bones = vec![bone("Head"), bone("Chest")];
        let skin = nif.add_block("BSSkin::Instance", None);
        nif.blocks[skin].set_field("Bones", NifValue::Array(bones));
        let vertex = |p: [f64; 3], head: f64| {
            NifValue::Struct(indexmap::IndexMap::from([
                ("Vertex".to_string(), NifValue::Vec3(p.map(|c| c as f32))),
                ("Bone Weights".to_string(), NifValue::Array(vec![NifValue::Float(head), NifValue::Float(1.0 - head)])),
                ("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(0), NifValue::UInt(1)])),
            ]))
        };
        let dome = add(LEGACY_HEAD_ORIGIN, [0.0, 0.0, 19.0]);
        let shape = nif.add_block("BSTriShape", None);
        nif.blocks[shape].set_field("Skin", NifValue::Ref(skin as i32));
        nif.blocks[shape].set_field("Vertex Data", NifValue::Array(vec![vertex(dome, 1.0), vertex(dome, 0.5), vertex(dome, 0.0)]));
        let lift = |p: [f64; 3]| [p[0], p[1], p[2] + 115.0];
        assert_eq!(place_legacy_head_share(&mut nif, LEGACY_HEAD_ORIGIN, lift), 2);
        let z: Vec<f64> = vertex_views(&nif, shape).iter().map(|v| v.position[2]).collect();
        let raised = 19.0 + 115.0;
        assert!((z[0] - raised).abs() < 1e-3 && (z[1] - (dome[2] + raised) / 2.0).abs() < 1e-3 && (z[2] - dome[2]).abs() < 1e-3, "{z:?}");
    }

    #[test]
    fn closed_collar_top_is_raised_over_the_seam() {
        let around = |r: f64, z: f64| (0..16).map(move |k| {
            let a = (k as f64 + 0.5) / 16.0 * std::f64::consts::TAU;
            [r * a.cos(), r * a.sin(), z]
        });
        let seam = Seam { points: around(1.0, 10.0).collect(), weights: vec![Vec::new(); 16], plane: HORIZONTAL };
        let collar = |points: Vec<[f64; 3]>| {
            let mut nif = NifFile::new("fo4");
            let data = points.iter().map(|p| NifValue::Struct(indexmap::IndexMap::from([("Vertex".to_string(), NifValue::Vec3([p[0] as f32, p[1] as f32, p[2] as f32]))]))).collect();
            let shape = nif.add_block("BSTriShape", Some(indexmap::IndexMap::from([("Vertex Data".to_string(), NifValue::Array(data))])));
            let moved = snap_neck_ring(&mut nif, &SkinnedShape { shape, bones: Vec::new() }, &seam);
            (moved, vertex_views(&nif, shape))
        };
        let (moved, views) = collar(around(1.0, 8.0).chain(around(1.0, 5.0)).collect());
        assert_eq!(moved, 32);
        assert!((views[0].position[2] - (10.0 + COLLAR_OVERLAP)).abs() < 1e-5, "{:?}", views[0].position);
        assert!((views[16].position[2] - 6.25).abs() < 1e-5, "{:?}", views[16].position);
        let (moved, _) = collar(around(1.0, 8.0).take(4).collect());
        assert_eq!(moved, 0);
        // A tank top: a scooped back 10 under the seam stays, the rest still meets the neck.
        let mut scooped: Vec<[f64; 3]> = around(1.0, 8.0).collect();
        scooped[4][2] = 0.0;
        let (_, views) = collar(scooped);
        assert!(views[4].position[2].abs() < 1e-5, "the low back stays: {:?}", views[4].position);
        assert!((views[0].position[2] - (10.0 + COLLAR_OVERLAP)).abs() < 1e-5, "{:?}", views[0].position);
    }

    #[test]
    fn a_coarse_collar_rims_the_sectors_its_edges_span() {
        // A vest: collar vertices in every other sector, the vest top under them in the sectors between,
        // which only a collar edge spans.
        let at = |deg: f64, r: f64, z: f64| [r * deg.to_radians().cos(), r * deg.to_radians().sin(), z];
        let seam = Seam { points: (0..16).map(|k| at((k as f64 + 0.5) * 22.5, 1.0, 10.0)).collect(), weights: vec![Vec::new(); 16], plane: HORIZONTAL };
        let tri = |a: usize, b: usize, c: usize| NifValue::Struct(indexmap::IndexMap::from([("v1".to_string(), NifValue::UInt(a as u64)), ("v2".to_string(), NifValue::UInt(b as u64)), ("v3".to_string(), NifValue::UInt(c as u64))]));
        let lifts = |collar: [f64; 8]| {
            let points: Vec<[f64; 3]> = (0..8).map(|k| at(45.0 * k as f64 + 10.0, 1.0, collar[k])).chain((0..8).map(|k| at(45.0 * k as f64 + 32.5, 3.0, 7.0))).chain([[0.0, 0.0, 4.0]]).collect();
            let mut tris: Vec<NifValue> = (1..7).map(|k| tri(0, k, k + 1)).collect();
            for k in 0..8 {
                let next = (k + 1) % 8;
                tris.extend([tri(k, 8 + k, next), tri(next, 8 + k, 8 + next), tri(8 + k, 16, 8 + next)]);
            }
            let mut nif = NifFile::new("fo4");
            let data = points.iter().map(|p| NifValue::Struct(indexmap::IndexMap::from([("Vertex".to_string(), NifValue::Vec3(p.map(|c| c as f32)))]))).collect();
            let shape = nif.add_block("BSTriShape", Some(indexmap::IndexMap::from([("Vertex Data".to_string(), NifValue::Array(data)), ("Triangles".to_string(), NifValue::Array(tris))])));
            snap_neck_ring(&mut nif, &SkinnedShape { shape, bones: Vec::new() }, &seam);
            vertex_views(&nif, shape).iter().zip(&points).map(|(v, p)| v.position[2] - p[2]).collect::<Vec<f64>>()
        };
        let over = lifts([10.0 + COLLAR_OVERLAP; 8]);
        assert!(over.iter().all(|d| d.abs() < 1e-5), "the collar already overlaps the seam; the vest stays: {over:?}");
        let short = lifts([8.5; 8]);
        assert!(short[..8].iter().all(|d| (d - 2.0).abs() < 1e-5), "{short:?}");
        assert!(short[8..16].iter().all(|d| (d - 2.0 * 0.84375).abs() < 1e-5), "{short:?}");
        // A V front 3 under the seam still rises, though the cap's chord across the opening passes over it.
        let mut v_front = [10.0 + COLLAR_OVERLAP; 8];
        v_front[3] = 7.5;
        let v = lifts(v_front);
        assert!((v[3] - 3.0).abs() < 1e-5, "{v:?}");
    }

    #[test]
    #[ignore = "requires extracted Skyrim SE, Fallout New Vegas, Fallout 3 and Fallout 4 game assets"]
    fn converted_bare_forearms_meet_the_fo4_wrist() {
        let extracted = std::env::var("B21_EXTRACTED").map(std::path::PathBuf::from).unwrap_or_else(|_| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extracted"));
        let assets = extracted.join("fo4/meshes/actors/character/characterassets");
        let skeleton = NifFile::load(assets.join("skeleton.nif")).unwrap();
        let worlds = world_by_name(&skeleton);
        // Per wrist, how far the furthest point of FO4's wrist ring is from the outfit's nearest edge. Edges, not open
        // loops: the Pip-Boy arm's tight copy shares the left wrist edge.
        let wrist_gaps = |mesh: &NifFile, wrists: &[Seam]| -> Vec<f64> {
            let edges: Vec<([f64; 3], [f64; 3])> = skinned_shapes(mesh)
                .iter()
                .flat_map(|shape| {
                    let posed = posed_vertices(mesh, shape, &worlds);
                    triangles(&mesh.blocks[shape.shape])
                        .into_iter()
                        .flat_map(|t| [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])])
                        .filter_map(|(a, b)| Some((posed.get(a).copied().flatten()?, posed.get(b).copied().flatten()?)))
                        .collect::<Vec<_>>()
                })
                .collect();
            let reach = |p: [f64; 3]| edges.iter().map(|&(a, b)| length(sub(closest_on_segment(p, a, b), p))).fold(f64::MAX, f64::min);
            wrists.iter().map(|wrist| wrist.points.iter().map(|p| reach(*p)).fold(0.0, f64::max)).collect()
        };
        let male_wrists = wrist_seams(&NifFile::load(assets.join("malehands.nif")).unwrap(), &worlds);
        // FO4's own body ends exactly on its hands' wrists; the seam is the ring, not the UV splits up the hand.
        let gaps = wrist_gaps(&NifFile::load(assets.join("malebody.nif")).unwrap(), &male_wrists);
        assert!(male_wrists.len() == 2 && gaps.iter().all(|gap| *gap < 1e-3), "{gaps:?}");
        let out = tempfile::tempdir().unwrap();
        // Skyrim hide armor ends its bare forearms ~1.9 short of FO4's wrist, as the bare hand in the bandit gloves begins; sleeves
        // past the wrist and gauntlets are left as they are.
        let convert = |game: &str, relative: &str, female: bool| {
            let options = crate::convert_file::ConvertFileOptions {
                translation_maps_dir: Some(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../conversion/src/embedded/translation_maps")),
                target_skeleton: Some(assets.join("skeleton.nif")),
                female_model: female,
                ..Default::default()
            };
            let destination = out.path().join(game).join(relative);
            let source = extracted.join(game).join("meshes").join(relative);
            let report = crate::convert_file::convert_nif_file(&source, &destination, game, "fo4", Some(&out.path().join("materials")), &options).unwrap();
            (destination, report)
        };
        // The opening nearest each wrist, whichever shape has it.
        let openings = |path: &std::path::Path, wrists: &[Seam]| -> Vec<Vec<[f64; 3]>> {
            let mesh = NifFile::load(path).unwrap();
            let loops: Vec<Vec<[f64; 3]>> = skinned_shapes(&mesh)
                .iter()
                .flat_map(|shape| {
                    let points: Vec<[f64; 3]> = posed_vertices(&mesh, shape, &worlds).into_iter().map(|p| p.unwrap_or([f64::MAX; 3])).collect();
                    open_loops(&welded(&triangles(&mesh.blocks[shape.shape]), &points).0).into_iter().map(|ring| ring.into_iter().map(|v| points[v]).collect::<Vec<_>>()).collect::<Vec<_>>()
                })
                .collect();
            wrists
                .iter()
                .map(|wrist| {
                    let off = |ring: &[[f64; 3]]| length(sub(centre_of(ring), centre_of(&wrist.points)));
                    let mut ring = loops.iter().min_by(|a, b| off(a).total_cmp(&off(b))).unwrap().clone();
                    let centre = centre_of(&ring);
                    ring.sort_by(|a, b| angle(*a, centre, &wrist.plane).total_cmp(&angle(*b, centre, &wrist.plane)));
                    ring
                })
                .collect()
        };
        // A bare hand worn with bare forearms (Ralof's cuffs and cuirass) meets them where Skyrim's does. Right side only: the Pip-Boy
        // sleeve's copy shares the left forearm's edge.
        for (forearms, hands, female) in [
            ("armor/stormcloaks/cuirassm_1.nif", "clothes/prisoner/prisonercuffs_1.nif", false),
            ("armor/stormcloaks/cuirassf_1.nif", "clothes/prisoner/prisonercuffsf_1.nif", true),
        ] {
            let wrists = wrist_seams(&NifFile::load(assets.join(if female { "femalehands.nif" } else { "malehands.nif" })).unwrap(), &worlds).split_off(1);
            let [forearms, hands] = [forearms, hands].map(|relative| openings(&convert("skyrimse", relative, female).0, &wrists));
            // The furthest point of either rim from the other; 3.1 and 3.4 with only the forearm welded.
            let rim = |a: &[[f64; 3]], b: &[[f64; 3]]| a.iter().map(|p| length(sub(closest_on_seam(*p, b), *p))).fold(0.0, f64::max);
            let apart = rim(&forearms[0], &hands[0]).max(rim(&hands[0], &forearms[0]));
            assert!(apart < 0.3, "female={female}: forearm and hand rims {apart} apart");
        }
        for (game, relative, female, welds) in [
            ("skyrimse", "armor/hide/m/cuirasslight_1.nif", false, true),
            ("skyrimse", "armor/hide/f/cuirasslight_1.nif", true, true),
            ("skyrimse", "armor/elven/m/cuirasslight_1.nif", false, false),
            ("skyrimse", "armor/ebony/m/cuirass_1.nif", false, false),
            ("skyrimse", "clothes/monk/monkrobes_1.nif", false, false),
            ("skyrimse", "armor/dragonbone/dragonbonegauntlets_1.nif", false, false),
            ("skyrimse", "armor/bandit/glovesm_1.nif", false, true),
            ("fnv", "armor/raiderarmor01/m/outfit.nif", false, false),
            ("fnv", "armor/raiderarmor02/outfitm.nif", false, false),
            ("fnv", "armor/1950stylecasual01/m/outfit.nif", false, false),
            ("fnv", "armor/1950stylesuit/m/outfit.nif", false, false),
            ("fo3", "armor/1950stylecasual01/m/outfit.nif", false, false),
        ] {
            let (destination, report) = convert(game, relative, female);
            let welded_vertices: usize = report
                .changes
                .iter()
                .find_map(|change| change.split(" welded to the neck seam, ").nth(1)?.split(' ').next()?.parse().ok())
                .unwrap_or(0);
            assert_eq!(welded_vertices > 0, welds, "{game} {relative}: {welded_vertices} wrist vertices");
            if welds {
                let wrists = wrist_seams(&NifFile::load(assets.join(if female { "femalehands.nif" } else { "malehands.nif" })).unwrap(), &worlds);
                let gaps = wrist_gaps(&NifFile::load(&destination).unwrap(), &wrists);
                // Before the weld 2.1-2.7. A 10-vertex Skyrim wrist on FO4's 15-point ring still cuts chords up to 0.72 inside it.
                assert!(gaps.iter().all(|gap| *gap < 1.0), "{game} {relative}: wrist gaps {gaps:?}");
            }
        }
    }

}
