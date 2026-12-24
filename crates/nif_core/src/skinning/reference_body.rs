//! Reference body loading: extract `SkinData` from NIF files and detect skeletons. Per-vertex arrays are float32, and the
//! shape-to-world bake multiplies float32 matrices the way numpy's BLAS-backed matmul does (sequential fused multiply-add
//! over the shared dimension).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::nif_access::{
    array, block_at, field_f64, field_int, int, is_subtype, mat_named, name_str, num, ref_id, skin_ref_negative_fallback,
    skin_ref_truthy_or, tri_verts, truthy, xyz,
};
use super::skeleton_profiles::profiles_for;
use super::skin_data::{SegmentInfo, SkinData, SubSegmentInfo};
use crate::model::{NifBlock, NifFile, NifValue};

pub use super::skeleton_profiles::{SKELETON_PROFILES, SkeletonProfile};

#[derive(Debug, thiserror::Error)]
pub enum SkinNifError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
}

pub type Mat4 = [[f32; 4]; 4];

pub const IDENTITY4: Mat4 = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];

/// Profile key of `game` whose `bone_signatures` best match `bone_names`, requiring at least half.
pub fn detect_skeleton(bone_names: &[String], game: &str) -> Option<&'static str> {
    let profiles = profiles_for(game)?;
    let bone_set: HashSet<&str> = bone_names.iter().map(String::as_str).collect();
    let mut best: Option<&SkeletonProfile> = None;
    let mut best_score = 0;
    for profile in profiles {
        if profile.bone_signatures.is_empty() {
            continue;
        }
        let matches = profile.bone_signatures.iter().filter(|s| bone_set.contains(**s)).count();
        if matches > best_score {
            best_score = matches;
            best = Some(profile);
        }
    }
    let best = best?;
    (best_score as f64 >= best.bone_signatures.len() as f64 / 2.0).then_some(best.key)
}

/// 4x4 local transform from a block's Translation/Rotation/Scale (float32, scale folded into the rotation).
/// `m{row}{col}` is read straight into `[row][col]` here, unlike the inverse bind reader.
fn nif_local_matrix(block: &NifBlock) -> Mat4 {
    let t = xyz(block.get_field("Translation"));
    let r = block.get_field("Rotation");
    let s = block.get_field("Scale").and_then(num).unwrap_or(1.0);
    let row = |i: usize| {
        let entry = |c: usize| (mat_named(r, i + 1, c + 1, if c == i { 1.0 } else { 0.0 }) * s) as f32;
        [entry(0), entry(1), entry(2), t[i] as f32]
    };
    [row(0), row(1), row(2), [0.0, 0.0, 0.0, 1.0]]
}

fn fma_dot(a: impl Iterator<Item = f32>, b: impl Iterator<Item = f32>) -> f32 {
    a.zip(b).fold(0.0f32, |acc, (x, y)| x.mul_add(y, acc))
}

fn matmul4(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [[0.0f32; 4]; 4];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, cell) in row.iter_mut().enumerate() {
            *cell = fma_dot(a[i].iter().copied(), (0..4).map(|k| b[k][j]));
        }
    }
    out
}

/// `{shape block index: world matrix}` for every BSTriShape reachable from the footer roots.
fn build_shape_world_transforms(nif: &NifFile) -> HashMap<usize, Mat4> {
    fn walk(nif: &NifFile, id: i64, parent: &Mat4, out: &mut HashMap<usize, Mat4>, depth: usize) {
        let Some(block) = block_at(nif, id) else { return };
        if depth > 1024 {
            return;
        }
        let world = matmul4(parent, &nif_local_matrix(block));
        if is_subtype(&block.type_name, "BSTriShape") {
            out.insert(block.block_id, world);
        }
        for child in array(block.get_field("Children")) {
            if let Some(cid) = int(child).filter(|c| *c >= 0) {
                walk(nif, cid, &world, out, depth + 1);
            }
        }
    }
    let mut roots: Vec<i64> = nif.header.footer_roots.iter().map(|r| i64::from(*r)).collect();
    if roots.is_empty() && !nif.blocks.is_empty() {
        roots.push(0);
    }
    let mut out = HashMap::new();
    for root in roots {
        walk(nif, root, &IDENTITY4, &mut out, 0);
    }
    out
}

