//! FO3/FNV flags ripple through an `NiGeomMorpherController` (a flipbook of vertex offsets) on top
//! of their bone animation. FO4 has no vertex morphs on a static, so the ripple is replayed on extra
//! bones: each moving vertex hands its heaviest bone slot to a child of that bone, keyed in the
//! `Idle` sequence the parent bones already play; vertices that move alike share the child.

use indexmap::IndexMap;

use super::bone_remap::VertexInfluences;
use super::source::SkinTransform;
use super::{source_vec3, value_array, value_ref, value_u64};
use crate::model::{NifBlock, NifFile, NifValue, value_f64};

/// FO4's skin buffer holds 180 bones and a shape with more writes past its end when it is drawn. With exactly 180, last
/// frame's bones ask for a constant buffer size the game never creates, so one less is the most that draws.
const MAX_BONES: usize = 179;
/// A vertex that never moves further than this (game units) keeps its skin as it is.
const STILL: f32 = 0.01;

pub(super) struct RippleBones<'a> {
    pub refs: &'a mut Vec<usize>,
    pub names: &'a mut Vec<String>,
    pub transforms: &'a mut Vec<SkinTransform>,
}

struct Path {
    vertex: usize,
    parent: usize,
    weight: f32,
    /// Child-bone translation per sample time, in the parent bone's bind space.
    keys: Vec<[f32; 3]>,
}

/// Returns the bones added and the largest distance (game units) between a vertex's ripple and the one its bone replays.
pub(super) fn bake(
    nif: &mut NifFile,
    source_shape: &NifBlock,
    influences: &mut [VertexInfluences],
    bones: RippleBones<'_>,
) -> Option<(usize, f32)> {
    let morph = morpher(nif, source_shape)?;
    let (sequence_id, controller_id) = idle_sequence(nif)?;
    let stop = value_f64(nif.blocks[sequence_id].get_field("Stop Time"))? as f32;
    let data = nif.get_block(usize::try_from(value_ref(morph.get_field("Data"))?).ok()?)?;
    if value_u64(data.get_field("Relative Targets")) != Some(1) {
        return None;
    }
    let targets: Vec<Vec<[f32; 3]>> = value_array(data.get_field("Morphs"))
        .iter()
        .map(|entry| match entry {
            NifValue::Struct(fields) => value_array(fields.get("Vectors")).iter().filter_map(source_vec3).collect(),
            _ => Vec::new(),
        })
        .collect();
    let weights = morph_weights(nif, morph);
    let vertex_count = influences.len();
    // Morph 0 is the rest shape of a relative morph.
    if targets.len() != weights.len() || targets.iter().skip(1).any(|target| target.len() != vertex_count) {
        return None;
    }

    // The source controller clamps: the ripple plays once per Idle loop and holds its last frame.
    let mut times: Vec<f32> = weights.iter().flatten().map(|key| key.time).filter(|time| (0.0..=stop).contains(time)).collect();
    times.extend([0.0, stop]);
    times.sort_by(f32::total_cmp);
    times.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
    let offsets: Vec<Vec<[f32; 3]>> = times
        .iter()
        .map(|&time| {
            let mut frame = vec![[0.0f32; 3]; vertex_count];
            for (target, keys) in targets.iter().zip(&weights).skip(1) {
                let weight = sample(keys, time);
                if weight == 0.0 {
                    continue;
                }
                for (offset, delta) in frame.iter_mut().zip(target) {
                    for axis in 0..3 {
                        offset[axis] += weight * delta[axis];
                    }
                }
            }
            frame
        })
        .collect();

    // w·parent·(bind·v + u) adds parent·bind·offset when u = bind(offset)/w.
    // shortcut: the offset follows the heaviest bone's frame only; a vertex blended across bones that
    // turn apart gets it slightly off-axis. Give every slot its own child if that ever shows.
    let mut paths = Vec::new();
    for vertex in 0..vertex_count {
        if offsets.iter().all(|frame| length(frame[vertex]) <= STILL) {
            continue;
        }
        let Some(&(parent, weight)) = influences[vertex].slots.iter().max_by(|a, b| a.1.total_cmp(&b.1)) else {
            continue;
        };
        if weight <= 0.0 {
            continue;
        }
        let bind = bones.transforms[parent];
        let keys = offsets
            .iter()
            .map(|frame| sub(bind.transform_point(frame[vertex]), bind.transform_point([0.0; 3])).map(|value| value / weight))
            .collect();
        paths.push(Path { vertex, parent, weight, keys });
    }
    if paths.is_empty() {
        return None;
    }

    let budget = MAX_BONES.saturating_sub(bones.refs.len());
    let mut tolerance = 0.05f32;
    let clusters = loop {
        let clusters = cluster(&paths, tolerance);
        if clusters.len() <= budget {
            break clusters;
        }
        tolerance *= 2.0;
        if tolerance > 1000.0 {
            return None;
        }
    };

    let mut added = 0usize;
    let mut worst = 0.0f32;
    let mut tracks = Vec::new();
    for members in &clusters {
        let parent = paths[members[0]].parent;
        let mean: Vec<[f32; 3]> = (0..times.len())
            .map(|frame| {
                let mut sum = [0.0f32; 3];
                for &member in members {
                    for axis in 0..3 {
                        sum[axis] += paths[member].keys[frame][axis];
                    }
                }
                sum.map(|value| value / members.len() as f32)
            })
            .collect();
        for &member in members {
            let path = &paths[member];
            for (point, centre) in path.keys.iter().zip(&mean) {
                worst = worst.max(path.weight * length(sub(*point, *centre)));
            }
        }
        let keys = simplify(&times, &mean);
        // Front and back faces of a flag ripple alike: one bone serves both.
        let parent_ref = bones.refs[parent];
        let name = format!("{}_Ripple{:08X}", node_name(nif, parent_ref), track_hash(&keys));
        let node = match child_named(nif, parent_ref, &name) {
            Some(node) => node,
            None => {
                let node = add_child_node(nif, parent_ref, &name);
                tracks.push((node, name.clone(), keys));
                added += 1;
                node
            }
        };
        let index = match bones.refs.iter().position(|bone| *bone == node) {
            Some(index) => index,
            None => {
                let bind = bones.transforms[parent];
                bones.refs.push(node);
                bones.names.push(name);
                bones.transforms.push(bind);
                bones.refs.len() - 1
            }
        };
        for &member in members {
            let path = &paths[member];
            if let Some(slot) = influences[path.vertex].slots.iter_mut().find(|slot| slot.0 == path.parent) {
                slot.0 = index;
            }
        }
    }
    add_tracks(nif, sequence_id, controller_id, tracks);
    Some((added, worst))
}

