//! The two rest poses differ by centimetres (the SF elbow and wrist sit 13 and 20 cm lower and inward), so FO4 vertices
//! cannot keep their positions under Starfield binds. Each vertex moves by the weight blend of per-segment affine deltas:
//! a segment (bone to tip joint) is translated onto the SF joint, swung onto the SF bone direction and stretched to the
//! SF length, so neighbouring segments agree at the shared joint.

use std::collections::HashMap;
use std::path::Path;

use havok_native::starfield_anim::rig::RigData;

use crate::fo76_collision::HAVOK_SCALE;
use crate::model::{NifBlock, NifFile, NifValue};
use crate::skeleton_repose::{
    BindMatrix, local_of, mat4_affine_inverse, mat4_mul, node_order_and_parents,
    skeleton_world_by_name,
};

/// FO4 bone → SF bone, left side; `mirrored` adds the right side. FO4 bones not listed (the
/// `_skin` helpers, fat/breast/butt bones, ...) re-parent to their nearest listed FO4 ancestor.
const LEFT_AND_CENTRE: &[(&str, &str)] = &[
    ("Root", "Root"),
    ("COM", "COM"),
    ("Pelvis", "C_Hips"),
    ("SPINE1", "C_Spine"),
    ("SPINE2", "C_Spine1"),
    ("Chest", "C_Chest"),
    ("Neck", "C_Neck"),
    ("Neck_skin", "C_Neck_Twist"),
    ("Neck1_skin", "C_Neck1"),
    ("HEAD", "C_Head"),
    ("WEAPON", "Weapon"),
    ("WeaponLeft", "WeaponLeft"),
    ("L_RibHelper", "C_Chest"),
    ("LLeg_Thigh", "L_Thigh"),
    ("LLeg_Thigh_skin", "L_Thigh_Twist"),
    ("LLeg_Thigh_Low_skin", "L_Thigh_Twist1"),
    ("LLeg_Calf", "L_Calf"),
    ("LLeg_Foot", "L_Foot"),
    ("LLeg_Toe1", "L_Toe"),
    ("LArm_Collarbone", "L_Clavicle"),
    ("LArm_UpperArm", "L_Biceps"),
    ("LArm_UpperTwist1", "L_Biceps_Twist"),
    ("LArm_UpperTwist2", "L_Biceps_Twist1"),
    ("LArm_ForeArm1", "L_Forearm"),
    ("LArm_ForeArm2", "L_Wrist_Twist"),
    ("LArm_ForeArm3", "L_Wrist_Twist1"),
    ("LArm_ForeArm3_skin", "L_Wrist_Twist2"),
    ("LArm_Hand", "L_Wrist"),
];

/// FO4 power armor skeleton: the human bone names plus these plate bones, left side. Each rides the SF bone of the limb
/// segment it hangs from, the pauldrons the clavicle (in FO4 they hang off `Chest` through `Pauldron_Armor`). The bigger
/// PA proportions shrink onto the human rig through the shared segment deltas.
const POWER_ARMOR_LEFT_AND_CENTRE: &[(&str, &str)] = &[
    ("Pelvis_Armor", "C_Hips"),
    ("Helmet_Armor", "C_Head"),
    ("Pauldron_Armor", "C_Chest"),
    ("Back_Armor", "C_Chest"),
    ("Tank_Armor", "C_Chest"),
    ("L_Pauldron", "L_Clavicle"),
    ("LArm_UpperArm_Armor", "L_Biceps"),
    ("LArm_ForeArm_Armor", "L_Forearm"),
    ("LLeg_Thigh_Armor", "L_Thigh"),
    ("LLeg_Calf_Armor1", "L_Calf"),
    ("LLeg_Calf_Armor2", "L_Calf"),
];

/// FO4 `LArm_Finger{N}{1..3}` → SF `L_{name}`, `L_{name}1`, `L_{name}2`.
const FINGERS: &[(u8, &str)] = &[(1, "Thumb"), (2, "Index"), (3, "Middle"), (4, "Ring"), (5, "Pinky")];