/// numpy `allclose(m, eye)` for float32 operands (tolerances evaluated in float32).
fn is_identity_close(m: &Mat4) -> bool {
    let (atol, rtol) = (1e-8f32, 1e-5f32);
    (0..4).all(|i| {
        (0..4).all(|j| {
            let y = IDENTITY4[i][j];
            (m[i][j] - y).abs() <= atol + rtol * y.abs()
        })
    })
}

#[derive(Default)]
struct ShapeArrays {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    uvs: Vec<[f32; 2]>,
    weights: Vec<[f32; 4]>,
    bone_idx: Vec<[i32; 4]>,
    colors: Vec<[f32; 4]>,
    has_colors: bool,
}

fn read_vertices(vertex_data: &[NifValue]) -> ShapeArrays {
    let n = vertex_data.len();
    let mut out = ShapeArrays {
        positions: vec![[0.0; 3]; n],
        normals: vec![[0.0; 3]; n],
        uvs: vec![[0.0; 2]; n],
        weights: vec![[0.0; 4]; n],
        bone_idx: vec![[0; 4]; n],
        colors: vec![[1.0; 4]; n],
        has_colors: false,
    };
    for (i, vd) in vertex_data.iter().enumerate() {
        let NifValue::Struct(fields) = vd else { continue };
        let p = xyz(fields.get("Vertex"));
        out.positions[i] = [p[0] as f32, p[1] as f32, p[2] as f32];
        if truthy(fields.get("Normal")) {
            let nrm = xyz(fields.get("Normal"));
            out.normals[i] = [nrm[0] as f32, nrm[1] as f32, nrm[2] as f32];
        }
        if truthy(fields.get("UV")) {
            let uv = fields.get("UV");
            out.uvs[i] = [field_f64(uv, "u", 0.0) as f32, field_f64(uv, "v", 0.0) as f32];
        }
        if let Some(vc @ NifValue::Struct(s)) = fields.get("Vertex Colors")
            && !s.is_empty()
        {
            let c = |k: &str| (field_f64(Some(vc), k, 255.0) / 255.0) as f32;
            out.colors[i] = [c("r"), c("g"), c("b"), c("a")];
            out.has_colors = true;
        }
        let weights = ["Bone Weights", "BoneWeights"].iter().find_map(|k| fields.get(*k).filter(|v| truthy(Some(v))));
        let indices = array(fields.get("Bone Indices"));
        let set_indices = |slot: &mut [i32; 4]| {
            for (j, b) in indices.iter().take(4).enumerate() {
                slot[j] = int(b).unwrap_or(0) as i32;
            }
        };
        match weights {
            Some(NifValue::Array(bw)) if matches!(bw.first(), Some(NifValue::Struct(_))) => {
                for (j, entry) in bw.iter().take(4).enumerate() {
                    let NifValue::Struct(e) = entry else { continue };
                    out.bone_idx[i][j] = e.get("index").or_else(|| e.get("Index")).and_then(int).unwrap_or(0) as i32;
                    out.weights[i][j] = e.get("weight").or_else(|| e.get("Weight")).and_then(num).unwrap_or(0.0) as f32;
                }
            }
            Some(NifValue::Array(bw)) => {
                for (j, w) in bw.iter().take(4).enumerate() {
                    out.weights[i][j] = num(w).unwrap_or(0.0) as f32;
                }
                set_indices(&mut out.bone_idx[i]);
            }
            _ => {}
        }
    }
    out
}

