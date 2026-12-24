use super::skin_data::{SegmentInfo, SkinData, SubSegmentInfo};
use super::k_nearest;

/// Bone name substring -> body part ID; ties on pattern length resolve to the first entry.
const BONE_TO_BODY_PART: &[(&str, i32)] = &[
    ("Pelvis", 30), ("Spine", 30), ("Chest", 30), ("COM", 30),
    ("Spine1", 30), ("Spine2", 30), ("Breast", 30),
    ("Head", 32), ("Neck", 32),
    ("Hair", 33),
    ("LArm", 34), ("L_Arm", 34), ("LeftArm", 34),
    ("L Arm", 34), ("LForeArm", 34), ("L UpperArm", 34),
    ("LArm_UpperArm", 34), ("LArm_ForeArm", 34),
    ("L Clavicle", 34), ("LArm_Collarbone", 34),
    ("RArm", 35), ("R_Arm", 35), ("RightArm", 35),
    ("R Arm", 35), ("RForeArm", 35), ("R UpperArm", 35),
    ("RArm_UpperArm", 35), ("RArm_ForeArm", 35),
    ("R Clavicle", 35), ("RArm_Collarbone", 35),
    ("LHand", 36), ("L_Hand", 36), ("LeftHand", 36),
    ("LArm_Hand", 36), ("LArm_Finger", 36),
    ("RHand", 36), ("R_Hand", 36), ("RightHand", 36),
    ("RArm_Hand", 36), ("RArm_Finger", 36),
    ("LLeg", 37), ("L_Leg", 37), ("LeftLeg", 37),
    ("L Leg", 37), ("LCalf", 37), ("L Thigh", 37),
    ("LLeg_Thigh", 37), ("LLeg_Calf", 37),
    ("RLeg", 38), ("R_Leg", 38), ("RightLeg", 38),
    ("R Leg", 38), ("RCalf", 38), ("R Thigh", 38),
    ("RLeg_Thigh", 38), ("RLeg_Calf", 38),
    ("LFoot", 39), ("L_Foot", 39), ("LeftFoot", 39), ("LLeg_Foot", 39),
    ("RFoot", 39), ("R_Foot", 39), ("RightFoot", 39), ("RLeg_Foot", 39),
    ("LToe", 39), ("RToe", 39),
    ("LLeg_Toe", 39), ("RLeg_Toe", 39),
];

pub const BODY_PART_IDS: &[(&str, i32)] = &[
    ("Body", 30), ("Head", 32), ("Hair", 33), ("L Arm", 34), ("R Arm", 35), ("L Hand", 36),
    ("R Hand", 36), ("L Leg", 37), ("R Leg", 38), ("L Foot", 39), ("R Foot", 39), ("Brain", 13),
    ("Weapon", 41), ("Shield", 42), ("Tail", 43), ("Long Hair", 44), ("Circlet", 45),
    ("Ears", 50), ("Mouth", 52), ("Eyes", 53), ("Beard", 54), ("Decap Head", 20), ("Decap", 21),
];

fn dominant_bone_for_triangle(tri: [u32; 3], weights: &[Vec<f32>], bone_indices: &[Vec<i32>]) -> i32 {
    let mut map: Vec<(i32, f64)> = Vec::new();
    for vi in tri {
        for (w, bi) in weights[vi as usize].iter().zip(&bone_indices[vi as usize]) {
            let w = f64::from(*w);
            if w > 0.0 {
                match map.iter_mut().find(|(b, _)| b == bi) {
                    Some(e) => e.1 += w,
                    None => map.push((*bi, w)),
                }
            }
        }
    }
    let mut best: Option<(i32, f64)> = None;
    for &(b, w) in &map {
        if best.is_none_or(|(_, bw)| w > bw) {
            best = Some((b, w));
        }
    }
    best.map_or(0, |(b, _)| b)
}

fn bone_name_to_part(bone_name: &str) -> i32 {
    if let Some((_, id)) = BONE_TO_BODY_PART.iter().find(|(p, _)| *p == bone_name) {
        return *id;
    }
    let mut best_len = 0;
    let mut best_part = 30;
    for (pattern, id) in BONE_TO_BODY_PART {
        if bone_name.contains(pattern) && pattern.len() > best_len {
            best_len = pattern.len();
            best_part = *id;
        }
    }
    best_part
}

