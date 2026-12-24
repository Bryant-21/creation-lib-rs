//! Write edited `SkinData` back to a NIF. `extract_skin_data_from_nif` merges every BSTriShape into one flat `SkinData` with
//! a per-shape vertex offset; export walks the BSTriShapes in the same order and slices the arrays back per shape.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use indexmap::IndexMap;

use super::nif_access::{
    array, block_at, is_subtype, ref_id, skin_ref_negative_fallback, skin_ref_truthy_or, tri_verts, truthy,
};
use super::partitions::{rebuild_fo4_segments_from_body_parts, sync_fo4_segments_from_ids};
use super::reference_body::SkinNifError;
use super::skin_data::{SegmentInfo, SkinData};
use crate::model::{NifFile, NifValue};

fn invalid(msg: impl Into<String>) -> SkinNifError {
    SkinNifError::Invalid(msg.into())
}

fn strukt(entries: impl IntoIterator<Item = (&'static str, NifValue)>) -> NifValue {
    NifValue::Struct(entries.into_iter().map(|(k, v)| (k.to_string(), v)).collect::<IndexMap<_, _>>())
}

/// `skin_data.segments` / `segment_ids` are re-synced first when the NIF has FO4 segment shapes.
pub fn write_skin_data_to_nif(nif: &mut NifFile, skin_data: &mut SkinData, output_path: &Path) -> Result<(), SkinNifError> {
    write_skin_data(nif, skin_data)?;
    nif.save(Some(output_path.to_path_buf())).map_err(|e| invalid(e.to_string()))
}

pub fn write_skin_data(nif: &mut NifFile, skin_data: &mut SkinData) -> Result<(), SkinNifError> {
    let shape_ids: Vec<usize> =
        nif.blocks.iter().filter(|b| is_subtype(&b.type_name, "BSTriShape")).map(|b| b.block_id).collect();
    if shape_ids.is_empty() {
        return Err(invalid("No BSTriShape blocks found in NIF"));
    }
    ensure_segments_synced(nif, &shape_ids, skin_data)?;

    let (mut vertex_offset, mut tri_offset) = (0usize, 0usize);
    for shape_id in shape_ids {
        let mut vertex_data: Vec<NifValue> = array(nif.blocks[shape_id].get_field("Vertex Data")).to_vec();
        let n_tris = array(nif.blocks[shape_id].get_field("Triangles")).len();
        if vertex_data.is_empty() {
            continue;
        }
        let n_verts = vertex_data.len();

        let mut shape_bones = get_shape_bone_names(nif, shape_id);
        let mut global_to_local = build_global_to_local(&skin_data.bone_names, &shape_bones);
        let new_bones = find_new_bones_for_shape(skin_data, vertex_offset, n_verts, &shape_bones);
        if !new_bones.is_empty() {
            (shape_bones, global_to_local) = add_bones_to_skin(nif, shape_id, shape_bones, &new_bones, skin_data)?;
        }

        write_vertex_weights(&mut vertex_data, skin_data, vertex_offset, &global_to_local);
        nif.blocks[shape_id].set_field("Vertex Data", NifValue::Array(vertex_data));

        if is_subtype(&nif.blocks[shape_id].type_name, "BSSubIndexTriShape") {
            write_fo4_segments(nif, shape_id, skin_data, tri_offset);
        } else {
            write_dismember_partitions(nif, shape_id, skin_data, tri_offset, n_tris);
        }
        vertex_offset += n_verts;
        tri_offset += n_tris;
    }
    Ok(())
}

/// Bone node names for a shape. Unlike the importer, an unresolved bone ref keeps its slot as `Bone_{slot}`.
fn get_shape_bone_names(nif: &NifFile, shape_id: usize) -> Vec<String> {
    let shape = &nif.blocks[shape_id];
    let Some(skin_id) = skin_ref_negative_fallback(shape) else { return Vec::new() };
    let Some(skin) = block_at(nif, skin_id) else { return Vec::new() };
    let mut names: Vec<String> = Vec::new();
    for r in array(skin.get_field("Bones")) {
        let bone_id = ref_id(Some(r)).unwrap_or(-1);
        let name = match block_at(nif, bone_id) {
            Some(bone) if bone_id >= 0 => match bone.get_field("Name") {
                Some(NifValue::String(s)) if !s.is_empty() => s.clone(),
                _ => format!("Bone_{bone_id}"),
            },
            _ => format!("Bone_{}", names.len()),
        };
        names.push(name);
    }
    names
}

fn build_global_to_local(global_bones: &[String], local_bones: &[String]) -> HashMap<usize, usize> {
    let local: HashMap<&str, usize> = local_bones.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();
    global_bones.iter().enumerate().filter_map(|(gi, n)| local.get(n.as_str()).map(|li| (gi, *li))).collect()
}

fn find_new_bones_for_shape(
    skin_data: &SkinData,
    vertex_offset: usize,
    n_verts: usize,
    shape_bones: &[String],
) -> Vec<String> {
    let have: HashSet<&str> = shape_bones.iter().map(String::as_str).collect();
    let mut needed: BTreeSet<&str> = BTreeSet::new();
    for vi in vertex_offset..vertex_offset + n_verts {
        let (Some(weights), Some(indices)) = (skin_data.weights.get(vi), skin_data.bone_indices.get(vi)) else { break };
        for (w, gi) in weights.iter().zip(indices) {
            if *w > 0.0
                && let Some(name) = usize::try_from(*gi).ok().and_then(|g| skin_data.bone_names.get(g))
                && !have.contains(name.as_str())
            {
                needed.insert(name);
            }
        }
    }
    needed.into_iter().map(str::to_string).collect()
}

fn add_bones_to_skin(
    nif: &mut NifFile,
    shape_id: usize,
    mut shape_bones: Vec<String>,
    new_bones: &[String],
    skin_data: &SkinData,
) -> Result<(Vec<String>, HashMap<usize, usize>), SkinNifError> {
    let Some(skin_id) = skin_ref_truthy_or(&nif.blocks[shape_id]) else {
        // A shape with no skin reference at all is an error; a negative reference is quietly skipped.
        return match ref_id(nif.blocks[shape_id].get_field("Skin")) {
            None => Err(invalid("shape has no skin instance to add bones to")),
            Some(_) => {
                let map = build_global_to_local(&skin_data.bone_names, &shape_bones);
                Ok((shape_bones, map))
            }
        };
    };
    let Some(skin) = block_at(nif, skin_id) else {
        let map = build_global_to_local(&skin_data.bone_names, &shape_bones);
        return Ok((shape_bones, map));
    };
    let mut bone_refs: Vec<NifValue> = array(skin.get_field("Bones")).to_vec();

    let mut name_to_block: HashMap<&str, usize> = HashMap::new();
    for block in &nif.blocks {
        if let Some(NifValue::String(name)) = block.get_field("Name")
            && !name.is_empty()
        {
            name_to_block.insert(name, block.block_id);
        }
    }
    let data_id = ref_id(skin.get_field("Data")).filter(|d| *d >= 0).filter(|d| block_at(nif, *d).is_some());
    let mut bone_list: Vec<NifValue> =
        data_id.map(|d| array(nif.blocks[d as usize].get_field("Bone List")).to_vec()).unwrap_or_default();

    for bname in new_bones {
        let Some(&block_id) = name_to_block.get(bname.as_str()) else { continue };
        bone_refs.push(NifValue::Ref(block_id as i32));
        shape_bones.push(bname.clone());
        if data_id.is_some() {
            let mat = skin_data
                .bone_names
                .iter()
                .position(|n| n == bname)
                .and_then(|gi| skin_data.inv_bind_transforms.get(gi))
                .copied()
                .unwrap_or(super::reference_body::IDENTITY4);
            let f = |v: f32| NifValue::Float(f64::from(v));
            bone_list.push(strukt([
                (
                    "Rotation",
                    strukt([
                        ("m11", f(mat[0][0])),
                        ("m12", f(mat[1][0])),
                        ("m13", f(mat[2][0])),
                        ("m21", f(mat[0][1])),
                        ("m22", f(mat[1][1])),
                        ("m23", f(mat[2][1])),
                        ("m31", f(mat[0][2])),
                        ("m32", f(mat[1][2])),
                        ("m33", f(mat[2][2])),
                    ]),
                ),
                ("Translation", strukt([("x", f(mat[0][3])), ("y", f(mat[1][3])), ("z", f(mat[2][3]))])),
                ("Scale", NifValue::Float(1.0)),
            ]));
        }
    }

    let skin_mut = &mut nif.blocks[skin_id as usize];
    skin_mut.set_field("Num Bones", NifValue::UInt(bone_refs.len() as u64));
    skin_mut.set_field("Bones", NifValue::Array(bone_refs));
    if let Some(d) = data_id {
        let data = &mut nif.blocks[d as usize];
        data.set_field("Num Bones", NifValue::UInt(bone_list.len() as u64));
        data.set_field("Bone List", NifValue::Array(bone_list));
    }
    let map = build_global_to_local(&skin_data.bone_names, &shape_bones);
    Ok((shape_bones, map))
}

/// Replace `Bone Weights` / `Bone Indices` of each vertex: top 4 by weight, renormalized, padded.
fn write_vertex_weights(
    vertex_data: &mut [NifValue],
    skin_data: &SkinData,
    vertex_offset: usize,
    global_to_local: &HashMap<usize, usize>,
) {
    for (i, vd) in vertex_data.iter_mut().enumerate() {
        let gi = vertex_offset + i;
        let (Some(weights), Some(indices)) = (skin_data.weights.get(gi), skin_data.bone_indices.get(gi)) else { break };
        let NifValue::Struct(fields) = vd else { continue };

        let mut pairs: Vec<(i64, f64)> = weights
            .iter()
            .zip(indices)
            .filter(|(w, _)| **w > 0.0)
            .map(|(w, gbi)| {
                let local = usize::try_from(*gbi).ok().and_then(|g| global_to_local.get(&g)).copied().unwrap_or(0);
                (local as i64, f64::from(*w))
            })
            .collect();
        pairs.sort_by(|a, b| b.1.total_cmp(&a.1));
        pairs.truncate(4);
        let total = pairs.iter().fold(0.0f64, |acc, (_, w)| acc + w);
        if total > 0.0 {
            for p in &mut pairs {
                p.1 /= total;
            }
        }
        pairs.resize(4, (0, 0.0));

        let existing = ["Bone Weights", "BoneWeights"]
            .iter()
            .find_map(|k| fields.get(*k).filter(|v| truthy(Some(v))));
        let target_key = if fields.contains_key("BoneWeights") { "BoneWeights" } else { "Bone Weights" };
        let combined = match existing {
            Some(NifValue::Array(a)) => match a.first() {
                Some(NifValue::Struct(first)) => {
                    Some((if first.contains_key("index") { "index" } else { "Index" }, if first.contains_key("weight") { "weight" } else { "Weight" }))
                }
                _ => None,
            },
            _ => None,
        };
        if let Some((key_idx, key_wt)) = combined {
            let entries = pairs
                .iter()
                .map(|(bi, w)| {
                    NifValue::Struct(IndexMap::from([
                        (key_idx.to_string(), NifValue::UInt(*bi as u64)),
                        (key_wt.to_string(), NifValue::Float(*w)),
                    ]))
                })
                .collect();
            fields.insert(target_key.to_string(), NifValue::Array(entries));
        } else {
            fields.insert(target_key.to_string(), NifValue::Array(pairs.iter().map(|(_, w)| NifValue::Float(*w)).collect()));
            fields.insert("Bone Indices".to_string(), NifValue::Array(pairs.iter().map(|(bi, _)| NifValue::UInt(*bi as u64)).collect()));
        }
    }
}

fn ensure_segments_synced(nif: &NifFile, shape_ids: &[usize], skin_data: &mut SkinData) -> Result<(), SkinNifError> {
    let has_fo4 = shape_ids.iter().any(|id| is_subtype(&nif.blocks[*id].type_name, "BSSubIndexTriShape"));
    if !has_fo4 {
        return Ok(());
    }
    let has_assigned = skin_data.num_triangles() > 0 && skin_data.segment_ids.iter().any(|s| *s >= 0);
    if has_assigned && !skin_data.segments.is_empty() {
        skin_data.segments = sync_fo4_segments_from_ids(skin_data).map_err(invalid)?;
    } else if has_assigned {
        let (segments, ids) = rebuild_fo4_segments_from_body_parts(skin_data, &skin_data.segment_ids).map_err(invalid)?;
        skin_data.segments = segments;
        skin_data.segment_ids = ids;
    }
    Ok(())
}

pub fn write_fo4_segments(nif: &mut NifFile, shape_id: usize, skin_data: &SkinData, tri_offset: usize) {
    if skin_data.segments.is_empty() {
        return;
    }
    let n_tris = array(nif.blocks[shape_id].get_field("Triangles")).len();
    let (tri_offset, shape_end) = (tri_offset as i64, (tri_offset + n_tris) as i64);
    let shape_segments: Vec<&SegmentInfo> = skin_data
        .segments
        .iter()
        .filter(|s| s.start_index < shape_end && s.start_index + s.num_primitives > tri_offset)
        .collect();
    if shape_segments.is_empty() {
        return;
    }

    let start_in_indices = |start: i64| NifValue::UInt(((start - tri_offset) * 3).max(0) as u64);
    let per_segment = |user_index: i64, bone_id: u32, cuts: &[f32]| {
        strukt([
            ("User Index", NifValue::UInt(user_index as u64)),
            ("Bone ID", NifValue::UInt(u64::from(bone_id))),
            ("Cut Offsets", NifValue::Array(cuts.iter().map(|c| NifValue::Float(f64::from(*c))).collect())),
            ("Num Cut Offsets", NifValue::UInt(cuts.len() as u64)),
        ])
    };
    let mut segment_list = Vec::new();
    let mut per_segment_data = Vec::new();
    for seg in shape_segments {
        let mut sub_list = Vec::new();
        if seg.sub_segments.is_empty() {
            per_segment_data.push(per_segment(seg.user_index, 0xFFFF_FFFF, &[]));
        } else {
            per_segment_data.push(per_segment(seg.user_index, 0xFFFF_FFFF, &[]));
            for ss in &seg.sub_segments {
                sub_list.push(strukt([
                    ("Start Index", start_in_indices(ss.start_index)),
                    ("Num Primitives", NifValue::UInt(ss.num_primitives as u64)),
                ]));
                per_segment_data.push(per_segment(ss.user_index, ss.bone_id, &ss.cut_offsets));
            }
        }
        segment_list.push(strukt([
            ("Start Index", start_in_indices(seg.start_index)),
            ("Num Primitives", NifValue::UInt(seg.num_primitives as u64)),
            ("Num Sub Segments", NifValue::UInt(sub_list.len() as u64)),
            ("Sub Segment", NifValue::Array(sub_list)),
        ]));
    }

    let shape = &mut nif.blocks[shape_id];
    shape.set_field("Num Segments", NifValue::UInt(segment_list.len() as u64));
    shape.set_field("Segment", NifValue::Array(segment_list));
    shape.set_field(
        "Segment Data",
        strukt([
            ("Num Segments", NifValue::UInt(per_segment_data.len() as u64)),
            ("Per Segment Data", NifValue::Array(per_segment_data)),
            ("SSF File", NifValue::String(skin_data.ssf_file.clone())),
        ]),
    );
}

pub fn write_dismember_partitions(nif: &mut NifFile, shape_id: usize, skin_data: &SkinData, tri_offset: usize, n_tris: usize) {
    let shape = &nif.blocks[shape_id];
    let Some(skin_id) = skin_ref_truthy_or(shape) else { return };
    let Some(skin) = block_at(nif, skin_id) else { return };
    if !is_subtype(&skin.type_name, "BSDismemberSkinInstance") {
        return;
    }
    let end = (tri_offset + n_tris).min(skin_data.segment_ids.len());
    let local_parts: &[i32] = skin_data.segment_ids.get(tri_offset..end).unwrap_or(&[]);
    let unique_parts: BTreeSet<i32> = local_parts.iter().copied().filter(|p| *p >= 0).collect();
    if unique_parts.is_empty() {
        return;
    }
    let sp_ref = ref_id(skin.get_field("Skin Partition")).filter(|r| *r >= 0);
    let triangles: Vec<Option<[i64; 3]>> = array(shape.get_field("Triangles")).iter().map(tri_verts).collect();

    let body_parts: Vec<NifValue> = unique_parts
        .iter()
        .map(|p| strukt([("Part Flag", NifValue::UInt(1)), ("Body Part", NifValue::UInt(*p as u64))]))
        .collect();
    let skin_mut = &mut nif.blocks[skin_id as usize];
    skin_mut.set_field("Num Partitions", NifValue::UInt(body_parts.len() as u64));
    skin_mut.set_field("Partitions", NifValue::Array(body_parts));

    let Some(sp_id) = sp_ref.filter(|r| block_at(nif, *r).is_some()) else { return };
    let mut new_partitions = Vec::new();
    for pid in &unique_parts {
        let tri_indices: Vec<usize> = (0..local_parts.len()).filter(|ti| local_parts[*ti] == *pid).collect();
        if tri_indices.is_empty() {
            continue;
        }
        let mut vert_set: BTreeSet<i64> = BTreeSet::new();
        let mut tris_for_part: Vec<[i64; 3]> = Vec::new();
        for ti in tri_indices {
            if let Some(Some(tri)) = triangles.get(ti) {
                vert_set.extend(*tri);
                tris_for_part.push(*tri);
            }
        }
        let vert_list: Vec<i64> = vert_set.into_iter().collect();
        let local_index: HashMap<i64, u64> = vert_list.iter().enumerate().map(|(li, v)| (*v, li as u64)).collect();
        let local_tris: Vec<NifValue> = tris_for_part
            .iter()
            .map(|t| {
                strukt([
                    ("v1", NifValue::UInt(local_index[&t[0]])),
                    ("v2", NifValue::UInt(local_index[&t[1]])),
                    ("v3", NifValue::UInt(local_index[&t[2]])),
                ])
            })
            .collect();
        new_partitions.push(strukt([
            ("Num Vertices", NifValue::UInt(vert_list.len() as u64)),
            ("Num Triangles", NifValue::UInt(local_tris.len() as u64)),
            ("Vertex Map", NifValue::Array(vert_list.iter().map(|v| NifValue::UInt(*v as u64)).collect())),
            ("Triangles", NifValue::Array(local_tris)),
        ]));
    }
    let sp = &mut nif.blocks[sp_id as usize];
    sp.set_field("Num Partitions", NifValue::UInt(new_partitions.len() as u64));
    sp.set_field("Partitions", NifValue::Array(new_partitions));
}