/// SF bone → tip joint defining its segment delta (`None`: translation only). SF bones not
/// listed (twist bones, last phalanges, Weapon, ...) use their nearest listed rig ancestor.
const LEFT_AND_CENTRE_SEGMENTS: &[(&str, Option<&str>)] = &[
    ("Root", None),
    ("COM", None),
    ("C_Hips", None),
    ("C_Spine", Some("C_Spine1")),
    ("C_Spine1", Some("C_Chest")),
    ("C_Chest", Some("C_Neck")),
    ("C_Neck", Some("C_Head")),
    ("C_Head", None),
    ("L_Thigh", Some("L_Calf")),
    ("L_Calf", Some("L_Foot")),
    ("L_Foot", Some("L_Toe")),
    ("L_Clavicle", Some("L_Biceps")),
    ("L_Biceps", Some("L_Forearm")),
    ("L_Forearm", Some("L_Wrist")),
    ("L_Wrist", Some("L_Middle")),
];

fn mirrored(name: &str) -> String {
    for (left, right) in [("LArm_", "RArm_"), ("LLeg_", "RLeg_"), ("L_", "R_")] {
        if let Some(rest) = name.strip_prefix(left) {
            return format!("{right}{rest}");
        }
    }
    name.to_string()
}

pub(crate) fn fo4_to_sf_pairs() -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = LEFT_AND_CENTRE
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
    for (finger, name) in FINGERS {
        for (joint, suffix) in ["", "1", "2"].iter().enumerate() {
            pairs.push((format!("LArm_Finger{finger}{}", joint + 1), format!("L_{name}{suffix}")));
        }
    }
    // After the human pairs: a segment joint's FO4 counterpart is the first pair naming its SF bone.
    pairs.extend(POWER_ARMOR_LEFT_AND_CENTRE.iter().map(|(a, b)| (a.to_string(), b.to_string())));
    let right: Vec<_> = pairs
        .iter()
        .map(|(a, b)| (mirrored(a), mirrored(b)))
        .filter(|pair| !pairs.contains(pair))
        .collect();
    pairs.extend(right);
    pairs
}

fn segments() -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = LEFT_AND_CENTRE_SEGMENTS
        .iter()
        .map(|(a, b)| (a.to_string(), b.map(str::to_string)))
        .collect();
    for (_, name) in FINGERS {
        out.push((format!("L_{name}"), Some(format!("L_{name}1"))));
        out.push((format!("L_{name}1"), Some(format!("L_{name}2"))));
    }
    let right: Vec<_> = out
        .iter()
        .map(|(a, b)| (mirrored(a), b.as_deref().map(mirrored)))
        .filter(|segment| !out.contains(segment))
        .collect();
    out.extend(right);
    out
}

pub struct SfHumanRig {
    /// Lowercase FO4 bone → FO4 skeleton world, translation in FO4 units.
    fo4_world: HashMap<String, BindMatrix>,
    fo4_parent: HashMap<String, String>,
    /// Lowercase FO4 bone → SF rig bone name (only targets present in the rig).
    direct: HashMap<String, String>,
    /// SF rig bone name → (rig world in metres, per-bone FO4-model-metres → SF-model delta).
    sf: HashMap<String, (BindMatrix, BindMatrix)>,
}

pub(crate) struct SkinnedVertices {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub tangents: Vec<[f32; 3]>,
    pub bitangents: Vec<[f32; 3]>,
    /// Per vertex `(palette index, weight)`, weights sum to 1, heaviest first.
    pub influences: Vec<Vec<(usize, f32)>>,
    pub bones: Vec<String>,
    /// SF inverse binds (model metres → bone space), parallel to `bones`.
    pub binds: Vec<BindMatrix>,
    /// FO4 weight mass that reached its SF bone through the ancestor fallback.
    pub fallback_mass: f64,
    pub total_mass: f64,
}