fn bake_world(arrays: &mut ShapeArrays, world: &Mat4) {
    for p in &mut arrays.positions {
        let h = [p[0], p[1], p[2], 1.0];
        *p = std::array::from_fn(|j| fma_dot(h.iter().copied(), world[j].iter().copied()));
    }
    for n in &mut arrays.normals {
        let r: [f32; 3] = std::array::from_fn(|j| fma_dot(n.iter().copied(), world[j].iter().take(3).copied()));
        let mut len = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2]).sqrt();
        if len < 1e-8 {
            len = 1.0;
        }
        *n = [r[0] / len, r[1] / len, r[2] / len];
    }
}

/// Bone node names referenced by the shape's skin instance (bone refs that resolve to no block are skipped).
pub fn get_skin_bone_names(nif: &NifFile, shape: &NifBlock) -> Vec<String> {
    let Some(skin_id) = skin_ref_negative_fallback(shape) else { return Vec::new() };
    let Some(skin) = block_at(nif, skin_id) else { return Vec::new() };
    let mut names = Vec::new();
    for r in array(skin.get_field("Bones")) {
        let bone_id = ref_id(Some(r)).unwrap_or(-1);
        if bone_id >= 0 {
            if let Some(bone) = block_at(nif, bone_id) {
                let fallback = || format!("Bone_{bone_id}");
                let name = match bone.get_field("Name") {
                    Some(NifValue::String(s)) if !s.is_empty() => s.clone(),
                    Some(v @ (NifValue::Int(_) | NifValue::UInt(_))) if truthy(Some(v)) => {
                        let idx = int(v).unwrap_or(0).max(0) as usize;
                        nif.header.strings.get(idx).filter(|s| !s.is_empty()).cloned().unwrap_or_else(fallback)
                    }
                    _ => fallback(),
                };
                names.push(name);
            }
        } else {
            names.push(format!("Bone_{}", names.len()));
        }
    }
    names
}

fn get_skin_inv_binds(nif: &NifFile, shape: &NifBlock) -> Vec<Mat4> {
    let Some(skin_id) = skin_ref_truthy_or(shape) else { return Vec::new() };
    let Some(skin) = block_at(nif, skin_id) else { return Vec::new() };
    let Some(data_id) = ref_id(skin.get_field("Data")).filter(|r| *r >= 0) else { return Vec::new() };
    let Some(data) = block_at(nif, data_id) else { return Vec::new() };
    array(data.get_field("Bone List"))
        .iter()
        .map(|entry| {
            let (rot, trans) = match entry {
                NifValue::Struct(s) => (s.get("Rotation"), s.get("Translation")),
                _ => (None, None),
            };
            let t = xyz(trans);
            let m = |a, b, d| mat_named(rot, a, b, d) as f32;
            [
                [m(1, 1, 1.0), m(2, 1, 0.0), m(3, 1, 0.0), t[0] as f32],
                [m(1, 2, 0.0), m(2, 2, 1.0), m(3, 2, 0.0), t[1] as f32],
                [m(1, 3, 0.0), m(2, 3, 0.0), m(3, 3, 1.0), t[2] as f32],
                [0.0, 0.0, 0.0, 1.0],
            ]
        })
        .collect()
}