/// Gives every unskinned shape that carries a vertex morph a skin of one bone (the shape's own transform) so [`bake`] can
/// replay its ripple, and adds the `Idle` sequence the bake keys into when the model has no controller manager.
pub(crate) fn skin_unskinned_morph_shapes(nif: &mut NifFile) -> usize {
    // A skeleton's morph shape is the face-animation driver (`HeadAnims:0`), not flag geometry.
    if is_skeleton(nif) {
        return 0;
    }
    let shapes: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| matches!(block.type_name.as_str(), "NiTriShape" | "BSTriShape"))
        // `##` weapon parts belong to the weapon-parts stage, which rigs their morph on its own bones (conv_anims rig_weapon_morphs).
        .filter(|block| !matches!(block.get_field("Name"), Some(NifValue::String(name)) if name.starts_with("##")))
        .filter(|block| {
            [block.get_field("Skin Instance"), block.get_field("Skin")]
                .into_iter()
                .flatten()
                .all(|skin| value_ref(Some(skin)).is_none_or(|id| id < 0))
        })
        .filter(|block| morpher(nif, block).is_some_and(|morph| relative_morph_vertices(nif, morph).is_some()))
        .map(|block| block.block_id)
        .collect();
    let mut skinned = 0;
    for shape in shapes {
        let morph = morpher(nif, &nif.blocks[shape]).expect("filtered above");
        let stop = value_f64(morph.get_field("Stop Time")).unwrap_or(0.0);
        let Some(vertex_count) = relative_morph_vertices(nif, morph) else { continue };
        let Some(parent) = nif.parent_map().get(&shape).copied() else { continue };
        if stop <= 0.0 || (idle_sequence(nif).is_none() && !add_idle_sequence(nif, stop)) {
            continue;
        }
        let shape_name = node_name(nif, shape);
        let bone = add_child_node(nif, parent, &format!("{shape_name}_RippleRoot"));
        nif.blocks[bone].set_field("Flags", NifValue::UInt(14));
        for field in ["Translation", "Rotation", "Scale"] {
            if let Some(value) = nif.blocks[shape].get_field(field).cloned() {
                nif.blocks[bone].set_field(field, value);
            }
        }
        let identity = SkinTransform::identity();
        let shape_block = &mut nif.blocks[shape];
        shape_block.set_field("Translation", NifValue::Vec3([0.0; 3]));
        shape_block.set_field("Rotation", NifValue::Matrix33(identity.rotation));
        shape_block.set_field("Scale", NifValue::Float(1.0));
        let transform = || {
            NifValue::Struct(IndexMap::from([
                ("Translation".to_string(), NifValue::Vec3([0.0; 3])),
                ("Rotation".to_string(), NifValue::Matrix33(identity.rotation)),
                ("Scale".to_string(), NifValue::Float(1.0)),
            ]))
        };
        let weights = (0..vertex_count)
            .map(|index| {
                NifValue::Struct(IndexMap::from([
                    ("Index".to_string(), NifValue::UInt(index as u64)),
                    ("Weight".to_string(), NifValue::Float(1.0)),
                ]))
            })
            .collect::<Vec<_>>();
        let sphere = nif.blocks[shape].get_field("Bounding Sphere").cloned().unwrap_or_else(|| {
            NifValue::Struct(IndexMap::from([
                ("Center".to_string(), NifValue::Vec3([0.0; 3])),
                ("Radius".to_string(), NifValue::Float(1.0)),
            ]))
        });
        let data = nif.add_block(
            "NiSkinData",
            Some(IndexMap::from([
                ("Skin Transform".to_string(), transform()),
                ("Num Bones".to_string(), NifValue::UInt(1)),
                (
                    "Bone List".to_string(),
                    NifValue::Array(vec![NifValue::Struct(IndexMap::from([
                        ("Skin Transform".to_string(), transform()),
                        ("Bounding Sphere".to_string(), sphere),
                        ("Num Vertices".to_string(), NifValue::UInt(vertex_count as u64)),
                        ("Vertex Weights".to_string(), NifValue::Array(weights)),
                    ]))]),
                ),
            ])),
        );
        // The source-rig conversion reads the weight lanes from a partition.
        let row = |values: [NifValue; 4]| NifValue::Array(values.to_vec());
        let partition = nif.add_block(
            "NiSkinPartition",
            Some(IndexMap::from([
                ("Num Partitions".to_string(), NifValue::UInt(1)),
                (
                    "Partitions".to_string(),
                    NifValue::Array(vec![NifValue::Struct(IndexMap::from([
                        ("Vertex Map".to_string(), NifValue::Array((0..vertex_count as u64).map(NifValue::UInt).collect())),
                        ("Bones".to_string(), NifValue::Array(vec![NifValue::UInt(0)])),
                        ("Bone Indices".to_string(), NifValue::Array(vec![row([0, 0, 0, 0].map(NifValue::UInt)); vertex_count])),
                        ("Vertex Weights".to_string(), NifValue::Array(vec![row([1.0, 0.0, 0.0, 0.0].map(NifValue::Float)); vertex_count])),
                    ]))]),
                ),
            ])),
        );
        let root = nif.header.footer_roots.iter().copied().find(|root| *root >= 0).unwrap_or(0);
        let instance = nif.add_block(
            "NiSkinInstance",
            Some(IndexMap::from([
                ("Data".to_string(), NifValue::Ref(data as i32)),
                ("Skin Partition".to_string(), NifValue::Ref(partition as i32)),
                ("Skeleton Root".to_string(), NifValue::Ref(root)),
                ("Num Bones".to_string(), NifValue::UInt(1)),
                ("Bones".to_string(), NifValue::Array(vec![NifValue::Ref(bone as i32)])),
            ])),
        );
        let field = if nif.blocks[shape].type_name == "BSTriShape" { "Skin" } else { "Skin Instance" };
        nif.blocks[shape].set_field(field, NifValue::Ref(instance as i32));
        skinned += 1;
    }
    skinned
}