impl SfHumanRig {
    pub fn load(sf_rig: &Path, fo4_skeleton: &Path) -> Result<Self, String> {
        let rig = havok_native::starfield_anim::rig::parse_rig(sf_rig).map_err(|e| e.to_string())?;
        let skeleton = NifFile::load(fo4_skeleton.to_path_buf()).map_err(|e| e.to_string())?;
        Self::from_parts(&rig, &skeleton)
    }

    /// A creature rig built from its own FO4 skeleton (same bone names, reference pose = FO4
    /// pose in metres): identity bone map, no rebind.
    pub fn load_creature(rig: &Path) -> Result<Self, String> {
        Ok(Self::creature(&havok_native::starfield_anim::rig::parse_rig(rig).map_err(|e| e.to_string())?))
    }

    pub fn creature(rig: &RigData) -> Self {
        let sf_world = rig_worlds(rig);
        let lower: Vec<String> = rig.bone_names.iter().map(|n| n.to_ascii_lowercase()).collect();
        let fo4_world = lower
            .iter()
            .zip(&sf_world)
            .map(|(name, world)| {
                let mut fo4 = *world;
                for row in fo4.iter_mut().take(3) {
                    row[3] *= HAVOK_SCALE as f64;
                }
                (name.clone(), fo4)
            })
            .collect();
        let fo4_parent = rig
            .parent_indices
            .iter()
            .enumerate()
            .filter(|(_, parent)| **parent >= 0)
            .map(|(index, parent)| (lower[index].clone(), lower[*parent as usize].clone()))
            .collect();
        let direct = lower.iter().cloned().zip(rig.bone_names.iter().cloned()).collect();
        let identity = affine(&IDENTITY, [0.0; 3]);
        let sf = rig.bone_names.iter().cloned().zip(sf_world.into_iter().map(|w| (w, identity))).collect();
        Self { fo4_world, fo4_parent, direct, sf }
    }

    pub fn from_parts(rig: &RigData, fo4_skeleton: &NifFile) -> Result<Self, String> {
        let sf_world = rig_worlds(rig);
        let sf_index: HashMap<&str, usize> =
            rig.bone_names.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();

        let fo4_world = skeleton_world_by_name(fo4_skeleton);
        let (_, parents) = node_order_and_parents(fo4_skeleton);
        let fo4_parent = parents
            .iter()
            .filter_map(|(child, parent)| {
                Some((
                    block_name(&fo4_skeleton.blocks[*child])?.to_ascii_lowercase(),
                    block_name(&fo4_skeleton.blocks[*parent])?.to_ascii_lowercase(),
                ))
            })
            .collect();

        let pairs = fo4_to_sf_pairs();
        let direct: HashMap<String, String> = pairs
            .iter()
            .filter(|(_, sf)| sf_index.contains_key(sf.as_str()))
            .map(|(fo4, sf)| (fo4.to_ascii_lowercase(), sf.clone()))
            .collect();
        let fo4_joint = |sf_bone: &str| -> Result<[f64; 3], String> {
            let fo4 = pairs
                .iter()
                .find(|(_, sf)| sf == sf_bone)
                .map(|(fo4, _)| fo4.to_ascii_lowercase())
                .ok_or_else(|| format!("no FO4 counterpart for SF segment joint {sf_bone}"))?;
            let world = fo4_world
                .get(&fo4)
                .ok_or_else(|| format!("FO4 skeleton is missing {fo4}"))?;
            Ok([0, 1, 2].map(|r| world[r][3] / HAVOK_SCALE as f64))
        };
        let sf_joint = |i: usize| [0, 1, 2].map(|r| sf_world[i][r][3]);

        let mut segment_delta: HashMap<usize, BindMatrix> = HashMap::new();
        for (bone, tip) in segments() {
            let Some(&index) = sf_index.get(bone.as_str()) else {
                continue;
            };
            let (a, sa) = (fo4_joint(&bone)?, sf_joint(index));
            let linear = match tip.as_deref().and_then(|tip| sf_index.get(tip).map(|i| (tip, *i))) {
                Some((tip, tip_index)) => {
                    let (b, sb) = (fo4_joint(tip)?, sf_joint(tip_index));
                    segment_linear(sub(b, a), sub(sb, sa))?
                }
                None => IDENTITY,
            };
            let offset = sub(sa, mul3(&linear, a));
            segment_delta.insert(index, affine(&linear, offset));
        }

        let mut sf = HashMap::new();
        for (index, name) in rig.bone_names.iter().enumerate() {
            let mut owner = index as i32;
            while owner >= 0 && !segment_delta.contains_key(&(owner as usize)) {
                owner = rig.parent_indices[owner as usize];
            }
            if owner >= 0 {
                sf.insert(name.clone(), (sf_world[index], segment_delta[&(owner as usize)]));
            }
        }
        Ok(Self { fo4_world, fo4_parent, direct, sf })
    }