fn centroids(sd_vertices: &[[f32; 3]], tris: &[[u32; 3]]) -> Vec<[f64; 3]> {
    let v = |i: u32, k: usize| f64::from(sd_vertices[i as usize][k]);
    tris.iter()
        .map(|t| std::array::from_fn(|k| (v(t[0], k) + v(t[1], k) + v(t[2], k)) / 3.0))
        .collect()
}

/// Each target triangle copies the segment ID of the reference triangle with the nearest centroid.
pub fn assign_partitions_from_reference(target: &SkinData, reference: &SkinData) -> Vec<i32> {
    let n = target.num_triangles();
    let mut out = vec![-1; n];
    if reference.num_triangles() == 0 || n == 0 {
        return out;
    }
    let ref_c = centroids(&reference.vertices, &reference.triangles);
    for (i, q) in centroids(&target.vertices, &target.triangles).into_iter().enumerate() {
        let ri = k_nearest(&ref_c, q, 1)[0].1;
        out[i] = reference.segment_ids.get(ri).copied().unwrap_or(-1);
    }
    out
}

/// Body part ID of the dominant bone per triangle; default 30 (Body).
pub fn assign_partitions_from_bones(sd: &SkinData) -> Vec<i32> {
    let mut out = vec![30; sd.num_triangles()];
    if out.is_empty() || sd.bone_names.is_empty() {
        return out;
    }
    for (i, tri) in sd.triangles.iter().enumerate() {
        let dom = dominant_bone_for_triangle(*tri, &sd.weights, &sd.bone_indices);
        if dom >= 0 && (dom as usize) < sd.bone_names.len() {
            out[i] = bone_name_to_part(&sd.bone_names[dom as usize]);
        }
    }
    out
}

pub fn rebuild_fo4_segments(sd: &SkinData) -> Result<Vec<SegmentInfo>, String> {
    rebuild_fo4_segments_from_body_parts(sd, &sd.segment_ids).map(|(s, _)| s)
}

/// One segment (with one sub-segment) per contiguous run of a body part ID.
/// Returns the segments and the per-triangle segment index array.
pub fn rebuild_fo4_segments_from_body_parts(
    sd: &SkinData,
    body_part_ids: &[i32],
) -> Result<(Vec<SegmentInfo>, Vec<i32>), String> {
    let n = sd.num_triangles();
    if n == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    if body_part_ids.len() != n {
        return Err(format!("Expected {n} body part IDs, got {}", body_part_ids.len()));
    }
    let norm = |p: i32| if p < 0 { 30 } else { p };
    let mut segments = Vec::new();
    let mut segment_ids = vec![-1; n];
    let mut start = 0;
    while start < n {
        let pid = norm(body_part_ids[start]);
        let mut end = start + 1;
        while end < n && norm(body_part_ids[end]) == pid {
            end += 1;
        }
        let count = (end - start) as i64;
        segments.push(SegmentInfo {
            start_index: start as i64,
            num_primitives: count,
            sub_segments: vec![SubSegmentInfo::new(start as i64, count, i64::from(pid))],
            user_index: i64::from(pid),
        });
        for s in &mut segment_ids[start..end] {
            *s = segments.len() as i32 - 1;
        }
        start = end;
    }
    Ok((segments, segment_ids))
}

/// Rebuild segment ranges from per-triangle segment indexes, keeping template metadata.
/// Rewrites `sd.segment_ids` to the new indexes and returns the new segments.
pub fn sync_fo4_segments_from_ids(sd: &mut SkinData) -> Result<Vec<SegmentInfo>, String> {
    let n = sd.num_triangles();
    if n == 0 {
        return Ok(Vec::new());
    }
    if sd.segment_ids.len() != n {
        return Err(format!("Expected {n} segment IDs, got {}", sd.segment_ids.len()));
    }
    let mut synced: Vec<SegmentInfo> = Vec::new();
    let mut remapped = vec![-1; n];
    let mut start = 0;
    while start < n {
        let seg_id = sd.segment_ids[start];
        let mut end = start + 1;
        while end < n && sd.segment_ids[end] == seg_id {
            end += 1;
        }
        if seg_id >= 0 {
            let count = (end - start) as i64;
            let template = sd.segments.get(seg_id as usize);
            let (user_index, sub_segments) = match template {
                Some(t) => (
                    t.user_index,
                    t.sub_segments
                        .first()
                        .map(|s| {
                            vec![SubSegmentInfo {
                                start_index: start as i64,
                                num_primitives: count,
                                user_index: s.user_index,
                                bone_id: s.bone_id,
                                cut_offsets: s.cut_offsets.clone(),
                            }]
                        })
                        .unwrap_or_default(),
                ),
                None => (
                    i64::from(seg_id),
                    vec![SubSegmentInfo::new(start as i64, count, i64::from(seg_id))],
                ),
            };
            for r in &mut remapped[start..end] {
                *r = synced.len() as i32;
            }
            synced.push(SegmentInfo { start_index: start as i64, num_primitives: count, sub_segments, user_index });
        }
        start = end;
    }
    sd.segment_ids = remapped;
    Ok(synced)
}