/// Nearest ancestor of each bone (within `bone_names`) in the NIF node tree, or -1.
fn extract_bone_parents(nif: &NifFile, bone_names: &[String]) -> Vec<i32> {
    if bone_names.is_empty() {
        return Vec::new();
    }
    let index: HashMap<&str, usize> = bone_names.iter().enumerate().map(|(i, n)| (n.as_str(), i)).collect();
    let mut block_name: HashMap<usize, &str> = HashMap::new();
    let mut block_parent: HashMap<usize, usize> = HashMap::new();
    for block in &nif.blocks {
        if let Some(name) = name_str(block).filter(|n| !n.is_empty()) {
            block_name.insert(block.block_id, name);
        }
        if let Some(NifValue::Array(children)) = block.get_field("Children") {
            for child in children {
                if let Some(c) = ref_id(Some(child)).filter(|c| *c >= 0) {
                    block_parent.insert(c as usize, block.block_id);
                }
            }
        }
    }
    let mut name_to_block: HashMap<&str, usize> = HashMap::new();
    for block in &nif.blocks {
        if let Some(name) = block_name.get(&block.block_id).filter(|n| index.contains_key(**n)) {
            name_to_block.insert(name, block.block_id);
        }
    }
    let mut parents = vec![-1; bone_names.len()];
    for (bone_idx, name) in bone_names.iter().enumerate() {
        let Some(&start) = name_to_block.get(name.as_str()) else { continue };
        let mut current = start;
        for _ in 0..=nif.blocks.len() {
            let Some(&parent) = block_parent.get(&current) else { break };
            if let Some(&pi) = block_name.get(&parent).and_then(|n| index.get(n)) {
                parents[bone_idx] = pi as i32;
                break;
            }
            current = parent;
        }
    }
    parents
}

fn extract_fo4_segments(shape: &NifBlock, tri_offset: i64) -> (Vec<SegmentInfo>, String) {
    if !is_subtype(&shape.type_name, "BSSubIndexTriShape") {
        return (Vec::new(), String::new());
    }
    let mut segments = Vec::new();
    for seg in array(shape.get_field("Segment")) {
        let NifValue::Struct(s) = seg else { continue };
        let subs = array(s.get("Sub Segment"))
            .iter()
            .filter(|ss| matches!(ss, NifValue::Struct(_)))
            .map(|ss| {
                SubSegmentInfo::new(
                    field_int(Some(ss), "Start Index", 0).div_euclid(3) + tri_offset,
                    field_int(Some(ss), "Num Primitives", 0),
                    0,
                )
            })
            .collect();
        segments.push(SegmentInfo {
            start_index: field_int(Some(seg), "Start Index", 0).div_euclid(3) + tri_offset,
            num_primitives: field_int(Some(seg), "Num Primitives", 0),
            sub_segments: subs,
            user_index: 0,
        });
    }
    if segments.is_empty() {
        return (segments, String::new());
    }

    let mut ssf = String::new();
    if let Some(NifValue::Struct(shared)) = shape.get_field("Segment Data") {
        if let Some(NifValue::String(f)) = shared.get("SSF File") {
            ssf = f.clone();
        }
        // One entry per segment, plus one per sub-segment for segments that have them: [parent, sub0, sub1, ...].
        let per = array(shared.get("Per Segment Data"));
        let mut flat = 0usize;
        for seg in &mut segments {
            if seg.sub_segments.is_empty() {
                if let Some(psd) = per.get(flat).filter(|p| matches!(p, NifValue::Struct(_))) {
                    seg.user_index = field_int(Some(psd), "User Index", 0);
                }
                flat = (flat + 1).min(per.len().max(flat));
            } else {
                flat = (flat + 1).min(per.len().max(flat));
                for ss in &mut seg.sub_segments {
                    if let Some(psd @ NifValue::Struct(p)) = per.get(flat) {
                        ss.user_index = field_int(Some(psd), "User Index", 0);
                        ss.bone_id = field_int(Some(psd), "Bone ID", 0xFFFF_FFFF) as u32;
                        if let Some(NifValue::Array(co)) = p.get("Cut Offsets") {
                            ss.cut_offsets = co.iter().map(|x| num(x).unwrap_or(0.0) as f32).collect();
                        }
                    }
                    flat = (flat + 1).min(per.len().max(flat));
                }
            }
        }
    }
    (segments, ssf)
}