    /// `Some((sf bone, via fallback))` for the FO4 bone or its nearest mapped ancestor.
    pub(crate) fn resolve(&self, fo4_bone: &str) -> Option<(&str, bool)> {
        let mut name = fo4_bone.to_ascii_lowercase();
        let mut fallback = false;
        loop {
            if let Some(sf) = self.direct.get(&name).filter(|sf| self.sf.contains_key(*sf)) {
                return Some((sf, fallback));
            }
            name = self.fo4_parent.get(&name)?.clone();
            fallback = true;
        }
    }

    fn nearest(&self, world: &BindMatrix) -> Option<&str> {
        let distance = |w: &BindMatrix| (0..3).map(|r| (w[r][3] - world[r][3]).powi(2)).sum::<f64>();
        self.fo4_world
            .iter()
            .filter_map(|(name, w)| self.direct.get(name).filter(|sf| self.sf.contains_key(*sf)).map(|sf| (distance(w), sf.as_str())))
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, sf)| sf)
    }

    /// Lowercase SF rig bone → (rig world, SF-model → FO4-model delta), metres: the inverse of
    /// the deltas `rebind` uses, for Starfield apparel skinned onto the FO4 skeleton.
    pub(crate) fn sf_to_fo4(&self) -> Result<HashMap<String, (BindMatrix, BindMatrix)>, String> {
        self.sf
            .iter()
            .map(|(name, (world, delta))| {
                let inverse = mat4_affine_inverse(delta)
                    .ok_or_else(|| format!("singular segment delta for {name}"))?;
                Ok((name.to_ascii_lowercase(), (*world, inverse)))
            })
            .collect()
    }

    /// `positions` are shape-local metres (already divided by `HAVOK_SCALE`); returns `Ok(None)` for an unskinned shape.
    pub(crate) fn rebind(
        &self,
        nif: &NifFile,
        shape: &NifBlock,
        positions: &[[f32; 3]],
        normals: &[[f32; 3]],
        tangents: &[[f32; 3]],
        bitangents: &[[f32; 3]],
    ) -> Result<Option<SkinnedVertices>, String> {
        let Some(instance) = reference(shape.get_field("Skin")).and_then(|id| nif.get_block(id))
        else {
            return Ok(None);
        };
        if instance.type_name != "BSSkin::Instance" {
            return Err(format!("unsupported FO4 skin block {}", instance.type_name));
        }
        let data = reference(instance.get_field("Data"))
            .and_then(|id| nif.get_block(id))
            .ok_or("FO4 skin has no BSSkin::BoneData")?;
        let (Some(NifValue::Array(bone_refs)), Some(NifValue::Array(bind_list))) =
            (instance.get_field("Bones"), data.get_field("Bone List"))
        else {
            return Err("FO4 skin has no bones or binds".into());
        };
        if bone_refs.len() != bind_list.len() {
            return Err("FO4 skin bone and bind counts disagree".into());
        }
        let nif_worlds = skeleton_world_by_name(nif);

        let mut source = Vec::with_capacity(bone_refs.len());
        let mut fallback_skin_to_model = None;
        for (bone, bind) in bone_refs.iter().zip(bind_list) {
            let name = reference(Some(bone))
                .and_then(|id| nif.get_block(id))
                .and_then(block_name)
                .ok_or("FO4 skin bone has no named node")?;
            let NifValue::Struct(fields) = bind else {
                return Err("invalid FO4 bind".into());
            };
            let mut block = NifBlock::new(0, "NiNode");
            block.fields = fields.clone();
            let lower = name.to_ascii_lowercase();
            let world = self.fo4_world.get(&lower).or_else(|| nif_worlds.get(&lower));
            let skin_to_model = world.map(|w| mat4_mul(w, &local_of(&block)));
            if fallback_skin_to_model.is_none() {
                fallback_skin_to_model = skin_to_model;
            }
            // Bones the FO4 skeleton lacks (outfit CLOTH_Bone_* chains, flat under the NIF root) take
            // the mapped skeleton bone nearest their bind position.
            let (target, via_fallback) = self
                .resolve(&name)
                .or_else(|| self.nearest(nif_worlds.get(&lower)?).map(|sf| (sf, true)))
                .ok_or_else(|| format!("FO4 skin bone {name} has no Starfield counterpart"))?;
            source.push((skin_to_model, target.to_string(), via_fallback));
        }
        let fallback_skin_to_model =
            fallback_skin_to_model.ok_or("no FO4 skin bone is in the FO4 skeleton")?;

        let entries = value_array(shape.get_field("Vertex Data"));
        if entries.len() != positions.len() {
            return Err("FO4 vertex data and extracted positions disagree".into());
        }
        let mut out = SkinnedVertices {
            positions: Vec::with_capacity(positions.len()),
            normals: Vec::with_capacity(positions.len()),
            tangents: Vec::with_capacity(positions.len()),
            bitangents: Vec::with_capacity(positions.len()),
            influences: Vec::with_capacity(positions.len()),
            bones: Vec::new(),
            binds: Vec::new(),
            fallback_mass: 0.0,
            total_mass: 0.0,
        };
        let mut vertex_slots = Vec::with_capacity(entries.len());
        for entry in entries {
            let NifValue::Struct(fields) = entry else {
                return Err("invalid FO4 vertex".into());
            };
            let indices = value_array(fields.get("Bone Indices"));
            let weights = value_array(fields.get("Bone Weights"));
            let mut slots: Vec<(usize, f64)> = Vec::new();
            for (index, weight) in indices.iter().zip(weights) {
                let weight = number(weight).unwrap_or(0.0);
                let index = index.as_i64() as usize;
                if weight.is_finite() && weight > 0.0 && index < source.len() {
                    slots.push((index, weight));
                }
            }
            vertex_slots.push(slots);
        }
        repair_unweighted_vertices(&mut vertex_slots, positions)?;
        let mut palette: HashMap<String, usize> = HashMap::new();
        for (vertex, slots) in vertex_slots.into_iter().enumerate() {
            let total: f64 = slots.iter().map(|(_, w)| w).sum();
            let mut position = [0.0; 3];
            let (mut normal, mut tangent, mut bitangent) = ([0.0; 3], [0.0; 3], [0.0; 3]);
            let mut merged: Vec<(usize, f32)> = Vec::new();
            for (index, weight) in slots {
                let weight = weight / total;
                let (skin_to_model, target, via_fallback) = &source[index];
                out.total_mass += weight;
                if *via_fallback {
                    out.fallback_mass += weight;
                }
                let (world, delta) = &self.sf[target];
                let to_model = skin_to_model.unwrap_or(fallback_skin_to_model);
                let mut model = [0.0; 3];
                for r in 0..3 {
                    model[r] = to_model[r][3] / HAVOK_SCALE as f64
                        + (0..3).map(|c| to_model[r][c] * positions[vertex][c] as f64).sum::<f64>();
                }
                let moved = apply(delta, model);
                let rotation = mat4_mul(&rotation_of(delta), &to_model);
                for axis in 0..3 {
                    position[axis] += moved[axis] * weight;
                }
                accumulate(&mut normal, &rotation, normals[vertex], weight);
                accumulate(&mut tangent, &rotation, tangents[vertex], weight);
                accumulate(&mut bitangent, &rotation, bitangents[vertex], weight);
                let slot = *palette.entry(target.clone()).or_insert_with(|| {
                    out.bones.push(target.clone());
                    out.binds.push(mat4_affine_inverse(world).expect("rig worlds are rigid"));
                    out.bones.len() - 1
                });
                match merged.iter_mut().find(|(bone, _)| *bone == slot) {
                    Some((_, value)) => *value += weight as f32,
                    None => merged.push((slot, weight as f32)),
                }
            }
            merged.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            out.positions.push(position.map(|v| v as f32));
            out.normals.push(normalized(normal));
            out.tangents.push(normalized(tangent));
            out.bitangents.push(normalized(bitangent));
            out.influences.push(merged);
        }
        if out.bones.len() > u16::MAX as usize {
            return Err("Starfield skin palette exceeds u16 bone indices".into());
        }
        Ok(Some(out))
    }
}

