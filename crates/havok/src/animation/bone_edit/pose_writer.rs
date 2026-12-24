//! Deltas are parent-local, so per bone and frame: `new_rot = delta_rot * rot`,
//! `new_pos = pos + delta_pos`. No FK walk is needed.

use std::collections::{BTreeSet, HashMap};

use super::spline_patcher::SplinePatcher;
use super::{
    PoseEdits, Quat, direct_int, find_object, find_object_mut, int_array, member, member_mut,
    quat_multiply, quat_normalize, set_direct_int, set_int_array,
};
use crate::hkx::types::HkxValue;
use crate::hkx::{HkxFile, HkxObject};

type Res<T> = Result<T, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteResult {
    pub success: bool,
    pub message: String,
    pub compression_type: String,
    pub bones_modified: Vec<String>,
}

impl Default for WriteResult {
    fn default() -> Self {
        Self { success: true, message: String::new(), compression_type: "unknown".into(), bones_modified: Vec::new() }
    }
}

const COMPRESSION_CLASSES: [(&str, &str); 3] = [
    ("hkaLosslessCompressedAnimation", "lossless"),
    ("hkaSplineCompressedAnimation", "spline"),
    ("hkaInterleavedUncompressedAnimation", "interleaved"),
];

/// `lossless` / `spline` / `interleaved` / `unknown`, by the first animation object in the file.
pub fn detect_compression_type(file: &HkxFile) -> &'static str {
    file.objects()
        .iter()
        .find_map(|o| COMPRESSION_CLASSES.iter().find(|(c, _)| *c == o.class_name).map(|(_, t)| *t))
        .unwrap_or("unknown")
}

/// `bone index recorded in the binding -> track index`.
pub fn build_bone_to_track_map(file: &HkxFile) -> HashMap<i128, usize> {
    let Some(binding) = find_object(file, "hkaAnimationBinding") else { return HashMap::new() };
    int_array(binding, "transformTrackToBoneIndices")
        .map(|v| v.into_iter().enumerate().map(|(track, bone)| (bone, track)).collect())
        .unwrap_or_default()
}

fn animation_track_count(file: &HkxFile) -> i128 {
    ["hkaSplineCompressedAnimation", "hkaLosslessCompressedAnimation", "hkaInterleavedUncompressedAnimation"]
        .iter()
        .find_map(|c| find_object(file, c))
        .map_or(0, |a| direct_int(a, "numberOfTransformTracks", 0))
}

/// `bone name -> track index`. An empty binding means the Havok identity convention
/// (track i is bone i); tracks whose bone index is outside the skeleton are dropped.
pub fn build_track_name_map(file: &HkxFile, bone_names: &[String]) -> HashMap<String, usize> {
    let Some(binding) = find_object(file, "hkaAnimationBinding") else { return HashMap::new() };
    let n = bone_names.len();
    let indices = int_array(binding, "transformTrackToBoneIndices").unwrap_or_default();
    let mut map = HashMap::new();
    if indices.is_empty() {
        let num_tracks = animation_track_count(file).max(0) as usize;
        for (track, name) in bone_names.iter().enumerate().take(num_tracks) {
            map.insert(name.clone(), track);
        }
        return map;
    }
    for (track, bone) in indices.into_iter().enumerate() {
        if (0..n as i128).contains(&bone) {
            map.insert(bone_names[bone as usize].clone(), track);
        }
    }
    map
}

/// Index of a bone name; the last duplicate wins.
fn bone_index(bone_names: &[String], name: &str) -> Option<usize> {
    bone_names.iter().rposition(|n| n == name)
}