/// Writes each segment's index over its triangle range. The shape-local array is indexed with
/// global (tri_offset-shifted) starts, so on a second segmented shape most assignments fall outside it.
fn assign_segment_ids(segment_ids: &mut [i32], segments: &[SegmentInfo], seg_id_offset: usize) {
    for (seg_idx, seg) in segments.iter().enumerate() {
        for ti in 0..seg.num_primitives {
            let idx = seg.start_index + ti;
            if (0..segment_ids.len() as i64).contains(&idx) {
                segment_ids[idx as usize] = (seg_idx + seg_id_offset) as i32;
            }
        }
    }
}

fn tri_key(v: [i64; 3]) -> Vec<i64> {
    let mut k = v.to_vec();
    k.sort_unstable();
    k.dedup();
    k
}

/// Per-triangle body part ids from BSDismemberSkinInstance + NiSkinPartition (Skyrim); `None` when absent.
pub fn extract_dismember_partitions(nif: &NifFile, shape: &NifBlock, n_shape_tris: usize) -> Option<Vec<i32>> {
    let skin = block_at(nif, skin_ref_truthy_or(shape)?)?;
    if !is_subtype(&skin.type_name, "BSDismemberSkinInstance") {
        return None;
    }
    let bp_list = array(skin.get_field("Partitions"));
    if bp_list.is_empty() {
        return None;
    }
    let part_body_parts: Vec<i32> = bp_list
        .iter()
        .map(|bp| if matches!(bp, NifValue::Struct(_)) { field_int(Some(bp), "Body Part", 0) as i32 } else { 0 })
        .collect();

    let mut sp_ref = ref_id(skin.get_field("Skin Partition")).filter(|r| *r >= 0);
    if sp_ref.is_none()
        && let Some(data) = ref_id(skin.get_field("Data")).filter(|r| *r >= 0).and_then(|d| block_at(nif, d))
    {
        sp_ref = ref_id(data.get_field("Skin Partition")).filter(|r| *r >= 0);
    }
    let sp_block = block_at(nif, sp_ref?)?;
    let sp_partitions = {
        let a = array(sp_block.get_field("Partitions"));
        if a.is_empty() { array(sp_block.get_field("Partition")) } else { a }
    };
    if sp_partitions.is_empty() {
        return None;
    }

    let mut partitions = vec![-1i32; n_shape_tris];
    let mut tri_lookup: HashMap<Vec<i64>, usize> = HashMap::new();
    for (i, tri) in array(shape.get_field("Triangles")).iter().enumerate() {
        if let Some(v) = tri_verts(tri) {
            tri_lookup.insert(tri_key(v), i);
        }
    }
    for (part_idx, sp) in sp_partitions.iter().enumerate() {
        let NifValue::Struct(fields) = sp else { continue };
        let body_part = part_body_parts.get(part_idx).copied().unwrap_or(0);
        let vertex_map = array(fields.get("Vertex Map"));
        for tri in array(fields.get("Triangles")) {
            let Some(local) = tri_verts(tri) else { continue };
            let global = local.map(|v| match usize::try_from(v).ok().and_then(|i| vertex_map.get(i)) {
                Some(mapped) => int(mapped).unwrap_or(v),
                None => v,
            });
            if let Some(&ti) = tri_lookup.get(&tri_key(global))
                && ti < n_shape_tris
            {
                partitions[ti] = body_part;
            }
        }
    }
    Some(partitions)
}