/// Stray armour vertices with no usable weight (all-zero, NaN or out-of-palette) take the weights of the nearest weighted
/// vertex so they follow their neighbours.
fn repair_unweighted_vertices(slots: &mut [Vec<(usize, f64)>], positions: &[[f32; 3]]) -> Result<(), String> {
    let weighted: Vec<usize> = (0..slots.len()).filter(|&v| !slots[v].is_empty()).collect();
    for vertex in 0..slots.len() {
        if !slots[vertex].is_empty() {
            continue;
        }
        let distance = |other: usize| (0..3).map(|a| (positions[other][a] - positions[vertex][a]).powi(2)).sum::<f32>();
        let nearest = weighted
            .iter()
            .copied()
            .min_by(|a, b| distance(*a).total_cmp(&distance(*b)))
            .ok_or("FO4 skinned shape has no weighted vertex")?;
        slots[vertex] = slots[nearest].clone();
    }
    Ok(())
}

const IDENTITY: [[f64; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

fn segment_linear(fo4: [f64; 3], sf: [f64; 3]) -> Result<[[f64; 3]; 3], String> {
    let (len_a, len_b) = (length(fo4), length(sf));
    if len_a < 1e-6 || len_b < 1e-6 {
        return Err("degenerate skeleton segment".into());
    }
    let (u, v) = (fo4.map(|x| x / len_a), sf.map(|x| x / len_b));
    let axis = cross(u, v);
    let c = dot(u, v);
    if c < -0.999 {
        return Err("skeleton segments point in opposite directions".into());
    }
    let k = [[0.0, -axis[2], axis[1]], [axis[2], 0.0, -axis[0]], [-axis[1], axis[0], 0.0]];
    let mut swing = IDENTITY;
    for r in 0..3 {
        for col in 0..3 {
            let k2: f64 = (0..3).map(|i| k[r][i] * k[i][col]).sum();
            swing[r][col] += k[r][col] + k2 / (1.0 + c);
        }
    }
    let stretch = len_b / len_a - 1.0;
    let mut out = [[0.0; 3]; 3];
    for r in 0..3 {
        for col in 0..3 {
            let s: f64 = (0..3)
                .map(|i| swing[r][i] * (f64::from(i == col) + stretch * u[i] * u[col]))
                .sum();
            out[r][col] = s;
        }
    }
    Ok(out)
}

pub(crate) fn rig_worlds(rig: &RigData) -> Vec<BindMatrix> {
    let mut world: Vec<BindMatrix> = Vec::with_capacity(rig.bone_names.len());
    for (index, pose) in rig.reference_pose.iter().enumerate() {
        let local = quat_translation(pose.rotation_xyzw, pose.translation);
        let parent = rig.parent_indices[index];
        world.push(if parent >= 0 && (parent as usize) < index {
            mat4_mul(&world[parent as usize], &local)
        } else {
            local
        });
    }
    world
}

fn quat_translation(q: [f32; 4], t: [f32; 3]) -> BindMatrix {
    let [x, y, z, w] = q.map(f64::from);
    [
        [1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y - z * w), 2.0 * (x * z + y * w), t[0] as f64],
        [2.0 * (x * y + z * w), 1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z - x * w), t[1] as f64],
        [2.0 * (x * z - y * w), 2.0 * (y * z + x * w), 1.0 - 2.0 * (x * x + y * y), t[2] as f64],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn affine(linear: &[[f64; 3]; 3], offset: [f64; 3]) -> BindMatrix {
    let row = |r: usize| [linear[r][0], linear[r][1], linear[r][2], offset[r]];
    [row(0), row(1), row(2), [0.0, 0.0, 0.0, 1.0]]
}

/// Orthonormal part of a segment delta (its swing), used for normals and tangents.
fn rotation_of(delta: &BindMatrix) -> BindMatrix {
    let columns = [0, 1, 2].map(|c| normalize64([delta[0][c], delta[1][c], delta[2][c]]));
    let x = columns[0];
    let z = normalize64(cross(x, columns[1]));
    let y = cross(z, x);
    let row = |r: usize| [x[r], y[r], z[r], 0.0];
    [row(0), row(1), row(2), [0.0, 0.0, 0.0, 1.0]]
}

fn apply(m: &BindMatrix, p: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|r| m[r][3] + (0..3).map(|c| m[r][c] * p[c]).sum::<f64>())
}

fn mul3(m: &[[f64; 3]; 3], p: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|r| (0..3).map(|c| m[r][c] * p[c]).sum::<f64>())
}