fn is_skeleton(nif: &NifFile) -> bool {
    nif.blocks.iter().any(|block| match block.get_field("Name") {
        Some(NifValue::String(name)) => {
            (block.type_name == "NiNode" && name.starts_with("Bip01"))
                || (block.type_name == "NiIntegerExtraData" && name == "SkeletonID")
        }
        _ => false,
    })
}

/// The vertex count of a relative morph whose weights are keyed, if that is what `morph` drives.
fn relative_morph_vertices(nif: &NifFile, morph: &NifBlock) -> Option<usize> {
    let data = nif.get_block(usize::try_from(value_ref(morph.get_field("Data"))?).ok()?)?;
    if value_u64(data.get_field("Relative Targets")) != Some(1) {
        return None;
    }
    if !morph_weights(nif, morph).iter().any(|keys| keys.len() > 1) {
        return None;
    }
    value_u64(data.get_field("Num Vertices")).map(|count| count as usize).filter(|count| *count > 0)
}

/// Each morph target's weight keys: the controller's own interpolator, or, when that is a blend
/// slot, the keyed interpolator a sequence feeds it under the target's frame name.
fn morph_weights(nif: &NifFile, morph: &NifBlock) -> Vec<Vec<FloatKey>> {
    let frames: Vec<String> = value_ref(morph.get_field("Data"))
        .and_then(|id| nif.get_block(usize::try_from(id).ok()?))
        .map(|data| {
            value_array(data.get_field("Morphs"))
                .iter()
                .map(|entry| match entry {
                    NifValue::Struct(fields) => match fields.get("Frame Name") {
                        Some(NifValue::String(name)) => name.clone(),
                        _ => String::new(),
                    },
                    _ => String::new(),
                })
                .collect()
        })
        .unwrap_or_default();
    let mut sequences: Vec<&NifBlock> = nif.blocks.iter().filter(|block| block.type_name == "NiControllerSequence").collect();
    if let Some((idle, _)) = idle_sequence(nif) {
        sequences.sort_by_key(|block| block.block_id != idle);
    }
    let sequenced = |frame: &str| {
        sequences.iter().find_map(|sequence| {
            value_array(sequence.get_field("Controlled Blocks")).iter().find_map(|link| match link {
                NifValue::Struct(fields)
                    if value_ref(fields.get("Controller")) == Some(morph.block_id as i32)
                        && matches!(fields.get("Interpolator ID"), Some(NifValue::String(id)) if id == frame) =>
                {
                    value_ref(fields.get("Interpolator"))
                }
                _ => None,
            })
        })
    };
    value_array(morph.get_field("Interpolator Weights"))
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let NifValue::Struct(fields) = entry else { return Vec::new() };
            let own = value_ref(fields.get("Interpolator"));
            let blend = own
                .and_then(|id| nif.get_block(usize::try_from(id).ok()?))
                .is_some_and(|block| block.type_name == "NiBlendFloatInterpolator");
            match frames.get(index).filter(|_| blend).and_then(|frame| sequenced(frame)) {
                Some(fed) => float_keys(nif, Some(fed)),
                None => float_keys(nif, own),
            }
        })
        .collect()
}

