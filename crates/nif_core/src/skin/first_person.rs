use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::model::{NifFile, NifValue};
use crate::skin::bone_remap::VertexInfluences;

const ARM_THRESHOLD: f32 = 0.5;

#[derive(Debug, Clone)]
pub struct ArmExtract {
    pub kept_positions: Vec<[f32; 3]>,
    pub vertex_remap: Vec<u32>,
    pub kept_triangles: Vec<[u32; 3]>,
    pub kept_source_triangles: Vec<usize>,
    pub arm_bones_used: Vec<usize>,
}

#[derive(Debug, thiserror::Error)]
pub enum FirstPersonError {
    #[error("read: {0}")]
    Read(#[from] crate::io::ReadError),
    #[error("write: {0}")]
    Write(#[from] crate::io::WriteError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

pub fn extract_arm_subset(
    positions: &[[f32; 3]],
    influences: &[VertexInfluences],
    triangles: &[[u32; 3]],
    bone_names: &[String],
) -> Option<ArmExtract> {
    let (kept, arm_bone_set) = arm_triangles(influences, triangles, bone_names)?;
    subset(positions, influences, triangles, kept, &arm_bone_set)
}

fn arm_triangles(influences: &[VertexInfluences], triangles: &[[u32; 3]], bone_names: &[String]) -> Option<(Vec<usize>, HashSet<usize>)> {
    weighted_triangles(influences, triangles, bone_names, is_arm_bone_name)
}

fn weighted_triangles(influences: &[VertexInfluences], triangles: &[[u32; 3]], bone_names: &[String], is_bone: fn(&str) -> bool) -> Option<(Vec<usize>, HashSet<usize>)> {
    let arm_bone_set: HashSet<usize> = bone_names
        .iter()
        .enumerate()
        .filter(|(_, name)| is_bone(name))
        .map(|(index, _)| index)
        .collect();
    if arm_bone_set.is_empty() {
        return None;
    }

    let arm_weight_per_vertex: Vec<f32> = influences
        .iter()
        .map(|influence| {
            influence
                .slots
                .iter()
                .filter(|(bone_index, _)| arm_bone_set.contains(bone_index))
                .map(|(_, weight)| *weight)
                .sum()
        })
        .collect();

    let mut kept_source_triangles = Vec::new();
    for (source_index, triangle) in triangles.iter().enumerate() {
        let average_arm_weight = triangle
            .iter()
            .map(|vertex_index| {
                arm_weight_per_vertex
                    .get(*vertex_index as usize)
                    .copied()
                    .unwrap_or(0.0)
            })
            .sum::<f32>()
            / 3.0;
        if average_arm_weight >= ARM_THRESHOLD {
            kept_source_triangles.push(source_index);
        }
    }
    Some((kept_source_triangles, arm_bone_set))
}

fn subset(positions: &[[f32; 3]], influences: &[VertexInfluences], triangles: &[[u32; 3]], kept_source_triangles: Vec<usize>, arm_bone_set: &HashSet<usize>) -> Option<ArmExtract> {
    let kept_original_triangles: Vec<[u32; 3]> = kept_source_triangles.iter().filter_map(|t| triangles.get(*t).copied()).collect();
    if kept_original_triangles.is_empty() {
        return None;
    }

    let mut old_to_new = HashMap::new();
    let mut vertex_remap = Vec::new();
    let mut kept_positions = Vec::new();
    let mut kept_triangles = Vec::with_capacity(kept_original_triangles.len());
    let mut arm_bones_used = HashSet::new();

    for triangle in kept_original_triangles {
        let mut remapped = [0u32; 3];
        for (slot, old_index) in triangle.iter().copied().enumerate() {
            let new_index = match old_to_new.get(&old_index).copied() {
                Some(index) => index,
                None => {
                    let index = vertex_remap.len() as u32;
                    old_to_new.insert(old_index, index);
                    vertex_remap.push(old_index);
                    kept_positions.push(
                        positions
                            .get(old_index as usize)
                            .copied()
                            .unwrap_or([0.0, 0.0, 0.0]),
                    );
                    index
                }
            };
            remapped[slot] = new_index;

            if let Some(influence) = influences.get(old_index as usize) {
                for (bone_index, weight) in &influence.slots {
                    if *weight > 0.0 && arm_bone_set.contains(bone_index) {
                        arm_bones_used.insert(*bone_index);
                    }
                }
            }
        }
        kept_triangles.push(remapped);
    }

    let mut arm_bones_used: Vec<usize> = arm_bones_used.into_iter().collect();
    arm_bones_used.sort_unstable();

    Some(ArmExtract {
        kept_positions,
        vertex_remap,
        kept_triangles,
        kept_source_triangles,
        arm_bones_used,
    })
}

pub fn emit(
    converted: &NifFile,
    dst_path: &Path,
    reference_arms: Option<&Path>,
) -> Result<Option<String>, FirstPersonError> {
    let shield = crate::tes_shield::first_person(converted);
    let is_shield = shield.is_some();
    let mut out = shield.unwrap_or_else(|| converted.clone());
    if !is_shield && !cut_to_arms(&mut out) {
        return Ok(None);
    }

    if let Some(reference) = reference_arms.filter(|path| !is_shield && source_vfs::exists(&path)) {
        let reference_nif = NifFile::load(reference.to_path_buf())?;
        inject_reference_blocks(&mut out, &reference_nif);
    }

    let output_path = first_person_path(dst_path);
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    out.save(Some(output_path.clone()))?;
    Ok(Some(output_path.to_string_lossy().to_string()))
}

/// The first-person model of a converted 3rd-person outfit, as vanilla FO4 authors one: only the arm geometry of the skinned
/// shapes, in the 3rd-person segment layout without sub-segments, rebound onto the first-person skeleton. `None` when the
/// outfit has no arm-weighted geometry.
pub fn outfit_first_person(converted: &NifFile, first_person_skeleton: &NifFile) -> Option<NifFile> {
    let mut out = converted.clone();
    fold_bones_missing_from(&mut out, first_person_skeleton);
    if !cut_to_arms(&mut out) {
        return None;
    }
    crate::skeleton_repose::rebind_skin_to_skeleton(&mut out, first_person_skeleton);
    Some(out)
}

/// The first-person model of a power armor arm piece (vanilla's `PA_T51_LArm_1st.nif`, skinned to `LArm_ForeArm1` only): the
/// forearm, rebound onto the power armor's first-person skeleton. The upper arm and pauldron would sit beside the camera.
/// `None` when no forearm geometry is left.
pub fn power_armor_arm_first_person(piece: &NifFile, first_person_skeleton: &NifFile) -> Option<NifFile> {
    let mut out = piece.clone();
    fold_bones_missing_from(&mut out, first_person_skeleton);
    let kept = cut_shapes(&mut out, |_, influences, triangles, bone_names| {
        weighted_triangles(influences, triangles, bone_names, is_forearm_bone_name).map_or_else(Vec::new, |(kept, _)| kept)
    });
    if !kept {
        return None;
    }
    crate::skeleton_repose::rebind_skin_to_skeleton(&mut out, first_person_skeleton);
    Some(out)
}

fn is_forearm_bone_name(name: &str) -> bool {
    let key = name.to_ascii_lowercase();
    ["forearm", "hand", "finger", "wrist", "thumb"].iter().any(|part| key.contains(part))
}

/// Whether any skin of `nif` names an arm bone; without one [`outfit_first_person`] keeps nothing.
pub fn has_arm_bones(nif: &NifFile) -> bool {
    nif.blocks
        .iter()
        .filter(|block| matches!(block.type_name.as_str(), "BSTriShape" | "BSSubIndexTriShape" | "BSDynamicTriShape"))
        .any(|shape| bone_names_from_shape(shape, nif).iter().any(|name| is_arm_bone_name(name)))
}

/// The first-person skeleton lacks some 3rd-person weight helpers (`chest_rear_skin`, `larm_shoulderfat_skin`, ...): a
/// vertex's share on one moves to its other bones. A vertex weighted only to missing bones uses their nearest available
/// ancestor when it is in the skin palette.
pub fn fold_bones_missing_from(nif: &mut NifFile, skeleton: &NifFile) {
    let present: HashSet<String> = skeleton
        .blocks
        .iter()
        .filter_map(|b| match b.get_field("Name") {
            Some(NifValue::String(n)) => Some(n.trim_end_matches('\0').to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let parents: HashMap<usize, usize> = nif.blocks.iter().flat_map(|block| {
        ref_array(block.get_field("Children")).into_iter().filter_map(move |child| usize::try_from(child).ok().map(|child| (child, block.block_id)))
    }).collect();
    let shape_ids: Vec<usize> = nif.blocks.iter().filter(|b| b.type_name.ends_with("TriShape")).map(|b| b.block_id).collect();
    for shape_id in shape_ids {
        let names = bone_names_from_shape(&nif.blocks[shape_id], nif);
        let missing: HashSet<usize> = names.iter().enumerate().filter(|(_, n)| !present.contains(&n.to_ascii_lowercase())).map(|(i, _)| i).collect();
        if missing.is_empty() {
            continue;
        }
        let fallback: HashMap<usize, usize> = missing.iter().filter_map(|index| {
            let ancestor = (|| {
                let mut block = nif.blocks.iter().find(|block| matches!(block.get_field("Name"), Some(NifValue::String(name)) if name.eq_ignore_ascii_case(&names[*index])))?.block_id;
                for _ in 0..nif.blocks.len() {
                    block = *parents.get(&block)?;
                    let Some(NifValue::String(name)) = nif.blocks[block].get_field("Name") else { continue };
                    if present.contains(&name.to_ascii_lowercase()) {
                        if let Some(target) = names.iter().position(|candidate| candidate.eq_ignore_ascii_case(name)) { return Some(target); }
                    }
                }
                None
            })();
            // Converted palettes can flatten helper nodes, losing their parent links.
            let helper = names[*index].to_ascii_lowercase();
            ancestor.or_else(|| {
                helper.ends_with("_skin").then(|| names.iter().enumerate()
                    .filter(|(_, name)| present.contains(&name.to_ascii_lowercase()) && helper.starts_with(&format!("{}_", name.to_ascii_lowercase())))
                    .max_by_key(|(_, name)| name.len()).map(|(index, _)| index)).flatten()
            }).map(|target| (*index, target))
        }).collect();
        let Some(NifValue::Array(vertices)) = nif.blocks[shape_id].fields.get_mut("Vertex Data") else { continue };
        for vertex in vertices.iter_mut() {
            let NifValue::Struct(fields) = vertex else { continue };
            let indices = numeric_array(fields.get("Bone Indices"));
            let weights = float_array(fields.get("Bone Weights"));
            let kept: f32 = indices.iter().zip(&weights).filter(|(b, _)| !missing.contains(&(**b as usize))).map(|(_, w)| *w).sum();
            if kept <= 0.0 {
                if indices.iter().zip(&weights).all(|(bone, weight)| *weight <= 0.0 || fallback.contains_key(&(*bone as usize))) {
                    fields.insert("Bone Indices".into(), NifValue::Array(indices.iter().map(|bone| NifValue::UInt(fallback.get(&(*bone as usize)).copied().unwrap_or(*bone as usize) as u64)).collect()));
                }
                continue;
            }
            if kept >= weights.iter().sum::<f32>() {
                continue;
            }
            let new: Vec<NifValue> = indices
                .iter()
                .zip(&weights)
                .map(|(b, w)| NifValue::Float(if missing.contains(&(*b as usize)) { 0.0 } else { f64::from(*w / kept) }))
                .collect();
            fields.insert("Bone Weights".to_string(), NifValue::Array(new));
        }
    }
}

/// `<stem>_1stPerson.nif` beside a 3rd-person model path (a mesh path or an ARMA `MOD2`).
pub fn first_person_model_path(third_person: &str) -> String {
    let at = third_person.rfind(['/', '\\']).map_or(0, |slash| slash + 1);
    let (folder, file) = third_person.split_at(at);
    let stem = file.rfind('.').map_or(file, |dot| &file[..dot]);
    format!("{folder}{stem}_1stPerson.nif")
}

/// Cuts every skinned shape down to its arm triangles in place and removes the shapes (and the blocks only they used) that
/// keep none, unskinned shapes included. Returns whether any arm geometry is left.
pub fn cut_to_arms(nif: &mut NifFile) -> bool {
    cut_shapes(nif, |shape, influences, triangles, bone_names| {
        let loose_sleeve = loose_sleeve_triangles(shape);
        let (source_index, triangles): (Vec<usize>, Vec<[u32; 3]>) =
            triangles.iter().copied().enumerate().filter(|(t, _)| !loose_sleeve.contains(t)).unzip();
        arm_triangles(influences, &triangles, bone_names).map_or_else(Vec::new, |(kept, _)| kept.into_iter().map(|t| source_index[t]).collect())
    })
}

/// Cuts every skinned shape down to the triangles `keep` picks (source indices, ascending) and removes the shapes (and the
/// blocks only they used) that keep none, unskinned shapes included. Returns whether any geometry is left.
pub(crate) fn cut_shapes(nif: &mut NifFile, keep: impl Fn(&crate::model::NifBlock, &[VertexInfluences], &[[u32; 3]], &[String]) -> Vec<usize>) -> bool {
    let shape_ids: Vec<usize> = nif
        .blocks
        .iter()
        .filter(|block| matches!(block.type_name.as_str(), "BSTriShape" | "BSSubIndexTriShape" | "BSDynamicTriShape"))
        .map(|block| block.block_id)
        .collect();
    let mut drop_shapes = HashSet::new();
    for shape_id in shape_ids {
        let shape = nif.blocks[shape_id].clone();
        let bone_names = bone_names_from_shape(&shape, nif);
        let (influences, triangles) = (influences_from_shape(&shape), triangles_from_shape(&shape));
        let kept = if bone_names.is_empty() { Vec::new() } else { keep(&shape, &influences, &triangles, &bone_names) };
        let Some(extracted) = subset(&positions_from_shape(&shape), &influences, &triangles, kept, &HashSet::new()) else {
            drop_shapes.insert(shape_id);
            continue;
        };
        let vertex_data = value_array(shape.get_field("Vertex Data"));
        let kept_vertex_data: Vec<NifValue> =
            extracted.vertex_remap.iter().filter_map(|old| vertex_data.get(*old as usize).cloned()).collect();
        let kept_triangles: Vec<NifValue> = extracted.kept_triangles.iter().map(|t| triangle_value(*t)).collect();
        let target = &mut nif.blocks[shape_id];
        target.set_field("Num Vertices", NifValue::UInt(kept_vertex_data.len() as u64));
        target.set_field("Num Triangles", NifValue::UInt(kept_triangles.len() as u64));
        target.set_field("Num Primitives", NifValue::UInt(kept_triangles.len() as u64));
        target.set_field("Vertex Data", NifValue::Array(kept_vertex_data));
        target.set_field("Triangles", NifValue::Array(kept_triangles));
        if target.type_name == "BSSubIndexTriShape" {
            resegment(target, &extracted.kept_source_triangles, extracted.kept_triangles.len());
        }
        refresh_data_size(target);
        prune_unweighted_bones(nif, shape_id);
    }
    if drop_shapes.len() == nif.blocks.iter().filter(|b| matches!(b.type_name.as_str(), "BSTriShape" | "BSSubIndexTriShape" | "BSDynamicTriShape")).count() {
        return false;
    }
    for block in nif.blocks.iter_mut() {
        if let Some(NifValue::Array(children)) = block.fields.get_mut("Children") {
            children.retain(|child| !matches!(child, NifValue::Ref(id) if *id >= 0 && drop_shapes.contains(&(*id as usize))));
            let count = children.len() as u64;
            block.set_field("Num Children", NifValue::UInt(count));
        }
    }
    let reachable = reachable_from_root(nif);
    let unreachable: Vec<usize> = (0..nif.blocks.len()).filter(|id| !reachable.contains(id)).collect();
    nif.remove_blocks(&unreachable);
    true
}

/// Triangles of the Pip-Boy sub-segment 60 (the sleeve `skin_retarget` adds a tight copy 160 of). A first-person model has no
/// sub-segments and its player wears the Pip-Boy, whose screen a bulky loose sleeve covers.
fn loose_sleeve_triangles(shape: &crate::model::NifBlock) -> HashSet<usize> {
    let per_segment: Vec<i64> = match shape.get_field("Segment Data") {
        Some(NifValue::Struct(data)) => value_array(data.get("Per Segment Data"))
            .iter()
            .map(|entry| match entry {
                NifValue::Struct(f) => f.get("User Index").map(NifValue::as_i64).unwrap_or(-1),
                _ => -1,
            })
            .collect(),
        _ => return HashSet::new(),
    };
    let mut out = HashSet::new();
    let mut entry = 0usize;
    for segment in value_array(shape.get_field("Segment")) {
        entry += 1;
        let NifValue::Struct(fields) = segment else { continue };
        for sub in value_array(fields.get("Sub Segment")) {
            if let NifValue::Struct(sub) = sub
                && per_segment.get(entry) == Some(&60)
            {
                let start = sub.get("Start Index").map(NifValue::as_i64).unwrap_or(0).max(0) as usize / 3;
                let count = sub.get("Num Primitives").map(NifValue::as_i64).unwrap_or(0).max(0) as usize;
                out.extend(start..start + count);
            }
            entry += 1;
        }
    }
    out
}

/// Drops skin bones no kept vertex is weighted to (vanilla first-person outfits list only arm bones).
fn prune_unweighted_bones(nif: &mut NifFile, shape_id: usize) {
    let Some(skin) = nif.blocks[shape_id].get_field("Skin").and_then(|v| match v {
        NifValue::Ref(id) if *id >= 0 => Some(*id as usize),
        _ => None,
    }) else {
        return;
    };
    let mut used = HashSet::new();
    for influence in influences_from_shape(&nif.blocks[shape_id]) {
        used.extend(influence.slots.iter().map(|(bone, _)| *bone));
    }
    let bones = value_array(nif.blocks[skin].get_field("Bones"));
    if used.is_empty() || used.len() == bones.len() {
        return;
    }
    let kept: Vec<usize> = (0..bones.len()).filter(|b| used.contains(b)).collect();
    let remap: HashMap<usize, usize> = kept.iter().enumerate().map(|(new, old)| (*old, new)).collect();
    let pick = |list: Vec<NifValue>| kept.iter().filter_map(|b| list.get(*b).cloned()).collect::<Vec<_>>();
    nif.blocks[skin].set_field("Bones", NifValue::Array(pick(bones)));
    nif.blocks[skin].set_field("Num Bones", NifValue::UInt(kept.len() as u64));
    let data = nif.blocks[skin].get_field("Data").and_then(|v| match v {
        NifValue::Ref(id) if *id >= 0 => Some(*id as usize),
        _ => None,
    });
    if let Some(data) = data {
        let list = value_array(nif.blocks[data].get_field("Bone List"));
        nif.blocks[data].set_field("Bone List", NifValue::Array(pick(list)));
        nif.blocks[data].set_field("Num Bones", NifValue::UInt(kept.len() as u64));
    }
    if let Some(NifValue::Array(vertices)) = nif.blocks[shape_id].fields.get_mut("Vertex Data") {
        for vertex in vertices.iter_mut() {
            let NifValue::Struct(fields) = vertex else { continue };
            if let Some(NifValue::Array(indices)) = fields.get_mut("Bone Indices") {
                for index in indices.iter_mut() {
                    let new = remap.get(&(index.as_i64().max(0) as usize)).copied().unwrap_or(0) as u64;
                    *index = match index {
                        NifValue::Int(_) => NifValue::Int(new as i64),
                        NifValue::Float(_) => NifValue::Float(new as f64),
                        _ => NifValue::UInt(new),
                    };
                }
            }
        }
    }
}

/// A legacy shape converted to a BS*TriShape keeps its stale NiTriShapeData `Data` index (never
/// written); following it kept unlinked meat-cap / PipBoyOn shapes alive.
pub(crate) fn is_stale_data_ref(block: &crate::model::NifBlock, key: &str) -> bool {
    key == "Data" && block.type_name.starts_with("BS") && block.type_name.ends_with("TriShape")
}

pub(crate) fn reachable_from_root(nif: &NifFile) -> HashSet<usize> {
    fn refs(value: &NifValue, out: &mut Vec<usize>) {
        match value {
            NifValue::Ref(id) if *id >= 0 => out.push(*id as usize),
            NifValue::Array(items) => items.iter().for_each(|item| refs(item, out)),
            NifValue::Struct(fields) => fields.values().for_each(|item| refs(item, out)),
            _ => {}
        }
    }
    let mut seen = HashSet::new();
    let mut pending: Vec<usize> = nif.header.footer_roots.iter().filter(|r| **r >= 0).map(|r| *r as usize).collect();
    if pending.is_empty() && !nif.blocks.is_empty() {
        pending.push(0);
    }
    while let Some(id) = pending.pop() {
        if id >= nif.blocks.len() || !seen.insert(id) {
            continue;
        }
        let block = &nif.blocks[id];
        block.fields.iter().filter(|(key, _)| !is_stale_data_ref(block, key.as_str())).for_each(|(_, value)| refs(value, &mut pending));
    }
    seen
}

/// Each kept triangle stays in the 3rd-person segment it was in (left/right arm), in order; sub-segments
/// and the SSF segment data go, as vanilla first-person outfits have none.
fn resegment(shape: &mut crate::model::NifBlock, kept_source_triangles: &[usize], kept: usize) {
    let segments = value_array(shape.get_field("Segment"));
    let ranges: Vec<(usize, usize)> = segments
        .iter()
        .map(|segment| match segment {
            NifValue::Struct(fields) => {
                let start = fields.get("Start Index").map(NifValue::as_i64).unwrap_or(0).max(0) as usize / 3;
                let count = fields.get("Num Primitives").map(NifValue::as_i64).unwrap_or(0).max(0) as usize;
                (start, start + count)
            }
            _ => (0, 0),
        })
        .collect();
    if ranges.is_empty() || ranges.iter().map(|(s, e)| e - s).sum::<usize>() == 0 {
        set_single_segment(shape, kept);
        return;
    }
    let mut start = 0usize;
    let rebuilt: Vec<NifValue> = ranges
        .iter()
        .map(|(from, to)| {
            let count = kept_source_triangles.iter().filter(|t| (*from..*to).contains(*t)).count();
            let mut segment = indexmap::IndexMap::new();
            segment.insert("Start Index".to_string(), NifValue::UInt((start * 3) as u64));
            segment.insert("Num Primitives".to_string(), NifValue::UInt(count as u64));
            segment.insert("Parent Array Index".to_string(), NifValue::UInt(u32::MAX as u64));
            segment.insert("Num Sub Segments".to_string(), NifValue::UInt(0));
            segment.insert("Sub Segment".to_string(), NifValue::Array(Vec::new()));
            start += count;
            NifValue::Struct(segment)
        })
        .collect();
    shape.set_field("Num Segments", NifValue::UInt(rebuilt.len() as u64));
    shape.set_field("Total Segments", NifValue::UInt(rebuilt.len() as u64));
    shape.set_field("Segment", NifValue::Array(rebuilt));
    shape.fields.shift_remove("Segment Data");
}

fn is_arm_bone_name(name: &str) -> bool {
    let key = name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect::<String>();
    // Vanilla first-person models (1stPersonMaleBody, VaultSuit1stPerson) start at the shoulder
    // (|x| >= 13): collarbone-weighted chest and neck geometry would sit in front of the camera.
    if key.contains("collarbone") || key.contains("clavicle") {
        return false;
    }
    key.contains("arm") || key.contains("hand") || key.contains("wrist")
}

fn first_person_path(dst_path: &Path) -> PathBuf {
    let stem = dst_path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("converted");
    dst_path.with_file_name(format!("{stem}_1stPerson.nif"))
}

pub(crate) fn refresh_data_size(shape: &mut crate::model::NifBlock) {
    let stride = shape
        .get_field("Vertex Desc")
        .map(NifValue::as_i64)
        .unwrap_or(0)
        & 0xF;
    let vertices = shape
        .get_field("Num Vertices")
        .map(NifValue::as_i64)
        .unwrap_or(0)
        .max(0);
    let triangles = shape
        .get_field("Num Triangles")
        .map(NifValue::as_i64)
        .unwrap_or(0)
        .max(0);
    shape.set_field(
        "Data Size",
        NifValue::UInt((stride * vertices * 4 + triangles * 6) as u64),
    );
}

fn set_single_segment(shape: &mut crate::model::NifBlock, triangle_count: usize) {
    let mut segment = indexmap::IndexMap::new();
    segment.insert("Start Index".to_string(), NifValue::UInt(0));
    segment.insert(
        "Num Primitives".to_string(),
        NifValue::UInt(triangle_count as u64),
    );
    segment.insert(
        "Parent Array Index".to_string(),
        NifValue::UInt(u32::MAX as u64),
    );
    segment.insert("Num Sub Segments".to_string(), NifValue::UInt(0));
    segment.insert("Sub Segment".to_string(), NifValue::Array(Vec::new()));

    shape.set_field("Num Segments", NifValue::UInt(1));
    shape.set_field("Total Segments", NifValue::UInt(1));
    shape.set_field("Segment", NifValue::Array(vec![NifValue::Struct(segment)]));
    shape.fields.shift_remove("Segment Data");
}

fn inject_reference_blocks(out: &mut NifFile, reference: &NifFile) {
    if reference.blocks.len() <= 1 {
        return;
    }

    let offset = out.blocks.len();
    let mut appended_children = Vec::new();
    if let Some(root) = reference.get_block(0) {
        appended_children = ref_array(root.get_field("Children"))
            .into_iter()
            .filter(|id| *id > 0)
            .map(|id| NifValue::Ref((offset + id as usize - 1) as i32))
            .collect();
    }

    for source_block in reference.blocks.iter().skip(1) {
        let mut block = source_block.clone();
        block.block_id = out.blocks.len();
        remap_value_refs_in_fields(&mut block.fields, offset);
        out.blocks.push(block);
    }

    if !appended_children.is_empty() {
        if let Some(root) = out.blocks.get_mut(0) {
            let mut children = value_array(root.get_field("Children"));
            children.extend(appended_children);
            root.set_field("Num Children", NifValue::UInt(children.len() as u64));
            root.set_field("Children", NifValue::Array(children));
        }
    }
    out.rebuild_header();
}

fn remap_value_refs_in_fields(fields: &mut indexmap::IndexMap<String, NifValue>, offset: usize) {
    for value in fields.values_mut() {
        remap_value_refs(value, offset);
    }
}

fn remap_value_refs(value: &mut NifValue, offset: usize) {
    match value {
        NifValue::Ref(id) if *id > 0 => {
            *id = (offset + *id as usize - 1) as i32;
        }
        NifValue::Array(items) => {
            for item in items {
                remap_value_refs(item, offset);
            }
        }
        NifValue::Struct(fields) => remap_value_refs_in_fields(fields, offset),
        _ => {}
    }
}

fn positions_from_shape(shape: &crate::model::NifBlock) -> Vec<[f32; 3]> {
    value_array(shape.get_field("Vertex Data"))
        .iter()
        .filter_map(|value| match value {
            NifValue::Struct(fields) => fields.get("Vertex").and_then(vec3_value),
            _ => None,
        })
        .collect()
}

fn influences_from_shape(shape: &crate::model::NifBlock) -> Vec<VertexInfluences> {
    value_array(shape.get_field("Vertex Data"))
        .iter()
        .map(|value| {
            let NifValue::Struct(fields) = value else {
                return VertexInfluences::default();
            };
            let indices = numeric_array(fields.get("Bone Indices"));
            let weights = float_array(fields.get("Bone Weights"));
            let slots = indices
                .iter()
                .zip(weights.iter())
                .filter_map(|(bone_index, weight)| {
                    (*weight > 0.0).then_some((*bone_index as usize, *weight))
                })
                .collect();
            VertexInfluences { slots }
        })
        .collect()
}

fn triangles_from_shape(shape: &crate::model::NifBlock) -> Vec<[u32; 3]> {
    value_array(shape.get_field("Triangles"))
        .iter()
        .filter_map(triangle_from_value)
        .collect()
}

fn bone_names_from_shape(shape: &crate::model::NifBlock, nif: &NifFile) -> Vec<String> {
    let skin_ref = match shape
        .get_field("Skin")
        .or_else(|| shape.get_field("Skin Instance"))
    {
        Some(NifValue::Ref(id)) if *id >= 0 => *id as usize,
        _ => return Vec::new(),
    };
    let Some(skin) = nif.get_block(skin_ref) else {
        return Vec::new();
    };
    ref_array(skin.get_field("Bones"))
        .into_iter()
        .map(|bone_ref| {
            if bone_ref < 0 {
                return String::new();
            }
            nif.get_block(bone_ref as usize)
                .and_then(|block| block.get_field("Name"))
                .and_then(|value| match value {
                    NifValue::String(name) => Some(name.trim_end_matches('\0').to_string()),
                    _ => None,
                })
                .unwrap_or_default()
        })
        .collect()
}

fn triangle_value(triangle: [u32; 3]) -> NifValue {
    let mut fields = indexmap::IndexMap::new();
    fields.insert("v1".into(), NifValue::UInt(triangle[0] as u64));
    fields.insert("v2".into(), NifValue::UInt(triangle[1] as u64));
    fields.insert("v3".into(), NifValue::UInt(triangle[2] as u64));
    NifValue::Struct(fields)
}

fn triangle_from_value(value: &NifValue) -> Option<[u32; 3]> {
    let NifValue::Struct(fields) = value else {
        return None;
    };
    Some([
        fields.get("v1").map(NifValue::as_i64)? as u32,
        fields.get("v2").map(NifValue::as_i64)? as u32,
        fields.get("v3").map(NifValue::as_i64)? as u32,
    ])
}

fn value_array(value: Option<&NifValue>) -> Vec<NifValue> {
    match value {
        Some(NifValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

fn ref_array(value: Option<&NifValue>) -> Vec<i32> {
    value_array(value)
        .iter()
        .filter_map(|value| match value {
            NifValue::Ref(id) => Some(*id),
            NifValue::Int(id) => Some(*id as i32),
            NifValue::UInt(id) => Some(*id as i32),
            _ => None,
        })
        .collect()
}

fn numeric_array(value: Option<&NifValue>) -> Vec<u32> {
    value_array(value)
        .iter()
        .map(|value| value.as_i64().max(0) as u32)
        .collect()
}

fn float_array(value: Option<&NifValue>) -> Vec<f32> {
    value_array(value)
        .iter()
        .filter_map(|value| match value {
            NifValue::Float(number) => Some(*number as f32),
            NifValue::Int(number) => Some(*number as f32),
            NifValue::UInt(number) => Some(*number as f32),
            _ => None,
        })
        .collect()
}

fn vec3_value(value: &NifValue) -> Option<[f32; 3]> {
    match value {
        NifValue::Vec3(vector) => Some(*vector),
        NifValue::Struct(fields) => Some([
            value_f64(fields.get("x")).unwrap_or(0.0) as f32,
            value_f64(fields.get("y")).unwrap_or(0.0) as f32,
            value_f64(fields.get("z")).unwrap_or(0.0) as f32,
        ]),
        _ => None,
    }
}

fn value_f64(value: Option<&NifValue>) -> Option<f64> {
    match value? {
        NifValue::Float(number) => Some(*number),
        NifValue::Int(number) => Some(*number as f64),
        NifValue::UInt(number) => Some(*number as f64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;

    fn node(nif: &mut NifFile, name: &str) -> usize {
        nif.add_block("NiNode", Some(IndexMap::from([("Name".to_string(), NifValue::String(name.into()))])))
    }

    fn vertex(bone: u64) -> NifValue {
        NifValue::Struct(IndexMap::from([
            ("Vertex".to_string(), NifValue::Vec3([bone as f32, 0.0, 0.0])),
            ("Bone Weights".to_string(), NifValue::Array(vec![NifValue::Float(1.0), NifValue::Float(0.0)])),
            ("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(bone), NifValue::UInt(0)])),
        ]))
    }

    fn segment(start: u64, count: u64) -> NifValue {
        NifValue::Struct(IndexMap::from([
            ("Start Index".to_string(), NifValue::UInt(start * 3)),
            ("Num Primitives".to_string(), NifValue::UInt(count)),
            ("Num Sub Segments".to_string(), NifValue::UInt(1)),
            ("Sub Segment".to_string(), NifValue::Array(vec![NifValue::UInt(0)])),
        ]))
    }

    #[test]
    fn first_person_keeps_the_arms_in_their_segments_and_drops_the_rest() {
        let mut nif = NifFile::new("fo4");
        let root = 0;
        let chest = node(&mut nif, "Chest");
        let forearm = node(&mut nif, "LArm_ForeArm1");
        let data = nif.add_block("BSSkin::BoneData", None);
        let skin = nif.add_block(
            "BSSkin::Instance",
            Some(IndexMap::from([
                ("Data".to_string(), NifValue::Ref(data as i32)),
                ("Bones".to_string(), NifValue::Array(vec![NifValue::Ref(chest as i32), NifValue::Ref(forearm as i32)])),
            ])),
        );
        // Vertices 0-2 on the chest, 3-5 on the forearm; triangle 0 is torso (segment 0), 1-2 arm (segment 1).
        let tri = |a, b, c| triangle_value([a, b, c]);
        let shape = nif.add_block(
            "BSSubIndexTriShape",
            Some(IndexMap::from([
                ("Skin".to_string(), NifValue::Ref(skin as i32)),
                ("Vertex Data".to_string(), NifValue::Array([0, 0, 0, 1, 1, 1].map(vertex).to_vec())),
                ("Triangles".to_string(), NifValue::Array(vec![tri(0, 1, 2), tri(3, 4, 5), tri(5, 4, 3)])),
                ("Segment".to_string(), NifValue::Array(vec![segment(0, 1), segment(1, 2)])),
                ("Segment Data".to_string(), NifValue::Struct(IndexMap::new())),
            ])),
        );
        let prop = nif.add_block("NiNode", Some(IndexMap::from([("Name".to_string(), NifValue::String("Unskinned".into()))])));
        let rigid = nif.add_block("BSTriShape", Some(IndexMap::from([("Shader Property".to_string(), NifValue::Ref(prop as i32))])));
        nif.blocks[root].set_field("Children", NifValue::Array(vec![NifValue::Ref(shape as i32), NifValue::Ref(rigid as i32)]));

        assert!(has_arm_bones(&nif));
        assert!(cut_to_arms(&mut nif));
        let shapes: Vec<_> = nif.blocks.iter().filter(|b| b.type_name.ends_with("TriShape")).collect();
        assert_eq!(shapes.len(), 1, "the unskinned shape goes");
        assert!(!nif.blocks.iter().any(|b| matches!(b.get_field("Name"), Some(NifValue::String(n)) if n == "Unskinned")), "and blocks only it used");
        let shape = shapes[0];
        assert_eq!(shape.get_field("Num Triangles").map(NifValue::as_i64), Some(2));
        assert_eq!(value_array(shape.get_field("Vertex Data")).len(), 3);
        let counts: Vec<(i64, i64)> = value_array(shape.get_field("Segment"))
            .iter()
            .map(|s| match s {
                NifValue::Struct(f) => (f["Start Index"].as_i64(), f["Num Primitives"].as_i64()),
                _ => (-1, -1),
            })
            .collect();
        assert_eq!(counts, vec![(0, 0), (0, 2)], "the torso segment empties, the arm segment keeps its triangles");
        assert!(shape.get_field("Segment Data").is_none());
        let skin = nif.blocks.iter().find(|b| b.type_name == "BSSkin::Instance").unwrap();
        assert_eq!(value_array(skin.get_field("Bones")).len(), 1, "the chest no kept vertex uses goes");
    }

    #[test]
    fn a_power_armor_arm_shows_only_its_forearm_in_first_person() {
        let mut nif = NifFile::new("fo4");
        let pauldron = node(&mut nif, "L_Pauldron");
        let upper = node(&mut nif, "LArm_UpperArm");
        let forearm = node(&mut nif, "LArm_ForeArm1");
        let skin = nif.add_block(
            "BSSkin::Instance",
            Some(IndexMap::from([("Bones".to_string(), NifValue::Array([pauldron, upper, forearm].map(|b| NifValue::Ref(b as i32)).to_vec()))])),
        );
        let shape = nif.add_block(
            "BSTriShape",
            Some(IndexMap::from([
                ("Skin".to_string(), NifValue::Ref(skin as i32)),
                ("Vertex Data".to_string(), NifValue::Array([0, 0, 0, 1, 1, 1, 2, 2, 2].map(vertex).to_vec())),
                ("Triangles".to_string(), NifValue::Array(vec![triangle_value([0, 1, 2]), triangle_value([3, 4, 5]), triangle_value([6, 7, 8])])),
            ])),
        );
        nif.blocks[0].set_field("Children", NifValue::Array(vec![NifValue::Ref(shape as i32)]));
        let mut skeleton = NifFile::new("fo4");
        for bone in ["L_Pauldron", "LArm_UpperArm", "LArm_ForeArm1"] {
            node(&mut skeleton, bone);
        }

        let first = power_armor_arm_first_person(&nif, &skeleton).expect("a forearm");
        let shape = first.blocks.iter().find(|b| b.type_name == "BSTriShape").unwrap();
        assert_eq!((shape.get_field("Num Triangles").map(NifValue::as_i64), value_array(shape.get_field("Vertex Data")).len()), (Some(1), 3), "pauldron and upper arm go");
        assert!(is_arm_bone_name("LArm_UpperArm") && !is_forearm_bone_name("LArm_UpperArm") && !is_forearm_bone_name("L_Pauldron"));
    }

    #[test]
    fn weights_on_bones_the_first_person_skeleton_lacks_move_to_the_others() {
        let mut nif = NifFile::new("fo4");
        let upper = node(&mut nif, "LArm_UpperArm");
        let fat = node(&mut nif, "LArm_ShoulderFat_skin");
        nif.blocks[upper].set_field("Children", NifValue::Array(vec![NifValue::Ref(fat as i32)]));
        let skin = nif.add_block(
            "BSSkin::Instance",
            Some(IndexMap::from([("Bones".to_string(), NifValue::Array(vec![NifValue::Ref(upper as i32), NifValue::Ref(fat as i32)]))])),
        );
        let vertex = |w: [f64; 2]| {
            NifValue::Struct(IndexMap::from([
                ("Bone Weights".to_string(), NifValue::Array(w.map(NifValue::Float).to_vec())),
                ("Bone Indices".to_string(), NifValue::Array(vec![NifValue::UInt(0), NifValue::UInt(1)])),
            ]))
        };
        let shape = nif.add_block(
            "BSSubIndexTriShape",
            Some(IndexMap::from([
                ("Skin".to_string(), NifValue::Ref(skin as i32)),
                ("Vertex Data".to_string(), NifValue::Array(vec![vertex([0.25, 0.75]), vertex([0.0, 1.0])])),
            ])),
        );
        let mut skeleton = NifFile::new("fo4");
        node(&mut skeleton, "LArm_UpperArm");
        fold_bones_missing_from(&mut nif, &skeleton);
        let weights: Vec<Vec<f32>> =
            value_array(nif.blocks[shape].get_field("Vertex Data")).iter().map(|v| match v {
                NifValue::Struct(f) => float_array(f.get("Bone Weights")),
                _ => Vec::new(),
            }).collect();
        assert_eq!(weights, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        let influences = influences_from_shape(&nif.blocks[shape]);
        assert_eq!(influences[1].slots, vec![(0, 1.0)], "a sole missing helper follows its available parent");
        nif.blocks[upper].set_field("Children", NifValue::Array(vec![]));
        nif.blocks[upper].set_field("Name", NifValue::String("Chest".into()));
        nif.blocks[fat].set_field("Name", NifValue::String("Chest_Rear_Skin".into()));
        nif.blocks[shape].set_field("Vertex Data", NifValue::Array(vec![vertex([0.0, 1.0])]));
        node(&mut skeleton, "Chest");
        fold_bones_missing_from(&mut nif, &skeleton);
        assert_eq!(influences_from_shape(&nif.blocks[shape])[0].slots, vec![(0, 1.0)]);
    }

    #[test]
    fn the_first_person_sleeve_is_the_tight_pipboy_copy() {
        let entry = |user: u64| NifValue::Struct(IndexMap::from([("User Index".to_string(), NifValue::UInt(user))]));
        let sub = |start: u64, count: u64| {
            NifValue::Struct(IndexMap::from([("Start Index".to_string(), NifValue::UInt(start * 3)), ("Num Primitives".to_string(), NifValue::UInt(count))]))
        };
        let mut shape = crate::model::NifBlock::new(0, "BSSubIndexTriShape");
        // Segment 0 plain; segment 1 = 2 arm triangles, then sleeve 60 (triangles 3-4) and its 160 copy (5-6).
        shape.set_field(
            "Segment",
            NifValue::Array(vec![
                NifValue::Struct(IndexMap::from([("Sub Segment".to_string(), NifValue::Array(Vec::new()))])),
                NifValue::Struct(IndexMap::from([("Sub Segment".to_string(), NifValue::Array(vec![sub(3, 2), sub(5, 2)]))])),
            ]),
        );
        shape.set_field(
            "Segment Data",
            NifValue::Struct(IndexMap::from([("Per Segment Data".to_string(), NifValue::Array(vec![entry(0), entry(1), entry(60), entry(160)]))])),
        );
        assert_eq!(loose_sleeve_triangles(&shape), HashSet::from([3, 4]));
    }

}