pub fn apply_pose_to_animation(file: &mut HkxFile, pose: &PoseEdits, bone_names: &[String]) -> WriteResult {
    let mut result = WriteResult::default();
    if pose.is_empty() {
        result.message = "Pose is empty; nothing to write".into();
        return result;
    }
    let fmt = detect_compression_type(file);
    result.compression_type = fmt.into();
    if fmt == "unknown" {
        result.success = false;
        result.message = "Unknown animation compression type".into();
        return result;
    }

    let mut track_name_map = build_track_name_map(file, bone_names);
    let mut missing_names: Vec<String> = Vec::new();
    let mut missing_bone_indices: Vec<usize> = Vec::new();
    for bone in pose.edited_bones() {
        if track_name_map.contains_key(bone) {
            continue;
        }
        if let Some(bi) = bone_index(bone_names, bone) {
            missing_names.push(bone.to_string());
            missing_bone_indices.push(bi);
        }
    }

    let mut skipped_msg = String::new();
    if !missing_names.is_empty() {
        if fmt == "spline" {
            let shown = missing_names.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
            let more = if missing_names.len() > 4 { "..." } else { "" };
            skipped_msg = format!(" (skipped {} bone(s) with no track: {shown}{more})", missing_names.len());
        } else if let Err(e) =
            add_identity_tracks(file, &missing_bone_indices, &missing_names, fmt, &mut track_name_map)
        {
            result.success = false;
            result.message = format!("Failed to add tracks: {e}");
            return result;
        }
    }

    let written = match fmt {
        "lossless" => write_lossless(file, pose, &track_name_map),
        "interleaved" => write_interleaved(file, pose, &track_name_map),
        _ => write_spline(file, pose, &track_name_map),
    };
    match written {
        Ok(modified) => {
            result.message = format!("Modified {} bone(s){skipped_msg}", modified.len());
            result.bones_modified = modified.into_iter().collect();
        }
        Err(e) => {
            result.success = false;
            result.message = format!("Write failed: {e}");
        }
    }
    result
}

fn take_f32s(obj: &HkxObject, name: &str) -> Option<Vec<f32>> {
    match member(obj, name)? {
        HkxValue::Array(items) => items.iter().map(|v| if let HkxValue::F32(x) = v { Some(*x) } else { None }).collect(),
        _ => None,
    }
}

fn set_f32s(obj: &mut HkxObject, name: &str, values: &[f32]) {
    if let Some(HkxValue::Array(items)) = member_mut(obj, name) {
        *items = values.iter().map(|&x| HkxValue::F32(x)).collect();
    }
}