/// A looping `Idle` sequence of `stop` seconds on the scene root, wired like vanilla FO4 banners.
fn add_idle_sequence(nif: &mut NifFile, stop: f64) -> bool {
    if nif.blocks.iter().any(|block| block.type_name == "NiControllerManager") {
        return false;
    }
    let Some(root) = nif.header.footer_roots.iter().copied().find(|root| *root >= 0).map(|root| root as usize) else {
        return false;
    };
    let open = |target: usize| {
        [
            ("Frequency".to_string(), NifValue::Float(1.0)),
            ("Phase".to_string(), NifValue::Float(0.0)),
            ("Start Time".to_string(), NifValue::Float(f64::from(f32::MAX))),
            ("Stop Time".to_string(), NifValue::Float(-f64::from(f32::MAX))),
            ("Target".to_string(), NifValue::Ref(target as i32)),
        ]
    };
    let previous = nif.blocks[root].get_field("Controller").cloned().unwrap_or(NifValue::Ref(-1));
    let mut multi = IndexMap::from([("Next Controller".to_string(), previous), ("Flags".to_string(), NifValue::UInt(108))]);
    multi.extend(open(root));
    multi.extend([
        ("Num Extra Targets".to_string(), NifValue::UInt(0)),
        ("Extra Targets".to_string(), NifValue::Array(Vec::new())),
    ]);
    let multi = nif.add_block("NiMultiTargetTransformController", Some(multi));
    let palette = nif.add_block(
        "NiDefaultAVObjectPalette",
        Some(IndexMap::from([
            ("Scene".to_string(), NifValue::Ref(root as i32)),
            ("Num Objs".to_string(), NifValue::UInt(0)),
            ("Objs".to_string(), NifValue::Array(Vec::new())),
        ])),
    );
    let text_keys = [(0.0, "start"), (stop, "end")].map(|(time, value)| {
        NifValue::Struct(IndexMap::from([
            ("Time".to_string(), NifValue::Float(time)),
            ("Value".to_string(), NifValue::String(value.to_string())),
        ]))
    });
    let text = nif.add_block(
        "NiTextKeyExtraData",
        Some(IndexMap::from([
            ("Name".to_string(), NifValue::String(String::new())),
            ("Num Text Keys".to_string(), NifValue::UInt(2)),
            ("Text Keys".to_string(), NifValue::Array(text_keys.to_vec())),
        ])),
    );
    // The manager must precede its sequence: FO4 links blocks in file order and NiControllerManager::LinkObject skips a
    // sequence whose owner is already set, which a sequence linked first does from its own Manager ref. That leaves the manager
    // empty and TESObjectREFR::InitNonNPCAnimation reads its first sequence through a null array.
    let sequence_id = nif.blocks.len() + 1;
    let mut manager = IndexMap::from([
        ("Next Controller".to_string(), NifValue::Ref(multi as i32)),
        ("Flags".to_string(), NifValue::UInt(76)),
    ]);
    manager.extend(open(root));
    manager.extend([
        ("Cumulative".to_string(), NifValue::UInt(0)),
        ("Num Controller Sequences".to_string(), NifValue::UInt(1)),
        ("Controller Sequences".to_string(), NifValue::Array(vec![NifValue::Ref(sequence_id as i32)])),
        ("Object Palette".to_string(), NifValue::Ref(palette as i32)),
    ]);
    let manager = nif.add_block("NiControllerManager", Some(manager));
    let sequence = nif.add_block(
        "NiControllerSequence",
        Some(IndexMap::from([
            ("Name".to_string(), NifValue::String("Idle".to_string())),
            ("Num Controlled Blocks".to_string(), NifValue::UInt(0)),
            ("Array Grow By".to_string(), NifValue::UInt(1)),
            ("Controlled Blocks".to_string(), NifValue::Array(Vec::new())),
            ("Weight".to_string(), NifValue::Float(1.0)),
            ("Text Keys".to_string(), NifValue::Ref(text as i32)),
            ("Cycle Type".to_string(), NifValue::UInt(0)),
            ("Frequency".to_string(), NifValue::Float(1.0)),
            ("Start Time".to_string(), NifValue::Float(0.0)),
            ("Stop Time".to_string(), NifValue::Float(stop)),
            ("Manager".to_string(), NifValue::Ref(manager as i32)),
            ("Accum Root Name".to_string(), NifValue::String(node_name(nif, root))),
            ("Num Anim Note Arrays".to_string(), NifValue::UInt(0)),
            ("Anim Note Arrays".to_string(), NifValue::Array(Vec::new())),
        ])),
    );
    assert_eq!(sequence, sequence_id, "add_block appends");
    nif.blocks[root].set_field("Controller", NifValue::Ref(manager as i32));
    true
}