/// Extract `SkinData` from a loaded NIF; `source_label` only feeds error messages.
pub fn extract_skin_data_from_nif(nif: &NifFile, source_label: &str) -> Result<SkinData, SkinNifError> {
    let shapes: Vec<&NifBlock> = nif.blocks.iter().filter(|b| is_subtype(&b.type_name, "BSTriShape")).collect();
    if shapes.is_empty() {
        return Err(SkinNifError::Invalid(format!("No BSTriShape blocks found in {source_label}")));
    }
    let world_transforms = build_shape_world_transforms(nif);

    let mut out = SkinData { max_bones_per_vertex: 4, ..SkinData::default() };
    let mut any_vertex_colors = false;
    let mut colors: Vec<[f32; 4]> = Vec::new();
    let mut bone_index: HashMap<String, usize> = HashMap::new();
    let (mut vertex_offset, mut tri_offset) = (0u32, 0usize);
    let mut any_shape = false;

    for shape in shapes {
        let vertex_data = array(shape.get_field("Vertex Data"));
        if vertex_data.is_empty() {
            continue;
        }
        any_shape = true;
        let n_verts = vertex_data.len();
        let mut arrays = read_vertices(vertex_data);

        let has_skin = ref_id(shape.get_field("Skin")).is_some_and(|r| r >= 0);
        if !has_skin
            && let Some(world) = world_transforms.get(&shape.block_id).filter(|w| !is_identity_close(w))
        {
            bake_world(&mut arrays, world);
        }

        let shape_bones = get_skin_bone_names(nif, shape);
        let shape_inv_binds = get_skin_inv_binds(nif, shape);
        let mut local_to_global: HashMap<i32, usize> = HashMap::new();
        for (local_idx, name) in shape_bones.iter().enumerate() {
            if !bone_index.contains_key(name) {
                bone_index.insert(name.clone(), out.bone_names.len());
                out.bone_names.push(name.clone());
                out.inv_bind_transforms.push(shape_inv_binds.get(local_idx).copied().unwrap_or(IDENTITY4));
            }
            local_to_global.insert(local_idx as i32, bone_index[name]);
        }
        for (weights, indices) in arrays.weights.iter().zip(arrays.bone_idx.iter_mut()) {
            for (w, bi) in weights.iter().zip(indices.iter_mut()) {
                if *w > 0.0 {
                    if let Some(g) = local_to_global.get(bi) {
                        *bi = *g as i32;
                    }
                } else if *w <= 0.0 {
                    *bi = 0;
                }
            }
        }

        let tris: Vec<[u32; 3]> = array(shape.get_field("Triangles"))
            .iter()
            .filter_map(tri_verts)
            .map(|v| v.map(|x| (x as u32).wrapping_add(vertex_offset)))
            .collect();
        let mut seg_ids = vec![-1i32; tris.len()];
        let (shape_segments, shape_ssf) = extract_fo4_segments(shape, tri_offset as i64);
        if !shape_segments.is_empty() {
            assign_segment_ids(&mut seg_ids, &shape_segments, out.segments.len());
            out.segments.extend(shape_segments);
            if !shape_ssf.is_empty() {
                out.ssf_file = shape_ssf;
            }
        } else if let Some(parts) = extract_dismember_partitions(nif, shape, tris.len()) {
            seg_ids = parts;
        }

        out.segment_ids.extend(seg_ids);
        out.vertices.extend(arrays.positions);
        out.normals.extend(arrays.normals);
        out.uvs.extend(arrays.uvs);
        out.weights.extend(arrays.weights.iter().map(|w| w.to_vec()));
        out.bone_indices.extend(arrays.bone_idx.iter().map(|b| b.to_vec()));
        colors.extend(arrays.colors);
        any_vertex_colors |= arrays.has_colors;
        tri_offset += tris.len();
        out.triangles.extend(tris);
        vertex_offset += n_verts as u32;
    }
    if !any_shape {
        return Err(SkinNifError::Invalid(format!("No vertex data found in {source_label}")));
    }
    out.vertex_colors = any_vertex_colors.then_some(colors);
    out.bone_parents = extract_bone_parents(nif, &out.bone_names);
    Ok(out)
}

pub fn extract_skin_data_from_nif_path(path: &Path) -> Result<SkinData, SkinNifError> {
    if !source_vfs::exists(&path) {
        return Err(SkinNifError::NotFound(format!("NIF file not found: {}", path.display())));
    }
    let nif = NifFile::load(path).map_err(|e| SkinNifError::Invalid(e.to_string()))?;
    extract_skin_data_from_nif(&nif, &path.display().to_string())
}