fn take_f32_lists<const N: usize>(obj: &HkxObject, name: &str) -> Option<Vec<[f32; N]>> {
    match member(obj, name)? {
        HkxValue::Array(items) => items
            .iter()
            .map(|v| match v {
                HkxValue::F32List(l) if l.len() >= N => Some(std::array::from_fn(|i| l[i])),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// Rewrites the first `N` floats of each row, keeping any extra floats a row carried.
fn set_f32_lists<const N: usize>(obj: &mut HkxObject, name: &str, rows: &[[f32; N]]) {
    if let Some(HkxValue::Array(items)) = member_mut(obj, name) {
        let old = std::mem::take(items);
        *items = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let mut list = match old.get(i) {
                    Some(HkxValue::F32List(l)) => l.clone(),
                    _ => Vec::new(),
                };
                list.resize(list.len().max(N), 0.0);
                list[..N].copy_from_slice(row);
                HkxValue::F32List(list)
            })
            .collect();
    }
}

fn q_from_f32(q: [f32; 4]) -> Quat {
    q.map(|c| c as f64)
}

fn q_to_f32(q: Quat) -> [f32; 4] {
    q.map(|c| c as f32)
}

fn lookup(map: &HashMap<String, usize>, bone: &str) -> Option<usize> {
    map.get(bone).copied()
}

fn write_lossless(file: &mut HkxFile, pose: &PoseEdits, map: &HashMap<String, usize>) -> Res<BTreeSet<String>> {
    let anim = find_object_mut(file, "hkaLosslessCompressedAnimation").ok_or("No hkaLosslessCompressedAnimation found")?;
    let num_frames = direct_int(anim, "numFrames", 1).max(0) as usize;
    let missing = || "Lossless animation missing required arrays".to_string();
    let mut trans_tao = int_array(anim, "translationTypeAndOffsets").ok_or_else(missing)?;
    let mut rot_tao = int_array(anim, "rotationTypeAndOffsets").ok_or_else(missing)?;
    let mut static_t = take_f32s(anim, "staticTranslations").ok_or_else(missing)?;
    let mut dyn_t = take_f32s(anim, "dynamicTranslations").ok_or_else(missing)?;
    let mut static_r = take_f32_lists::<4>(anim, "staticRotations").ok_or_else(missing)?;
    let mut dyn_r = take_f32_lists::<4>(anim, "dynamicRotations").ok_or_else(missing)?;

    let mut modified = BTreeSet::new();
    for (bone, delta) in &pose.translations {
        let Some(track) = lookup(map, bone).filter(|&t| t < trans_tao.len()) else { continue };
        compose_translation(track, *delta, &mut trans_tao, &mut static_t, &mut dyn_t, num_frames);
        modified.insert(bone.clone());
    }
    for (bone, delta) in &pose.rotations {
        let Some(track) = lookup(map, bone).filter(|&t| t < rot_tao.len()) else { continue };
        compose_rotation(track, *delta, &mut rot_tao, &mut static_r, &mut dyn_r, num_frames);
        modified.insert(bone.clone());
    }

    let tpl = HkxValue::U64(0);
    set_int_array(anim, "translationTypeAndOffsets", &trans_tao, &tpl);
    set_int_array(anim, "rotationTypeAndOffsets", &rot_tao, &tpl);
    set_f32s(anim, "staticTranslations", &static_t);
    set_f32s(anim, "dynamicTranslations", &dyn_t);
    set_f32_lists(anim, "staticRotations", &static_r);
    set_f32_lists(anim, "dynamicRotations", &dyn_r);
    Ok(modified)
}

fn add_f32(x: &mut f32, d: f64) {
    *x = (*x as f64 + d) as f32;
}

fn compose_translation(
    track: usize,
    delta: [f64; 3],
    tao: &mut [i128],
    static_t: &mut Vec<f32>,
    dyn_t: &mut [f32],
    num_frames: usize,
) {
    let entry = tao[track];
    let offset = (entry >> 2) as usize;
    match entry & 3 {
        0 => {
            let new_idx = static_t.len() / 3;
            static_t.extend(delta.map(|d| d as f32));
            tao[track] = ((new_idx as i128) << 2) | 1;
        }
        1 => {
            let base = offset * 3;
            if base + 2 < static_t.len() {
                (0..3).for_each(|i| add_f32(&mut static_t[base + i], delta[i]));
            }
        }
        2 => {
            for f in 0..num_frames {
                let base = (offset + f) * 3;
                if base + 2 < dyn_t.len() {
                    (0..3).for_each(|i| add_f32(&mut dyn_t[base + i], delta[i]));
                }
            }
        }
        _ => {}
    }
}

fn premultiply(delta: Quat, old: [f32; 4]) -> [f32; 4] {
    q_to_f32(quat_normalize(quat_multiply(delta, q_from_f32(old))))
}

fn compose_rotation(
    track: usize,
    delta: Quat,
    tao: &mut [i128],
    static_r: &mut Vec<[f32; 4]>,
    dyn_r: &mut [[f32; 4]],
    num_frames: usize,
) {
    let entry = tao[track];
    let offset = (entry >> 2) as usize;
    match entry & 3 {
        0 => {
            let new_idx = static_r.len();
            static_r.push(q_to_f32(delta));
            tao[track] = ((new_idx as i128) << 2) | 1;
        }
        1 => {
            if let Some(q) = static_r.get_mut(offset) {
                *q = premultiply(delta, *q);
            }
        }
        2 => {
            for f in 0..num_frames {
                if let Some(q) = dyn_r.get_mut(offset + f) {
                    *q = premultiply(delta, *q);
                }
            }
        }
        _ => {}
    }
}

/// Rows are frame-major QsTransforms: `[px py pz pw  rx ry rz rw  sx sy sz sw]`.
fn write_interleaved(file: &mut HkxFile, pose: &PoseEdits, map: &HashMap<String, usize>) -> Res<BTreeSet<String>> {
    let anim = find_object_mut(file, "hkaInterleavedUncompressedAnimation")
        .ok_or("No hkaInterleavedUncompressedAnimation found")?;
    let num_tracks = direct_int(anim, "numberOfTransformTracks", 0).max(0) as usize;
    if num_tracks == 0 {
        return Ok(BTreeSet::new());
    }
    let mut rows = take_f32_lists::<12>(anim, "transforms").ok_or("Interleaved animation has no transforms array")?;
    if rows.is_empty() || rows.len() % num_tracks != 0 {
        return Ok(BTreeSet::new());
    }
    let num_frames = rows.len() / num_tracks;

    let mut modified = BTreeSet::new();
    for (bone, delta) in &pose.translations {
        let Some(track) = lookup(map, bone).filter(|&t| t < num_tracks) else { continue };
        for f in 0..num_frames {
            let row = &mut rows[f * num_tracks + track];
            (0..3).for_each(|i| add_f32(&mut row[i], delta[i]));
        }
        modified.insert(bone.clone());
    }
    for (bone, delta) in &pose.rotations {
        let Some(track) = lookup(map, bone).filter(|&t| t < num_tracks) else { continue };
        for f in 0..num_frames {
            let row = &mut rows[f * num_tracks + track];
            let q = premultiply(*delta, [row[4], row[5], row[6], row[7]]);
            row[4..8].copy_from_slice(&q);
        }
        modified.insert(bone.clone());
    }
    set_f32_lists(anim, "transforms", &rows);
    Ok(modified)
}

/// A bone whose edit cannot be applied (e.g. a static-position track) still counts as modified,
/// and only a warning is logged there.
fn write_spline(file: &mut HkxFile, pose: &PoseEdits, map: &HashMap<String, usize>) -> Res<BTreeSet<String>> {
    let mut patcher = SplinePatcher::from_hkx_file(file)?;
    let mut modified = BTreeSet::new();
    for (bone, delta) in &pose.translations {
        let Some(track) = lookup(map, bone) else { continue };
        if patcher.offset_translation(track, *delta, 0).is_ok() {
            modified.insert(bone.clone());
        }
    }
    for (bone, delta) in &pose.rotations {
        let Some(track) = lookup(map, bone) else { continue };
        if patcher.offset_rotation(track, *delta, 0).is_ok() {
            modified.insert(bone.clone());
        }
    }
    patcher.write_to_hkx_file(file)?;
    Ok(modified)
}

fn add_identity_tracks(
    file: &mut HkxFile,
    bone_indices: &[usize],
    bone_names: &[String],
    fmt: &str,
    map: &mut HashMap<String, usize>,
) -> Res<()> {
    let Some(binding) = find_object_mut(file, "hkaAnimationBinding") else { return Ok(()) };
    let Some(mut tti) = int_array(binding, "transformTrackToBoneIndices") else { return Ok(()) };
    for (&bone_idx, name) in bone_indices.iter().zip(bone_names) {
        map.insert(name.clone(), tti.len());
        tti.push(bone_idx as i128);
    }
    set_int_array(binding, "transformTrackToBoneIndices", &tti, &HkxValue::I16(0));
    let num_new = bone_indices.len();

    if fmt == "lossless" {
        let Some(anim) = find_object_mut(file, "hkaLosslessCompressedAnimation") else { return Ok(()) };
        for name in ["translationTypeAndOffsets", "rotationTypeAndOffsets", "scaleTypeAndOffsets"] {
            if let Some(mut v) = int_array(anim, name) {
                v.extend(std::iter::repeat_n(0, num_new));
                set_int_array(anim, name, &v, &HkxValue::U64(0));
            }
        }
        let old_n = direct_int(anim, "numberOfTransformTracks", 0);
        set_direct_int(anim, "numberOfTransformTracks", old_n + num_new as i128);
    } else if fmt == "interleaved" {
        let Some(anim) = find_object_mut(file, "hkaInterleavedUncompressedAnimation") else { return Ok(()) };
        let old_n = direct_int(anim, "numberOfTransformTracks", 0).max(0) as usize;
        if old_n == 0 {
            return Ok(());
        }
        let Some(rows) = take_f32_lists::<12>(anim, "transforms") else { return Ok(()) };
        if rows.is_empty() || rows.len() % old_n != 0 {
            return Ok(());
        }
        let identity = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0];
        let mut grown = Vec::with_capacity(rows.len() / old_n * (old_n + num_new));
        for frame in rows.chunks(old_n) {
            grown.extend_from_slice(frame);
            grown.extend(std::iter::repeat_n(identity, num_new));
        }
        if let Some(HkxValue::Array(items)) = member_mut(anim, "transforms") {
            *items = grown.into_iter().map(|r| HkxValue::F32List(r.to_vec())).collect();
        }
        set_direct_int(anim, "numberOfTransformTracks", (old_n + num_new) as i128);
    }
    Ok(())
}
