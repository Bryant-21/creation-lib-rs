//! Mesh importers: geometry from common file formats into `SkinData`. FBX goes through `fbx_native` (pure Rust), not the
//! Autodesk SDK.

use std::collections::HashMap;
use std::path::Path;

use super::reference_body::SkinNifError;
use super::skin_data::SkinData;

pub struct ObjGeometry {
    pub vertices: Vec<[f64; 3]>,
    pub normals: Vec<[f64; 3]>,
    pub uvs: Vec<[f64; 2]>,
    pub triangles: Vec<[u32; 3]>,
}

fn resolve_obj_index(value: &str, count: usize) -> i64 {
    match value.trim().parse::<i64>() {
        Ok(i) if i > 0 => i - 1,
        Ok(i) if i < 0 => count as i64 + i,
        _ => -1,
    }
}

fn parse_face_vertex(part: &str, counts: [usize; 3]) -> (i64, i64, i64) {
    let mut it = part.split('/');
    let vi = resolve_obj_index(it.next().unwrap_or(""), counts[0]);
    let mut next = |count| it.next().filter(|s| !s.is_empty()).map_or(-1, |s| resolve_obj_index(s, count));
    let vti = next(counts[1]);
    let vni = next(counts[2]);
    (vi, vti, vni)
}

/// Parse `v`, `vn`, `vt`, `f` (fans of triangles and quads). `flip_v` flips the V coordinate.
pub fn load_obj_geometry(path: &Path, flip_v: bool) -> Result<ObjGeometry, SkinNifError> {
    if !source_vfs::exists(&path) {
        return Err(SkinNifError::NotFound(format!("OBJ file not found: {}", path.display())));
    }
    let bytes = source_vfs::read(path).map_err(|e| SkinNifError::Invalid(e.to_string()))?;
    let text = String::from_utf8_lossy(&bytes);

    let (mut raw_v, mut raw_n): (Vec<[f64; 3]>, Vec<[f64; 3]>) = Default::default();
    let mut raw_t: Vec<[f64; 2]> = Vec::new();
    let mut faces: Vec<Vec<(i64, i64, i64)>> = Vec::new();
    let num = |s: &str| s.parse::<f64>().map_err(|e| SkinNifError::Invalid(format!("could not convert string to float: {s:?} ({e})")));
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts[0] {
            "v" if parts.len() >= 4 => raw_v.push([num(parts[1])?, num(parts[2])?, num(parts[3])?]),
            "vn" if parts.len() >= 4 => raw_n.push([num(parts[1])?, num(parts[2])?, num(parts[3])?]),
            "vt" if parts.len() >= 3 => raw_t.push([num(parts[1])?, num(parts[2])?]),
            "f" if parts.len() >= 4 => {
                let counts = [raw_v.len(), raw_t.len(), raw_n.len()];
                faces.push(parts[1..].iter().map(|p| parse_face_vertex(p, counts)).collect());
            }
            _ => {}
        }
    }
    if raw_v.is_empty() {
        return Err(SkinNifError::Invalid(format!("No vertices found in OBJ file: {}", path.display())));
    }

    let mut unique: HashMap<(i64, i64, i64), u32> = HashMap::new();
    let mut out = ObjGeometry { vertices: Vec::new(), normals: Vec::new(), uvs: Vec::new(), triangles: Vec::new() };
    let mut vertex = |key: (i64, i64, i64)| -> u32 {
        *unique.entry(key).or_insert_with(|| {
            let (vi, vti, vni) = key;
            let pick = |i: i64, len: usize| usize::try_from(i).ok().filter(|i| *i < len);
            out.vertices.push(pick(vi, raw_v.len()).map_or([0.0; 3], |i| raw_v[i]));
            out.normals.push(pick(vni, raw_n.len()).map_or([0.0; 3], |i| raw_n[i]));
            out.uvs.push(pick(vti, raw_t.len()).map_or([0.0; 2], |i| {
                let [u, v] = raw_t[i];
                [u, if flip_v { 1.0 - v } else { v }]
            }));
            (out.vertices.len() - 1) as u32
        })
    };
    let mut triangles = Vec::new();
    for face in faces.iter().filter(|f| f.len() >= 3) {
        let i0 = vertex(face[0]);
        for k in 1..face.len() - 1 {
            let (i1, i2) = (vertex(face[k]), vertex(face[k + 1]));
            triangles.push([i0, i1, i2]);
        }
    }
    if triangles.is_empty() {
        return Err(SkinNifError::Invalid(format!("No triangles found in OBJ file: {}", path.display())));
    }
    out.triangles = triangles;
    Ok(out)
}

