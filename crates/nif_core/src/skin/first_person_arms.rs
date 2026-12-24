//! First-person arms cut from third-person body and hand meshes, for races with none of their own.
//!
//! Third- and first-person human hands share one bind (vanilla `MaleHands.nif` and `1stPersonMaleHands.nif` have
//! identical skin transforms) and the 1stperson skeleton has every arm bone, so a third-person arm rides the
//! first-person skeleton unchanged. The cut keeps the triangles whose three vertices weigh at least half on the same
//! side's arm bones (collarbone excluded), drops weight on bones the 1stperson skeleton lacks, and lays the segments
//! out as the vanilla first-person hands do: five slots, the right arm in slot 2 and the left in slot 4.

use std::collections::HashMap;

use indexmap::IndexMap;

use crate::model::{NifFile, NifValue};
use crate::operations::copy::copy_blocks;

const SEGMENT_SLOTS: usize = 5;
const RIGHT_SLOT: usize = 2;
const LEFT_SLOT: usize = 4;
const SIDE_THRESHOLD: f64 = 0.5;
/// How far (game units) an arm bone's bind may sit from the vanilla first-person hands' and still be a human arm.
const HUMAN_BIND_TOLERANCE: f64 = 2.0;

const ARM_BONES: [&str; 16] = [
    "Collarbone", "UpperArm", "ForeArm1", "ForeArm2", "ForeArm3", "Hand", "ForeArm1_skin", "ForeArm2_skin", "ForeArm3_skin",
    "UpperTwist1", "UpperTwist2", "UpperTwist2_skin", "UpperFat_skin", "UpperTwist1_skin", "UpperArm_skin", "Collarbone_skin",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// One source of arm geometry: a shape of `nif` (`None`: every skinned shape) and the arms it gives.
pub struct ArmPart<'a> {
    pub nif: &'a NifFile,
    pub shape: Option<&'a str>,
    pub sides: &'a [Side],
}

const BOTH: &[Side] = &[Side::Left, Side::Right];

/// A first-person arms model cut from Fallout 4's own meshes.
pub struct Fo4Arms {
    pub file: &'static str,
    /// (data-relative source NIF, shape, arms kept)
    pub parts: &'static [(&'static str, &'static str, &'static [Side])],
    /// Bone-space scale ([`scale_bone_space`]).
    pub scale: f64,
}

/// Data-relative folder of [`FO4_ARMS`].
pub const FO4_ARMS_DIR: &str = "Meshes/FusionFramework/1stPerson";

pub const FO4_ARMS: &[Fo4Arms] = &[
    Fo4Arms { file: "SynthGen1Arms.nif", parts: &[("meshes/actors/synths/synthgen1body.nif", "SynthLoPoly:0", BOTH)], scale: 1.0 },
    Fo4Arms {
        file: "SynthGen2Arms.nif",
        parts: &[("meshes/actors/synths/synthgen2hands.nif", "Hands:0", BOTH), ("meshes/actors/synths/synthgen2body.nif", "Body:0", BOTH)],
        scale: 1.0,
    },
    // Nick: mechanical right arm, rubber-skinned left hand with the wrist patch his coat carries.
    Fo4Arms {
        file: "ValentineArms.nif",
        parts: &[
            ("meshes/actors/synths/valentinemech.nif", "ValentineMech:0", &[Side::Right]),
            ("meshes/actors/synths/valentinebody.nif", "ValentineRubberBits:0", &[Side::Left]),
            ("meshes/clothes/valentine/mcoat.nif", "BaseMaleBodyFitted:0", &[Side::Left]),
        ],
        scale: 1.0,
    },
    // Rides the power armor 1stperson skeleton: the super mutant's arm bone names with human arm lengths, while the
    // super mutant's upper arm to hand is 1.613 times longer and would fold past the elbow.
    Fo4Arms {
        file: "SuperMutantArms.nif",
        parts: &[("meshes/actors/supermutant/characterassets/supermutantbody.nif", "SupermutantBodyNew:0", BOTH)],
        scale: 1.0 / 1.613,
    },
];