fn morpher<'a>(nif: &'a NifFile, shape: &NifBlock) -> Option<&'a NifBlock> {
    let mut next = value_ref(shape.get_field("Controller"));
    while let Some(id) = next.filter(|id| *id >= 0) {
        let controller = nif.get_block(id as usize)?;
        if controller.type_name == "NiGeomMorpherController" {
            return Some(controller);
        }
        next = value_ref(controller.get_field("Next Controller"));
    }
    None
}

/// The manager's `Idle` sequence (or its only one) and the transform controller it drives.
fn idle_sequence(nif: &NifFile) -> Option<(usize, usize)> {
    let manager = nif.blocks.iter().find(|block| block.type_name == "NiControllerManager")?;
    let sequences: Vec<usize> = value_array(manager.get_field("Controller Sequences"))
        .iter()
        .filter_map(|value| usize::try_from(value_ref(Some(value))?).ok())
        .filter(|id| nif.get_block(*id).is_some_and(|block| block.type_name == "NiControllerSequence"))
        .collect();
    let sequence = sequences
        .iter()
        .copied()
        .find(|id| matches!(nif.blocks[*id].get_field("Name"), Some(NifValue::String(name)) if name.eq_ignore_ascii_case("idle")))
        .or_else(|| (sequences.len() == 1).then(|| sequences[0]))?;
    let controller = usize::try_from(value_ref(manager.get_field("Next Controller"))?).ok()?;
    (nif.get_block(controller)?.type_name == "NiMultiTargetTransformController").then_some((sequence, controller))
}

#[derive(Clone, Copy)]
struct FloatKey {
    time: f32,
    value: f32,
    forward: f32,
    backward: f32,
    kind: Interpolation,
}

#[derive(Clone, Copy, PartialEq)]
enum Interpolation {
    Linear,
    Quadratic,
    Constant,
}

fn float_keys(nif: &NifFile, interpolator: Option<i32>) -> Vec<FloatKey> {
    let Some(interpolator) = interpolator.and_then(|id| nif.get_block(usize::try_from(id).ok()?)) else {
        return Vec::new();
    };
    let Some(data) = value_ref(interpolator.get_field("Data")).and_then(|id| nif.get_block(usize::try_from(id).ok()?)) else {
        let value = value_f64(interpolator.get_field("Value")).filter(|value| value.abs() < 1e30).unwrap_or(0.0) as f32;
        return vec![FloatKey { time: 0.0, value, forward: 0.0, backward: 0.0, kind: Interpolation::Constant }];
    };
    let Some(NifValue::Struct(group)) = data.get_field("Data") else {
        return Vec::new();
    };
    let kind = interpolation(group.get("Interpolation"));
    value_array(group.get("Keys"))
        .iter()
        .filter_map(|key| match key {
            NifValue::Struct(fields) => {
                let tangent = |name| if kind == Interpolation::Quadratic { value_f64(fields.get(name)).unwrap_or(0.0) as f32 } else { 0.0 };
                Some(FloatKey {
                    time: value_f64(fields.get("Time"))? as f32,
                    value: value_f64(fields.get("Value"))? as f32,
                    forward: tangent("Forward"),
                    backward: tangent("Backward"),
                    kind,
                })
            }
            _ => None,
        })
        .collect()
}