/// SSF path mirroring the NIF path: backslash-delimited, rooted at `meshes\`, `.ssf` suffix.
pub fn generate_ssf_path(nif_path: &str) -> String {
    let parts: Vec<&str> = nif_path.split(['\\', '/']).filter(|p| !p.is_empty() && *p != ".").collect();
    let mut rel: Vec<&str> = match parts.iter().position(|p| p.eq_ignore_ascii_case("meshes")) {
        Some(i) => parts[i..].to_vec(),
        None => vec!["meshes", parts.last().copied().unwrap_or("")],
    };
    let name = rel.pop().unwrap_or("");
    let stem = match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => &name[..i],
        _ => name,
    };
    rel.push("");
    format!("{}{stem}.ssf", rel.join("\\"))
}

#[derive(Debug, Clone, PartialEq)]
pub struct PartitionBlock {
    pub body_part: i32,
    pub bones: Vec<i32>,
    pub triangles: Vec<[u32; 3]>,
    pub vertex_map: Vec<u32>,
}

fn tri_bones(sd: &SkinData, tri: [u32; 3]) -> Vec<i32> {
    let mut out = Vec::new();
    for vi in tri {
        for (w, bi) in sd.weights[vi as usize].iter().zip(&sd.bone_indices[vi as usize]) {
            if *w > 0.0 {
                out.push(*bi);
            }
        }
    }
    out
}

pub fn generate_skin_partition_blocks(sd: &SkinData, max_bones_per_partition: usize) -> Vec<PartitionBlock> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut groups: BTreeMap<i32, Vec<usize>> = BTreeMap::new();
    for ti in 0..sd.num_triangles() {
        groups.entry(sd.segment_ids[ti]).or_default().push(ti);
    }
    let mut out = Vec::new();
    for (pid, tri_indices) in groups {
        let mut verts: BTreeSet<u32> = BTreeSet::new();
        let mut bones: BTreeSet<i32> = BTreeSet::new();
        for &ti in &tri_indices {
            let t = sd.triangles[ti];
            verts.extend(t);
            bones.extend(tri_bones(sd, t));
        }
        if bones.len() <= max_bones_per_partition {
            out.push(PartitionBlock {
                body_part: pid,
                bones: bones.into_iter().collect(),
                triangles: tri_indices.iter().map(|&ti| sd.triangles[ti]).collect(),
                vertex_map: verts.into_iter().collect(),
            });
            continue;
        }
        let mut remaining = tri_indices;
        while !remaining.is_empty() {
            let mut sub_tris = Vec::new();
            let mut sub_bones: BTreeSet<i32> = BTreeSet::new();
            let mut still = Vec::new();
            for ti in remaining {
                let mut candidate = sub_bones.clone();
                candidate.extend(tri_bones(sd, sd.triangles[ti]));
                if candidate.len() <= max_bones_per_partition {
                    sub_bones = candidate;
                    sub_tris.push(ti);
                } else {
                    still.push(ti);
                }
            }
            if sub_tris.is_empty() {
                break; // one triangle over the bone limit would loop forever
            }
            let sub_verts: BTreeSet<u32> = sub_tris.iter().flat_map(|&ti| sd.triangles[ti]).collect();
            out.push(PartitionBlock {
                body_part: pid,
                bones: sub_bones.into_iter().collect(),
                triangles: sub_tris.iter().map(|&ti| sd.triangles[ti]).collect(),
                vertex_map: sub_verts.into_iter().collect(),
            });
            remaining = still;
        }
    }
    out
}