/// Scales every skinned shape in bone space: vertices, bind translations and bound spheres by `k`, so each vertex
/// keeps its direction from its bones and moves `k` times as far.
pub fn scale_bone_space(nif: &mut NifFile, k: f64) {
    fn scale(value: &mut NifValue, k: f64) {
        match value {
            NifValue::Vec3(v) => *v = v.map(|c| (f64::from(c) * k) as f32),
            NifValue::Struct(f) => {
                for (_, c) in f.iter_mut().filter(|(a, _)| matches!(a.as_str(), "x" | "y" | "z")) {
                    *c = NifValue::Float(number(Some(c)) * k);
                }
            }
            _ => {}
        }
    }
    for block in &mut nif.blocks {
        match block.type_name.as_str() {
            t if t.ends_with("TriShape") => {
                if let Some(NifValue::Array(vertices)) = block.fields.get_mut("Vertex Data") {
                    for vertex in vertices {
                        if let NifValue::Struct(f) = vertex
                            && let Some(p) = f.get_mut("Vertex")
                        {
                            scale(p, k);
                        }
                    }
                }
            }
            "BSSkin::BoneData" => {
                if let Some(NifValue::Array(bones)) = block.fields.get_mut("Bone List") {
                    for bone in bones {
                        let NifValue::Struct(f) = bone else { continue };
                        if let Some(t) = f.get_mut("Translation") {
                            scale(t, k);
                        }
                        if let Some(NifValue::Struct(sphere)) = f.get_mut("Bounding Sphere") {
                            if let Some(c) = sphere.get_mut("Center") {
                                scale(c, k);
                            }
                            if let Some(r) = sphere.get_mut("Radius") {
                                *r = NifValue::Float(number(Some(r)) * k);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Cuts one of [`FO4_ARMS`] from its sources, `load` giving each data-relative NIF.
pub fn fo4_arms(arms: &Fo4Arms, load: impl Fn(&str) -> Result<NifFile, String>) -> Result<(NifFile, Vec<ArmShape>), String> {
    let sources = arms.parts.iter().map(|(member, ..)| load(member).map_err(|e| format!("{member}: {e}"))).collect::<Result<Vec<_>, _>>()?;
    let parts: Vec<ArmPart> = arms.parts.iter().zip(&sources).map(|((_, shape, sides), nif)| ArmPart { nif, shape: Some(shape), sides }).collect();
    let (mut nif, shapes) = first_person_arms(arms.file, &parts)?;
    if arms.scale != 1.0 {
        scale_bone_space(&mut nif, arms.scale);
    }
    Ok((nif, shapes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmShape {
    pub name: String,
    pub vertices: usize,
    pub triangles: usize,
    pub bones: usize,
}

/// A bone of the vanilla 1stperson skeleton (`Actors/Character/_1stPerson/CharacterAssets/skeleton.nif`) that a
/// kept vertex may stay weighted to.
pub fn is_first_person_bone(name: &str) -> bool {
    let Some(rest) = arm_rest(name) else { return false };
    if ARM_BONES.iter().any(|bone| bone.eq_ignore_ascii_case(rest)) {
        return true;
    }
    let finger = rest.as_bytes();
    finger.len() == 8 && rest[..6].eq_ignore_ascii_case("Finger") && (b'1'..=b'5').contains(&finger[6]) && (b'1'..=b'3').contains(&finger[7])
}

/// `LArm_X` / `RArm_X` → `X`.
fn arm_rest(name: &str) -> Option<&str> {
    let name = name.trim_end_matches('\0');
    (name.len() > 5 && matches!(name.as_bytes()[0], b'L' | b'R' | b'l' | b'r') && name[1..5].eq_ignore_ascii_case("Arm_")).then(|| &name[5..])
}

fn arm_side(name: &str) -> Option<Side> {
    let rest = arm_rest(name)?;
    if rest.to_ascii_lowercase().contains("collarbone") {
        return None;
    }
    Some(if name.as_bytes()[0].eq_ignore_ascii_case(&b'L') { Side::Left } else { Side::Right })
}

/// The skinned shapes of `nif`, named `shape` when given.
fn skinned_shapes(nif: &NifFile, shape: Option<&str>) -> Vec<usize> {
    nif.blocks
        .iter()
        .filter(|b| b.type_name.ends_with("TriShape") && skin_of(nif, b.block_id).is_some())
        .filter(|b| shape.is_none_or(|want| matches!(b.get_field("Name"), Some(NifValue::String(n)) if n.trim_end_matches('\0') == want)))
        .map(|b| b.block_id)
        .collect()
}

fn skin_of(nif: &NifFile, shape: usize) -> Option<usize> {
    nif.ref_index(shape, "Skin").filter(|skin| nif.blocks[*skin].type_name == "BSSkin::Instance")
}

fn bone_names(nif: &NifFile, skin: usize) -> Vec<String> {
    array(nif.blocks[skin].get_field("Bones"))
        .iter()
        .map(|bone| match bone {
            NifValue::Ref(id) if *id >= 0 => match nif.blocks.get(*id as usize).and_then(|b| b.get_field("Name")) {
                Some(NifValue::String(name)) => name.trim_end_matches('\0').to_string(),
                _ => String::new(),
            },
            _ => String::new(),
        })
        .collect()
}

fn array(value: Option<&NifValue>) -> &[NifValue] {
    match value {
        Some(NifValue::Array(items)) => items,
        _ => &[],
    }
}

fn number(value: Option<&NifValue>) -> f64 {
    match value {
        Some(NifValue::Float(v)) => *v,
        Some(NifValue::Int(v)) => *v as f64,
        Some(NifValue::UInt(v)) => *v as f64,
        _ => 0.0,
    }
}

fn vertex_weights(vertex: &NifValue) -> Vec<(usize, f64)> {
    let NifValue::Struct(fields) = vertex else { return Vec::new() };
    let indices = array(fields.get("Bone Indices"));
    let weights = array(fields.get("Bone Weights"));
    indices.iter().zip(weights).map(|(index, weight)| (index.as_i64().max(0) as usize, number(Some(weight)))).collect()
}

fn triangle(value: &NifValue) -> [usize; 3] {
    let NifValue::Struct(fields) = value else { return [0; 3] };
    ["v1", "v2", "v3"].map(|key| fields.get(key).map_or(0, |v| v.as_i64().max(0) as usize))
}

/// Whether the skins of `parts` bind their arm bones where the vanilla first-person hands (`reference`) do: a human
/// arm. Creatures with the same bone names (super mutants) bind them elsewhere.
pub fn is_human_arm(parts: &[ArmPart], reference: &NifFile) -> bool {
    let reference_binds = arm_binds(reference, None);
    let mut compared = 0;
    for part in parts {
        for shape in skinned_shapes(part.nif, part.shape) {
            for (name, translation) in arm_binds(part.nif, Some(shape)) {
                let Some(expected) = reference_binds.get(&name) else { continue };
                let apart = (0..3).map(|k| (translation[k] - expected[k]).powi(2)).sum::<f64>().sqrt();
                if apart > HUMAN_BIND_TOLERANCE {
                    return false;
                }
                compared += 1;
            }
        }
    }
    compared > 0
}

/// Skin-to-bone translation of each 1stperson arm bone (collarbone excluded) the skins of `nif` (one shape, or all) bind, by lowercase name.
fn arm_binds(nif: &NifFile, shape: Option<usize>) -> HashMap<String, [f64; 3]> {
    let shapes = shape.map_or_else(|| skinned_shapes(nif, None), |s| vec![s]);
    let mut out = HashMap::new();
    for shape in shapes {
        let Some(skin) = skin_of(nif, shape) else { continue };
        let Some(data) = nif.ref_index(skin, "Data") else { continue };
        let list = array(nif.blocks[data].get_field("Bone List"));
        for (name, bone) in bone_names(nif, skin).into_iter().zip(list) {
            let NifValue::Struct(fields) = bone else { continue };
            if arm_side(&name).is_none() || !is_first_person_bone(&name) {
                continue;
            }
            let translation = match fields.get("Translation") {
                Some(NifValue::Vec3(v)) => v.map(f64::from),
                Some(NifValue::Struct(v)) => ["x", "y", "z"].map(|k| number(v.get(k))),
                _ => continue,
            };
            out.insert(name.to_ascii_lowercase(), translation);
        }
    }
    out
}

/// Cuts one shape to its arms in place: returns the kept bone names, in the shape's new palette order, or `None`
/// when it keeps no triangle.
fn cut_shape(nif: &mut NifFile, shape: usize, sides: &[Side]) -> Result<Option<Vec<String>>, String> {
    let skin = skin_of(nif, shape).ok_or("shape has no BSSkin::Instance")?;
    let names = bone_names(nif, skin);
    let block = &nif.blocks[shape];
    let vertices = array(block.get_field("Vertex Data")).to_vec();
    let side_of = |vertex: &NifValue| {
        let (mut left, mut right) = (0.0, 0.0);
        for (bone, weight) in vertex_weights(vertex) {
            match names.get(bone).and_then(|n| arm_side(n)) {
                Some(Side::Left) if weight > 0.0 => left += weight,
                Some(Side::Right) if weight > 0.0 => right += weight,
                _ => {}
            }
        }
        // A tie goes left, as the prototype's max over {L, R} did.
        let (side, weight) = if right > left { (Side::Right, right) } else { (Side::Left, left) };
        (weight >= SIDE_THRESHOLD && sides.contains(&side)).then_some(side)
    };
    let vertex_side: Vec<Option<Side>> = vertices.iter().map(side_of).collect();
    let (mut right, mut left) = (Vec::new(), Vec::new());
    for t in array(block.get_field("Triangles")).iter().map(triangle) {
        let s = t.map(|v| vertex_side.get(v).copied().flatten());
        match s {
            [Some(a), Some(b), Some(c)] if a == b && b == c => if a == Side::Right { right.push(t) } else { left.push(t) },
            _ => {}
        }
    }
    let (right_count, left_count) = (right.len(), left.len());
    let ordered: Vec<[usize; 3]> = right.into_iter().chain(left).collect();
    if ordered.is_empty() {
        return Ok(None);
    }

    let mut used: Vec<usize> = ordered.iter().flatten().copied().collect();
    used.sort_unstable();
    used.dedup();
    let remap: HashMap<usize, usize> = used.iter().enumerate().map(|(new, old)| (*old, new)).collect();
    let mut kept_bones: Vec<String> = Vec::new();
    let mut new_vertices = Vec::with_capacity(used.len());
    for old in &used {
        let NifValue::Struct(mut fields) = vertices[*old].clone() else { return Err(format!("vertex {old} is not a struct")) };
        let slots = array(fields.get("Bone Weights")).len().max(4);
        let pairs: Vec<(f64, &str)> = vertex_weights(&vertices[*old])
            .into_iter()
            .filter_map(|(bone, weight)| names.get(bone).filter(|n| weight > 0.0 && is_first_person_bone(n)).map(|n| (weight, n.as_str())))
            .collect();
        let total: f64 = pairs.iter().map(|(w, _)| w).sum();
        if total <= 0.0 {
            return Err(format!("vertex {old} weighs nothing on first-person bones"));
        }
        let mut weights = Vec::with_capacity(slots);
        let mut indices = Vec::with_capacity(slots);
        for (weight, bone) in &pairs {
            let index = kept_bones.iter().position(|b| b == bone).unwrap_or_else(|| {
                kept_bones.push(bone.to_string());
                kept_bones.len() - 1
            });
            weights.push(NifValue::Float(weight / total));
            indices.push(NifValue::UInt(index as u64));
        }
        weights.resize(slots, NifValue::Float(0.0));
        indices.resize(slots, NifValue::UInt(0));
        fields.insert("Bone Weights".into(), NifValue::Array(weights));
        fields.insert("Bone Indices".into(), NifValue::Array(indices));
        new_vertices.push(NifValue::Struct(fields));
    }
    let new_triangles: Vec<NifValue> = ordered
        .iter()
        .map(|t| NifValue::Struct(IndexMap::from(["v1", "v2", "v3"].map(|k| k.to_string()).into_iter().zip(t.map(|v| NifValue::UInt(remap[&v] as u64))).collect::<IndexMap<_, _>>())))
        .collect();

    let block = &mut nif.blocks[shape];
    let triangles = new_triangles.len() as u64;
    block.set_field("Num Vertices", NifValue::UInt(new_vertices.len() as u64));
    block.set_field("Vertex Data", NifValue::Array(new_vertices));
    block.set_field("Num Triangles", NifValue::UInt(triangles));
    block.set_field("Triangles", NifValue::Array(new_triangles));
    if block.type_name == "BSSubIndexTriShape" {
        block.set_field("Num Primitives", NifValue::UInt(triangles));
        let mut start = 0;
        let segments: Vec<NifValue> = (0..SEGMENT_SLOTS)
            .map(|slot| {
                let count = match slot {
                    RIGHT_SLOT => right_count,
                    LEFT_SLOT => left_count,
                    _ => 0,
                };
                let segment = IndexMap::from([
                    ("Start Index".to_string(), NifValue::UInt(if count > 0 { start as u64 * 3 } else { 0 })),
                    ("Num Primitives".to_string(), NifValue::UInt(count as u64)),
                    ("Parent Array Index".to_string(), NifValue::UInt(u64::from(u32::MAX))),
                    ("Num Sub Segments".to_string(), NifValue::UInt(0)),
                    ("Sub Segment".to_string(), NifValue::Array(Vec::new())),
                ]);
                start += count;
                NifValue::Struct(segment)
            })
            .collect();
        block.set_field("Num Segments", NifValue::UInt(SEGMENT_SLOTS as u64));
        block.set_field("Total Segments", NifValue::UInt(SEGMENT_SLOTS as u64));
        block.set_field("Segment", NifValue::Array(segments));
        block.fields.shift_remove("Segment Data");
    }
    super::first_person::refresh_data_size(block);

    if let Some(data) = nif.ref_index(skin, "Data") {
        let list = array(nif.blocks[data].get_field("Bone List")).to_vec();
        let picked: Vec<NifValue> = kept_bones.iter().filter_map(|b| names.iter().position(|n| n == b).and_then(|i| list.get(i).cloned())).collect();
        nif.blocks[data].set_field("Num Bones", NifValue::UInt(picked.len() as u64));
        nif.blocks[data].set_field("Bone List", NifValue::Array(picked));
    }
    Ok(Some(kept_bones))
}

/// The first-person arms of `parts`, in one NIF named `name` with the first part's header and root: each kept shape
/// keeps its materials, and every skin binds the one root-level node of each bone name.
pub fn first_person_arms(name: &str, parts: &[ArmPart]) -> Result<(NifFile, Vec<ArmShape>), String> {
    let first = parts.first().ok_or("no arm sources")?;
    let mut out = first.nif.clone();
    out.blocks[0].set_field("Children", NifValue::Array(Vec::new()));
    let keep_root = super::first_person::reachable_from_root(&out);
    out.remove_blocks(&(0..out.blocks.len()).filter(|id| !keep_root.contains(id)).collect::<Vec<_>>());

    let mut report = Vec::new();
    let mut skins: Vec<(usize, Vec<String>)> = Vec::new();
    for part in parts {
        let mut source = part.nif.clone();
        source.inflate_geometry();
        let shapes = skinned_shapes(&source, part.shape);
        if shapes.is_empty() {
            return Err(format!("no skinned shape {}", part.shape.unwrap_or("")));
        }
        for shape in shapes {
            let shape_name = match source.blocks[shape].get_field("Name") {
                Some(NifValue::String(n)) => n.trim_end_matches('\0').to_string(),
                _ => String::new(),
            };
            let Some(kept) = cut_shape(&mut source, shape, part.sides).map_err(|e| format!("{shape_name}: {e}"))? else { continue };
            let skin = skin_of(&source, shape).expect("cut_shape checked the skin");
            // The source skeleton stays behind: the skin is rebound to the output's root-level bone nodes below.
            source.blocks[skin].set_field("Skeleton Root", NifValue::Ref(-1));
            source.blocks[skin].set_field("Num Bones", NifValue::UInt(0));
            source.blocks[skin].set_field("Bones", NifValue::Array(Vec::new()));
            let copied = copy_blocks(&source, &[shape], &mut out, Some(0))[&shape];
            let block = &out.blocks[copied];
            report.push(ArmShape { name: shape_name, vertices: array(block.get_field("Vertex Data")).len(), triangles: array(block.get_field("Triangles")).len(), bones: kept.len() });
            skins.push((skin_of(&out, copied).expect("copied with its skin"), kept));
        }
    }
    if skins.is_empty() {
        return Err("no arm triangles".into());
    }

    let mut nodes: Vec<(String, usize)> = Vec::new();
    for (skin, kept) in &skins {
        let mut bones = Vec::with_capacity(kept.len());
        for bone in kept {
            let node = match nodes.iter().find(|(n, _)| n.eq_ignore_ascii_case(bone)) {
                Some((_, id)) => *id,
                None => {
                    let id = out.add_block("NiNode", Some(bone_node(bone)));
                    let NifValue::Array(children) = out.blocks[0].fields.entry("Children".into()).or_insert(NifValue::Array(Vec::new())) else { unreachable!() };
                    children.push(NifValue::Ref(id as i32));
                    nodes.push((bone.clone(), id));
                    id
                }
            };
            bones.push(NifValue::Ref(node as i32));
        }
        out.blocks[*skin].set_field("Skeleton Root", NifValue::Ref(0));
        out.blocks[*skin].set_field("Num Bones", NifValue::UInt(bones.len() as u64));
        out.blocks[*skin].set_field("Bones", NifValue::Array(bones));
    }
    let children = array(out.blocks[0].get_field("Children")).len() as u64;
    out.blocks[0].set_field("Num Children", NifValue::UInt(children));
    out.blocks[0].set_field("Name", NifValue::String(name.to_string()));
    out.rebuild_header();
    Ok((out, report))
}

fn bone_node(name: &str) -> IndexMap<String, NifValue> {
    IndexMap::from([
        ("Name".to_string(), NifValue::String(name.to_string())),
        ("Flags".to_string(), NifValue::UInt(14)),
        ("Translation".to_string(), NifValue::Vec3([0.0; 3])),
        ("Rotation".to_string(), NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]])),
        ("Scale".to_string(), NifValue::Float(1.0)),
        ("Controller".to_string(), NifValue::Ref(-1)),
        ("Collision Object".to_string(), NifValue::Ref(-1)),
        ("Num Children".to_string(), NifValue::UInt(0)),
        ("Children".to_string(), NifValue::Array(Vec::new())),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(nif: &mut NifFile, name: &str) -> usize {
        nif.add_block("NiNode", Some(IndexMap::from([("Name".to_string(), NifValue::String(name.into()))])))
    }

    fn vertex(weights: &[(u64, f64)]) -> NifValue {
        let mut w: Vec<NifValue> = weights.iter().map(|(_, w)| NifValue::Float(*w)).collect();
        let mut i: Vec<NifValue> = weights.iter().map(|(b, _)| NifValue::UInt(*b)).collect();
        w.resize(4, NifValue::Float(0.0));
        i.resize(4, NifValue::UInt(0));
        NifValue::Struct(IndexMap::from([
            ("Vertex".to_string(), NifValue::Vec3([0.0; 3])),
            ("Bone Weights".to_string(), NifValue::Array(w)),
            ("Bone Indices".to_string(), NifValue::Array(i)),
        ]))
    }

    fn tri(t: [u64; 3]) -> NifValue {
        NifValue::Struct(IndexMap::from([("v1".into(), NifValue::UInt(t[0])), ("v2".into(), NifValue::UInt(t[1])), ("v3".into(), NifValue::UInt(t[2]))]))
    }

    /// Bones: 0 Spine2, 1 LArm_Hand, 2 RArm_Hand, 3 RArm_Collarbone, 4 RArm_ShoulderFat_skin (not a 1stperson bone).
    fn body() -> NifFile {
        let mut nif = NifFile::new("fo4");
        let bones: Vec<usize> = ["SPINE2", "LArm_Hand", "RArm_Hand", "RArm_Collarbone", "RArm_ShoulderFat_skin"].iter().map(|n| node(&mut nif, n)).collect();
        let data = nif.add_block("BSSkin::BoneData", Some(IndexMap::from([(
            "Bone List".to_string(),
            NifValue::Array((0..5).map(|i| NifValue::Struct(IndexMap::from([("Translation".to_string(), NifValue::Vec3([i as f32, 0.0, 0.0]))]))).collect()),
        )])));
        let skin = nif.add_block("BSSkin::Instance", Some(IndexMap::from([
            ("Data".to_string(), NifValue::Ref(data as i32)),
            ("Skeleton Root".to_string(), NifValue::Ref(0)),
            ("Bones".to_string(), NifValue::Array(bones.iter().map(|b| NifValue::Ref(*b as i32)).collect())),
        ])));
        let vertices = vec![
            vertex(&[(0, 1.0)]),                     // 0 torso
            vertex(&[(1, 1.0)]),                     // 1-3 left hand
            vertex(&[(1, 0.6), (0, 0.4)]),
            vertex(&[(1, 1.0)]),
            vertex(&[(2, 0.75), (4, 0.25)]),         // 4-6 right hand, one with a non-1stperson helper
            vertex(&[(2, 1.0)]),
            vertex(&[(2, 1.0)]),
            vertex(&[(3, 0.6), (2, 0.4)]),           // 7 collarbone: not an arm side
        ];
        let shape = nif.add_block("BSSubIndexTriShape", Some(IndexMap::from([
            ("Name".to_string(), NifValue::String("Body:0".into())),
            ("Skin".to_string(), NifValue::Ref(skin as i32)),
            ("Vertex Data".to_string(), NifValue::Array(vertices)),
            // torso, left, right, mixed left/right, right with the collarbone vertex
            ("Triangles".to_string(), NifValue::Array(vec![tri([0, 1, 2]), tri([1, 2, 3]), tri([4, 5, 6]), tri([1, 5, 6]), tri([4, 5, 7])])),
            ("Segment Data".to_string(), NifValue::Struct(IndexMap::new())),
        ])));
        let mut children = vec![NifValue::Ref(shape as i32)];
        children.extend(bones.iter().map(|b| NifValue::Ref(*b as i32)));
        nif.blocks[0].set_field("Children", NifValue::Array(children));
        nif
    }

    fn segments(nif: &NifFile, shape: usize) -> Vec<(i64, i64)> {
        array(nif.blocks[shape].get_field("Segment"))
            .iter()
            .map(|s| match s {
                NifValue::Struct(f) => (f["Start Index"].as_i64(), f["Num Primitives"].as_i64()),
                _ => (-1, -1),
            })
            .collect()
    }

    #[test]
    fn keeps_same_side_arm_triangles_right_first_in_the_vanilla_slots() {
        let source = body();
        let (out, report) = first_person_arms("Arms", &[ArmPart { nif: &source, shape: Some("Body:0"), sides: &[Side::Left, Side::Right] }]).unwrap();
        assert_eq!(report, vec![ArmShape { name: "Body:0".into(), vertices: 6, triangles: 2, bones: 2 }]);
        let shape = out.blocks.iter().find(|b| b.type_name == "BSSubIndexTriShape").unwrap().block_id;
        assert_eq!(segments(&out, shape), vec![(0, 0), (0, 0), (0, 1), (0, 0), (3, 1)]);
        assert!(out.blocks[shape].get_field("Segment Data").is_none());
        let first = triangle(&array(out.blocks[shape].get_field("Triangles"))[0]);
        let bones = bone_names(&out, skin_of(&out, shape).unwrap());
        assert_eq!(bones, ["LArm_Hand", "RArm_Hand"], "palette in first-use order over the kept vertices");
        let vertices = array(out.blocks[shape].get_field("Vertex Data"));
        assert_eq!(vertex_weights(&vertices[first[0]])[..2], [(1, 1.0), (0, 0.0)], "the helper's quarter folds into RArm_Hand");
        assert_eq!(vertex_weights(&vertices[1])[..2], [(0, 1.0), (0, 0.0)], "the torso share of a 0.6 left vertex goes");
        // Root: the shape and one node per kept bone; the source skeleton and torso bones are gone.
        let root: Vec<String> = array(out.blocks[0].get_field("Children")).iter().map(|c| match c {
            NifValue::Ref(id) => out.blocks[*id as usize].type_name.clone(),
            _ => String::new(),
        }).collect();
        assert_eq!(root, ["BSSubIndexTriShape", "NiNode", "NiNode"]);
        assert_eq!(out.blocks.len(), 6, "root, shape, skin, bone data, two bones");
        let data = out.ref_index(skin_of(&out, shape).unwrap(), "Data").unwrap();
        let list: Vec<f32> = array(out.blocks[data].get_field("Bone List")).iter().map(|b| match b {
            NifValue::Struct(f) => match f["Translation"] { NifValue::Vec3(v) => v[0], _ => -1.0 },
            _ => -1.0,
        }).collect();
        assert_eq!(list, [1.0, 2.0], "binds follow their bones");
    }

    #[test]
    fn one_side_only_and_shared_bone_nodes_across_parts() {
        let source = body();
        let parts = [
            ArmPart { nif: &source, shape: Some("Body:0"), sides: &[Side::Right] },
            ArmPart { nif: &source, shape: None, sides: &[Side::Right] },
        ];
        let (out, report) = first_person_arms("Arms", &parts).unwrap();
        assert_eq!(report.iter().map(|s| s.triangles).collect::<Vec<_>>(), [1, 1]);
        assert_eq!(out.blocks.iter().filter(|b| b.type_name == "NiNode").count(), 1, "both skins bind the one RArm_Hand node");
    }

    #[test]
    fn bone_space_scale_moves_vertices_and_binds_together() {
        let mut nif = body();
        scale_bone_space(&mut nif, 0.5);
        let data = nif.blocks.iter().find(|b| b.type_name == "BSSkin::BoneData").unwrap();
        let NifValue::Struct(bone) = &array(data.get_field("Bone List"))[2] else { panic!() };
        assert_eq!(bone["Translation"], NifValue::Vec3([1.0, 0.0, 0.0]));
        let mut nif = NifFile::new("fo4");
        let vertex = NifValue::Struct(IndexMap::from([("Vertex".to_string(), NifValue::Vec3([4.0, 2.0, 0.0]))]));
        let shape = nif.add_block("BSTriShape", Some(IndexMap::from([("Vertex Data".to_string(), NifValue::Array(vec![vertex]))])));
        scale_bone_space(&mut nif, 0.5);
        let NifValue::Struct(vertex) = &array(nif.blocks[shape].get_field("Vertex Data"))[0] else { panic!() };
        assert_eq!(vertex["Vertex"], NifValue::Vec3([2.0, 1.0, 0.0]));
    }

    #[test]
    fn first_person_bone_names() {
        assert!(is_first_person_bone("RArm_Finger53") && is_first_person_bone("larm_upperarm_skin") && is_first_person_bone("LArm_Collarbone"));
        assert!(!is_first_person_bone("RArm_Finger63") && !is_first_person_bone("RArm_ShoulderFat_skin") && !is_first_person_bone("SPINE2"));
        assert_eq!((arm_side("LArm_Hand"), arm_side("RArm_Collarbone"), arm_side("Arm_Hand")), (Some(Side::Left), None, None));
    }

    #[test]
    fn a_creature_bind_is_not_a_human_arm() {
        let human = body();
        assert!(is_human_arm(&[ArmPart { nif: &human, shape: None, sides: &[] }], &human));
        let mut creature = body();
        let data = creature.blocks.iter().position(|b| b.type_name == "BSSkin::BoneData").unwrap();
        let NifValue::Array(list) = creature.blocks[data].fields.get_mut("Bone List").unwrap() else { panic!() };
        list[2] = NifValue::Struct(IndexMap::from([("Translation".to_string(), NifValue::Vec3([30.0, 0.0, 0.0]))]));
        assert!(!is_human_arm(&[ArmPart { nif: &creature, shape: None, sides: &[] }], &human));
    }
}