fn accumulate(sum: &mut [f64; 3], m: &BindMatrix, v: [f32; 3], weight: f64) {
    for r in 0..3 {
        sum[r] += weight * (0..3).map(|c| m[r][c] * v[c] as f64).sum::<f64>();
    }
}

fn normalized(v: [f64; 3]) -> [f32; 3] {
    let len = length(v);
    if len < 1e-12 { [0.0, 0.0, 1.0] } else { v.map(|x| (x / len) as f32) }
}

fn normalize64(v: [f64; 3]) -> [f64; 3] {
    let len = length(v).max(1e-12);
    v.map(|x| x / len)
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn length(v: [f64; 3]) -> f64 {
    dot(v, v).sqrt()
}

fn reference(value: Option<&NifValue>) -> Option<usize> {
    match value {
        Some(NifValue::Ref(id)) if *id >= 0 => Some(*id as usize),
        _ => None,
    }
}

fn block_name(block: &NifBlock) -> Option<String> {
    match block.get_field("Name") {
        Some(NifValue::String(name)) => Some(name.trim_end_matches('\0').to_string()),
        _ => None,
    }
}

fn value_array(value: Option<&NifValue>) -> &[NifValue] {
    match value {
        Some(NifValue::Array(items)) => items,
        _ => &[],
    }
}

fn number(value: &NifValue) -> Option<f64> {
    match value {
        NifValue::Float(v) => Some(*v),
        NifValue::Int(v) => Some(*v as f64),
        NifValue::UInt(v) => Some(*v as f64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_delta_maps_both_fo4_joints_onto_sf_joints() {
        let (a, b) = ([0.0, 0.0, 1.0], [0.3, 0.1, 0.8]);
        let (sa, sb) = ([0.1, 0.0, 0.9], [0.2, -0.2, 0.6]);
        let linear = segment_linear(sub(b, a), sub(sb, sa)).unwrap();
        let delta = affine(&linear, sub(sa, mul3(&linear, a)));
        for (from, to) in [(a, sa), (b, sb)] {
            let got = apply(&delta, from);
            assert!((0..3).all(|i| (got[i] - to[i]).abs() < 1e-9), "{got:?} vs {to:?}");
        }
    }

    #[test]
    fn unweighted_vertices_inherit_nearest_weighted_neighbour() {
        let positions = [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [9.0, 0.0, 0.0]];
        let mut slots = vec![vec![(0, 1.0)], vec![(1, 0.5), (2, 0.5)], vec![]];
        repair_unweighted_vertices(&mut slots, &positions).unwrap();
        assert_eq!(slots[2], vec![(1, 0.5), (2, 0.5)]);
        assert!(repair_unweighted_vertices(&mut [vec![]], &[[0.0; 3]]).is_err());
    }

}