/// Load and composite reference body meshes into one `SkinData`. `parts` defaults to every part
/// whose key starts with `"{gender}_"`; parts that are missing or fail to load are skipped.
pub fn load_reference_body(
    extracted_dir: &Path,
    game: &str,
    skeleton_type: &str,
    gender: &str,
    parts: Option<&[&str]>,
) -> Result<SkinData, SkinNifError> {
    let profiles =
        profiles_for(game).ok_or_else(|| SkinNifError::Invalid(format!("No skeleton profiles for game: {game}")))?;
    let profile = profiles
        .iter()
        .find(|p| p.key == skeleton_type)
        .ok_or_else(|| SkinNifError::Invalid(format!("No skeleton profile '{skeleton_type}' for game: {game}")))?;

    let prefix = format!("{}_", gender.to_lowercase());
    let selected: Vec<&str> = profile
        .body_parts
        .iter()
        .filter(|(k, _)| parts.map_or_else(|| k.starts_with(&prefix), |p| p.contains(k)))
        .map(|(_, rel)| *rel)
        .collect();
    if selected.is_empty() {
        let available: Vec<String> = profile.body_parts.iter().map(|(k, _)| format!("'{k}'")).collect();
        return Err(SkinNifError::Invalid(format!(
            "No body parts found for gender='{gender}' in {game}/{skeleton_type}. Available: [{}]",
            available.join(", ")
        )));
    }

    let mut loaded: Vec<SkinData> = Vec::new();
    for rel in selected {
        let path = extracted_dir.join(rel);
        if source_vfs::exists(&path)
            && let Ok(skin) = extract_skin_data_from_nif_path(&path)
        {
            loaded.push(skin);
        }
    }
    match loaded.len() {
        0 => Err(SkinNifError::Invalid("No body parts could be loaded".into())),
        1 => Ok(loaded.remove(0)),
        _ => Ok(merge_skin_data(&loaded)),
    }
}

/// Concatenate parts, remapping triangle and bone indices to a unified bone list. It drops
/// vertex colors and bone parents and does not offset segment ids.
pub fn merge_skin_data(parts: &[SkinData]) -> SkinData {
    let mut out = SkinData { max_bones_per_vertex: 4, ..SkinData::default() };
    let mut bone_index: HashMap<&str, usize> = HashMap::new();
    for part in parts {
        for (local_idx, name) in part.bone_names.iter().enumerate() {
            if !bone_index.contains_key(name.as_str()) {
                bone_index.insert(name, out.bone_names.len());
                out.bone_names.push(name.clone());
                out.inv_bind_transforms.push(part.inv_bind_transforms.get(local_idx).copied().unwrap_or(IDENTITY4));
            }
        }
    }
    let mut vertex_offset = 0u32;
    for part in parts {
        out.vertices.extend_from_slice(&part.vertices);
        out.normals.extend_from_slice(&part.normals);
        out.uvs.extend_from_slice(&part.uvs);
        out.weights.extend(part.weights.iter().cloned());
        out.segment_ids.extend_from_slice(&part.segment_ids);
        out.segments.extend(part.segments.iter().cloned());
        if !part.ssf_file.is_empty() {
            out.ssf_file = part.ssf_file.clone();
        }
        let remap = |bi: i32| match usize::try_from(bi).ok().and_then(|i| part.bone_names.get(i)) {
            Some(name) => bone_index[name.as_str()] as i32,
            None => bi,
        };
        out.bone_indices.extend(part.bone_indices.iter().map(|row| row.iter().map(|b| remap(*b)).collect()));
        out.triangles.extend(part.triangles.iter().map(|t| t.map(|v| v.wrapping_add(vertex_offset))));
        vertex_offset += part.num_vertices() as u32;
    }
    out
}