fn interpolation(value: Option<&NifValue>) -> Interpolation {
    let code = match value {
        Some(NifValue::String(name)) if name.contains("QUADRATIC") => 2,
        Some(NifValue::String(name)) if name.contains("CONST") => 5,
        Some(NifValue::String(_)) | None => 1,
        Some(value) => value.as_i64(),
    };
    match code {
        2 => Interpolation::Quadratic,
        5 => Interpolation::Constant,
        _ => Interpolation::Linear,
    }
}

/// Gamebryo float keys: quadratic keys are Hermite with their own tangents, linear keys a straight line, constant keys hold
/// until the next. The end values hold before the first key and after the last.
fn sample(keys: &[FloatKey], time: f32) -> f32 {
    let Some(first) = keys.first() else { return 0.0 };
    if time <= first.time {
        return first.value;
    }
    for pair in keys.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if time > b.time {
            continue;
        }
        let span = b.time - a.time;
        if span <= 0.0 || a.kind == Interpolation::Constant {
            return if time >= b.time { b.value } else { a.value };
        }
        let s = (time - a.time) / span;
        if a.kind == Interpolation::Linear {
            return a.value + s * (b.value - a.value);
        }
        let (s2, s3) = (s * s, s * s * s);
        return (2.0 * s3 - 3.0 * s2 + 1.0) * a.value
            + (s3 - 2.0 * s2 + s) * a.forward
            + (-2.0 * s3 + 3.0 * s2) * b.value
            + (s3 - s2) * b.backward;
    }
    keys[keys.len() - 1].value
}

/// Greedy: a path joins the first group on the same parent bone whose first member stays within
/// `tolerance` (world units, after the weight) of it at every sample.
fn cluster(paths: &[Path], tolerance: f32) -> Vec<Vec<usize>> {
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let home = clusters.iter_mut().find(|members| {
            let other = &paths[members[0]];
            other.parent == path.parent
                && path.keys.iter().zip(&other.keys).all(|(a, b)| path.weight * length(sub(*a, *b)) <= tolerance)
        });
        match home {
            Some(members) => members.push(index),
            None => clusters.push(vec![index]),
        }
    }
    clusters
}

/// Drops keys a straight line from the last kept key to the next one already gives (to 0.01 units).
fn simplify(times: &[f32], values: &[[f32; 3]]) -> Vec<(f32, [f32; 3])> {
    let mut keys: Vec<(f32, [f32; 3])> = Vec::new();
    for index in 0..times.len() {
        let point = (times[index], values[index]);
        if index + 1 < times.len()
            && let Some(&(start, from)) = keys.last()
        {
            let (end, to) = (times[index + 1], values[index + 1]);
            let s = (point.0 - start) / (end - start);
            let line = [0, 1, 2].map(|axis| from[axis] + s * (to[axis] - from[axis]));
            if length(sub(line, point.1)) <= 0.01 {
                continue;
            }
        }
        keys.push(point);
    }
    keys
}

/// FNV-1a over the keys at 0.01-unit precision: one name per ripple path.
fn track_hash(keys: &[(f32, [f32; 3])]) -> u32 {
    let mut hash = 0x811C_9DC5u32;
    for (time, value) in keys {
        for number in [*time * 1000.0, value[0] * 100.0, value[1] * 100.0, value[2] * 100.0] {
            for byte in (number.round() as i32).to_le_bytes() {
                hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
            }
        }
    }
    hash
}

fn child_named(nif: &NifFile, parent: usize, name: &str) -> Option<usize> {
    value_array(nif.blocks[parent].get_field("Children"))
        .iter()
        .filter_map(|child| usize::try_from(value_ref(Some(child))?).ok())
        .find(|child| matches!(nif.get_block(*child).and_then(|block| block.get_field("Name")), Some(NifValue::String(n)) if n == name))
}

fn node_name(nif: &NifFile, id: usize) -> String {
    match nif.blocks[id].get_field("Name") {
        Some(NifValue::String(name)) => name.clone(),
        _ => format!("Bone{id}"),
    }
}