/// Import an OBJ file as geometry-only `SkinData` (four zeroed weight slots per vertex).
pub fn import_obj(path: &Path) -> Result<SkinData, SkinNifError> {
    let g = load_obj_geometry(path, false)?;
    let narrow3 = |v: &[f64; 3]| [v[0] as f32, v[1] as f32, v[2] as f32];
    let mut sd = SkinData::from_geometry(g.vertices.iter().map(narrow3).collect(), g.triangles, 4);
    sd.normals = g.normals.iter().map(narrow3).collect();
    sd.uvs = g.uvs.iter().map(|v| [v[0] as f32, v[1] as f32]).collect();
    Ok(sd)
}

/// Import an FBX file as `SkinData`: all meshes merged, transforms baked,
/// bone names unified across meshes, four weight slots per vertex.
pub fn import_fbx(path: &Path) -> Result<SkinData, SkinNifError> {
    let meshes = fbx_native::extract_fbx_meshes(path, true).map_err(|e| match e {
        fbx_native::FbxError::NotFound(p) => SkinNifError::NotFound(format!("FBX file not found: {p}")),
        other => SkinNifError::Invalid(other.to_string()),
    })?;
    if meshes.is_empty() {
        return Err(SkinNifError::Invalid(format!("No meshes found in FBX file: {}", path.display())));
    }
    let mut sd = SkinData::empty(4);
    let mut bone_map: HashMap<String, usize> = HashMap::new();
    let mut parent_names: HashMap<String, Option<String>> = HashMap::new();
    for mesh in &meshes {
        let offset = sd.vertices.len() as u32;
        sd.triangles.extend(mesh.triangles.iter().map(|t| t.map(|i| i + offset)));
        sd.vertices.extend_from_slice(&mesh.vertices);
        sd.normals.extend_from_slice(&mesh.normals);
        sd.uvs.extend_from_slice(&mesh.uvs);
        let global: Vec<i32> = mesh
            .bone_names
            .iter()
            .enumerate()
            .map(|(local, name)| {
                let next = sd.bone_names.len();
                let g = *bone_map.entry(name.clone()).or_insert_with(|| {
                    sd.bone_names.push(name.clone());
                    next
                });
                let parent = usize::try_from(mesh.bone_parents.get(local).copied().unwrap_or(-1)).ok().and_then(|p| mesh.bone_names.get(p));
                match parent {
                    Some(p) => {
                        parent_names.insert(name.clone(), Some(p.clone()));
                    }
                    None => {
                        parent_names.entry(name.clone()).or_insert(None);
                    }
                }
                g as i32
            })
            .collect();
        for (w, b) in mesh.weights.iter().zip(&mesh.bone_indices) {
            sd.weights.push(w.to_vec());
            sd.bone_indices.push(
                (0..4)
                    .map(|slot| if w[slot] > 0.0 { global.get(b[slot] as usize).copied().unwrap_or(0) } else { 0 })
                    .collect(),
            );
        }
    }
    sd.bone_parents = sd
        .bone_names
        .iter()
        .map(|n| parent_names.get(n).and_then(|p| p.as_ref()).and_then(|p| bone_map.get(p)).map_or(-1, |i| *i as i32))
        .collect();
    sd.segment_ids = vec![-1; sd.triangles.len()];
    Ok(sd)
}