fn add_child_node(nif: &mut NifFile, parent: usize, name: &str) -> usize {
    // Vanilla animated nodes carry flag 0x80.
    let flags = nif.blocks[parent].get_field("Flags").map_or(14, NifValue::as_i64) as u64 | 0x80;
    let fields = IndexMap::from([
        ("Name".to_string(), NifValue::String(name.to_string())),
        ("Num Extra Data List".to_string(), NifValue::UInt(0)),
        ("Extra Data List".to_string(), NifValue::Array(Vec::new())),
        ("Controller".to_string(), NifValue::Ref(-1)),
        ("Flags".to_string(), NifValue::UInt(flags)),
        ("Translation".to_string(), NifValue::Vec3([0.0; 3])),
        ("Rotation".to_string(), NifValue::Matrix33(SkinTransform::identity().rotation)),
        ("Scale".to_string(), NifValue::Float(1.0)),
        ("Collision Object".to_string(), NifValue::Ref(-1)),
        ("Num Children".to_string(), NifValue::UInt(0)),
        ("Children".to_string(), NifValue::Array(Vec::new())),
    ]);
    let id = nif.add_block("NiNode", Some(fields));
    let block = &mut nif.blocks[parent];
    let mut children = value_array(block.get_field("Children"));
    children.push(NifValue::Ref(id as i32));
    block.set_field("Num Children", NifValue::UInt(children.len() as u64));
    block.set_field("Children", NifValue::Array(children));
    id
}

fn add_tracks(nif: &mut NifFile, sequence: usize, controller: usize, tracks: Vec<(usize, String, Vec<(f32, [f32; 3])>)>) {
    let vec = |v: [f32; 3]| NifValue::Struct(IndexMap::from([("x", v[0]), ("y", v[1]), ("z", v[2])].map(|(k, v)| (k.to_string(), NifValue::Float(f64::from(v))))));
    let palette = nif
        .blocks
        .iter()
        .find(|block| block.type_name == "NiControllerManager")
        .and_then(|manager| usize::try_from(value_ref(manager.get_field("Object Palette"))?).ok())
        .filter(|id| nif.get_block(*id).is_some());
    let mut links = value_array(nif.blocks[sequence].get_field("Controlled Blocks"));
    let mut targets = value_array(nif.blocks[controller].get_field("Extra Targets"));
    let mut objects = palette.map(|id| value_array(nif.blocks[id].get_field("Objs"))).unwrap_or_default();
    for (node, name, keys) in tracks {
        let keys: Vec<_> = keys
            .into_iter()
            .map(|(time, value)| NifValue::Struct(IndexMap::from([("Time".to_string(), NifValue::Float(f64::from(time))), ("Value".to_string(), vec(value))])))
            .collect();
        let data = nif.add_block(
            "NiTransformData",
            Some(IndexMap::from([
                ("Num Rotation Keys".to_string(), NifValue::UInt(0)),
                ("Rotation Type".to_string(), NifValue::UInt(1)),
                ("Quaternion Keys".to_string(), NifValue::Array(Vec::new())),
                (
                    "Translations".to_string(),
                    NifValue::Struct(IndexMap::from([
                        ("Num Keys".to_string(), NifValue::UInt(keys.len() as u64)),
                        ("Interpolation".to_string(), NifValue::UInt(1)),
                        ("Keys".to_string(), NifValue::Array(keys)),
                    ])),
                ),
                ("Scales".to_string(), NifValue::Struct(IndexMap::from([("Num Keys".to_string(), NifValue::UInt(0)), ("Keys".to_string(), NifValue::Array(Vec::new()))]))),
            ])),
        );
        let rest = IndexMap::from([
            ("Translation".to_string(), vec([0.0; 3])),
            ("Rotation".to_string(), NifValue::Struct(IndexMap::from([("w", 1.0), ("x", 0.0), ("y", 0.0), ("z", 0.0)].map(|(k, v)| (k.to_string(), NifValue::Float(v)))))),
            ("Scale".to_string(), NifValue::Float(1.0)),
        ]);
        let interpolator = nif.add_block(
            "NiTransformInterpolator",
            Some(IndexMap::from([("Transform".to_string(), NifValue::Struct(rest)), ("Data".to_string(), NifValue::Ref(data as i32))])),
        );
        links.push(NifValue::Struct(IndexMap::from([
            ("Interpolator".to_string(), NifValue::Ref(interpolator as i32)),
            ("Controller".to_string(), NifValue::Ref(controller as i32)),
            ("Priority".to_string(), NifValue::UInt(0)),
            ("Node Name".to_string(), NifValue::String(name.clone())),
            ("Controller Type".to_string(), NifValue::String("NiTransformController".to_string())),
        ])));
        targets.push(NifValue::Ref(node as i32));
        objects.push(NifValue::Struct(IndexMap::from([("Name".to_string(), NifValue::String(name)), ("AV Object".to_string(), NifValue::Ref(node as i32))])));
    }
    let block = &mut nif.blocks[sequence];
    block.set_field("Num Controlled Blocks", NifValue::UInt(links.len() as u64));
    block.set_field("Controlled Blocks", NifValue::Array(links));
    let block = &mut nif.blocks[controller];
    block.set_field("Num Extra Targets", NifValue::UInt(targets.len() as u64));
    block.set_field("Extra Targets", NifValue::Array(targets));
    if let Some(palette) = palette {
        let block = &mut nif.blocks[palette];
        block.set_field("Num Objs", NifValue::UInt(objects.len() as u64));
        block.set_field("Objs", NifValue::Array(objects));
    }
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn length(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quadratic_keys_with_flat_tangents_ease_between_frames() {
        let key = |time, value| FloatKey { time, value, forward: 0.0, backward: 0.0, kind: Interpolation::Quadratic };
        let keys = [key(0.0, 0.0), key(1.0, 1.0), key(2.0, 0.0)];
        assert_eq!(sample(&keys, -1.0), 0.0);
        assert_eq!(sample(&keys, 1.0), 1.0);
        assert!((sample(&keys, 0.5) - 0.5).abs() < 1e-6);
        assert!((sample(&keys, 0.25) - 0.15625).abs() < 1e-6);
        assert_eq!(sample(&keys, 5.0), 0.0);
    }

    fn unskinned_morph_nif(shape_name: &str) -> NifFile {
        let mut nif = NifFile::new("fnv");
        nif.header.footer_roots = vec![0];
        let key = |time: f64, value: f64| NifValue::Struct(IndexMap::from([("Time".to_string(), NifValue::Float(time)), ("Value".to_string(), NifValue::Float(value))]));
        let keys = NifValue::Struct(IndexMap::from([("Interpolation".to_string(), NifValue::UInt(1)), ("Keys".to_string(), NifValue::Array(vec![key(0.0, 0.0), key(1.0, 1.0)]))]));
        let float_data = nif.add_block("NiFloatData", Some(IndexMap::from([("Data".to_string(), keys)])));
        let interpolator = nif.add_block("NiFloatInterpolator", Some(IndexMap::from([("Data".to_string(), NifValue::Ref(float_data as i32))])));
        let frame = |name: &str| NifValue::Struct(IndexMap::from([("Frame Name".to_string(), NifValue::String(name.to_string()))]));
        let data = nif.add_block(
            "NiMorphData",
            Some(IndexMap::from([
                ("Relative Targets".to_string(), NifValue::UInt(1)),
                ("Num Vertices".to_string(), NifValue::UInt(3)),
                ("Morphs".to_string(), NifValue::Array(vec![frame("Base"), frame("Pull")])),
            ])),
        );
        let weight = |id: i32| NifValue::Struct(IndexMap::from([("Interpolator".to_string(), NifValue::Ref(id))]));
        let morph = nif.add_block(
            "NiGeomMorpherController",
            Some(IndexMap::from([
                ("Data".to_string(), NifValue::Ref(data as i32)),
                ("Stop Time".to_string(), NifValue::Float(1.0)),
                ("Next Controller".to_string(), NifValue::Ref(-1)),
                ("Interpolator Weights".to_string(), NifValue::Array(vec![weight(-1), weight(interpolator as i32)])),
            ])),
        );
        let shape = nif.add_block(
            "NiTriShape",
            Some(IndexMap::from([
                ("Name".to_string(), NifValue::String(shape_name.to_string())),
                ("Controller".to_string(), NifValue::Ref(morph as i32)),
                ("Skin Instance".to_string(), NifValue::Ref(-1)),
            ])),
        );
        nif.blocks[0].set_field("Children", NifValue::Array(vec![NifValue::Ref(shape as i32)]));
        nif.blocks[0].set_field("Num Children", NifValue::UInt(1));
        nif
    }

    #[test]
    fn weapon_part_morphs_are_left_to_the_weapon_rig() {
        assert_eq!(skin_unskinned_morph_shapes(&mut unskinned_morph_nif("Flag01")), 1);
        let mut weapon = unskinned_morph_nif("##dgRubberBand:0");
        assert_eq!(skin_unskinned_morph_shapes(&mut weapon), 0);
        assert!(weapon.blocks.iter().all(|block| block.type_name != "NiSkinInstance"));
    }

    #[test]
    fn idle_manager_links_before_its_sequence() {
        let mut nif = unskinned_morph_nif("Flag01");
        assert!(add_idle_sequence(&mut nif, 1.0));
        let (sequence, _) = idle_sequence(&nif).expect("idle sequence");
        let manager = nif.blocks.iter().position(|block| block.type_name == "NiControllerManager").unwrap();
        assert!(manager < sequence, "FO4 drops a sequence linked before its manager");
        assert_eq!(value_ref(nif.blocks[sequence].get_field("Manager")), Some(manager as i32));
    }
}
