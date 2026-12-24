//! GPU-free geometry extraction for every game's triangle shapes (NiTriShape/NiTriStrips + their data
//! blocks, SSE/FO4/FO76 BSTriShape): shared by the NIF viewport and the 3ds Max importer.

use std::collections::BTreeMap;

use glam::{Mat4, Vec3, Vec4};

use crate::model::{NifBlock, NifFile, NifValue};
use crate::operations::access::{array, field, field_num, num, ref_id, ref_list, rotation_rows, string_field, triangle, vec3_lenient};
use crate::schema::SCHEMA;

#[derive(Debug, Clone)]
pub struct PreparedTextureSlice {
    pub slice_index: i64,
    pub verts: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub tris: Vec<[u32; 3]>,
    pub colors: Option<Vec<[f32; 4]>>,
    pub tangents: Option<Vec<[f32; 3]>>,
    pub bitangents: Option<Vec<[f32; 3]>>,
    pub texture_paths: BTreeMap<String, String>,
    pub uv2: Option<Vec<[f32; 2]>>,
}

#[derive(Debug, Clone)]
pub struct PreparedShape {
    pub block_id: u32,
    pub name: String,
    pub verts: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub tris: Vec<[u32; 3]>,
    pub colors: Option<Vec<[f32; 4]>>,
    pub tangents: Option<Vec<[f32; 3]>>,
    pub bitangents: Option<Vec<[f32; 3]>>,
    pub transform: Mat4,
    pub external_mesh_paths: Vec<String>,
    pub uv2: Option<Vec<[f32; 2]>>,
    pub texture_slices: Option<Vec<PreparedTextureSlice>>,
}

pub fn value_string(value: &NifValue) -> Option<String> {
    match value {
        NifValue::String(s) | NifValue::Char(s) => Some(s.clone()),
        _ => None,
    }
}

/// `nif_transform_to_mat4`: column `j` of the matrix is the `m{j+1}*` row of the stored rotation.
pub fn local_transform(translation: Option<&NifValue>, rotation: Option<&NifValue>, scale: f32) -> Mat4 {
    let rows = rotation_rows(rotation);
    let t = vec3_lenient(translation);
    let col = |j: usize| Vec4::new(rows[j][0] as f32, rows[j][1] as f32, rows[j][2] as f32, 0.0) * scale;
    Mat4::from_cols(col(0), col(1), col(2), Vec4::new(t[0] as f32, t[1] as f32, t[2] as f32, 1.0))
}

pub fn scale_of(value: Option<&NifValue>) -> Option<f32> {
    value.and_then(num).map(|v| v as f32)
}

/// An absent or zero scale reads as one.
fn shape_transform(block: &NifBlock) -> Mat4 {
    let scale = scale_of(block.get_field("Scale")).filter(|s| *s != 0.0).unwrap_or(1.0);
    local_transform(block.get_field("Translation"), block.get_field("Rotation"), scale)
}

pub fn is_type(type_name: &str, base: &str) -> bool {
    SCHEMA.is_subtype_of(type_name, base)
}

pub fn is_tri_based(type_name: &str) -> bool {
    is_type(type_name, "BSTriShape") || is_type(type_name, "NiTriShape") || is_type(type_name, "NiTriStrips")
}

pub fn uses_legacy_shape_data(block: &NifBlock) -> bool {
    if block.get_field("Data").map(ref_id).unwrap_or(-1) >= 0 {
        return true;
    }
    if is_type(&block.type_name, "BSTriShape") {
        return false;
    }
    is_type(&block.type_name, "NiTriShape") || is_type(&block.type_name, "NiTriStrips")
}

pub fn block_at(nif: &NifFile, id: i32) -> Option<&NifBlock> {
    nif.get_block(usize::try_from(id).ok()?)
}

pub fn f3(v: &NifValue) -> [f32; 3] {
    let v = vec3_lenient(Some(v));
    [v[0] as f32, v[1] as f32, v[2] as f32]
}

fn f2(v: &NifValue, a: &str, b: &str) -> [f32; 2] {
    [field_num(v, a).unwrap_or(0.0) as f32, field_num(v, b).unwrap_or(0.0) as f32]
}

pub fn shape_name(block: &NifBlock, prefix: &str) -> String {
    let name = string_field(block, "Name");
    if name.is_empty() { format!("{prefix}_{}", block.block_id) } else { name }
}

pub fn compute_normals(verts: &[[f32; 3]], tris: &[[u32; 3]]) -> Vec<[f32; 3]> {
    if tris.is_empty() {
        return vec![[0.0, 0.0, 1.0]; verts.len()];
    }
    let mut normals = vec![Vec3::ZERO; verts.len()];
    for t in tris {
        let [v0, v1, v2] = t.map(|i| Vec3::from(verts[i as usize]));
        let face = (v1 - v0).cross(v2 - v0);
        for i in t {
            normals[*i as usize] += face;
        }
    }
    normals
        .into_iter()
        .map(|n| {
            let len = n.length();
            (n / if len < 1e-8 { 1.0 } else { len }).to_array()
        })
        .collect()
}

pub fn triangles_from_strips(strip_lengths: &[i64], points: &[NifValue]) -> Vec<[u32; 3]> {
    let grouped = matches!(points.first(), Some(NifValue::Array(_)));
    let mut tris = Vec::new();
    let mut offset = 0usize;
    for (si, &len) in strip_lengths.iter().enumerate() {
        let len = len.max(0) as usize;
        let strip: Vec<u32> = if grouped {
            match points.get(si) {
                Some(NifValue::Array(raw)) => raw.iter().take(len).map(|v| v.as_i64() as u32).collect(),
                _ => Vec::new(),
            }
        } else {
            let end = (offset + len).min(points.len());
            let s = points[offset.min(end)..end].iter().map(|v| v.as_i64() as u32).collect();
            offset += len;
            s
        };
        for i in 0..strip.len().saturating_sub(2) {
            let (a, b, c) = (strip[i], strip[i + 1], strip[i + 2]);
            if a == b || b == c || a == c {
                continue;
            }
            tris.push(if i % 2 == 1 { [b, a, c] } else { [a, b, c] });
        }
    }
    tris
}

pub fn transform_positions(positions: &[[f32; 3]], m: Mat4) -> Vec<[f32; 3]> {
    positions.iter().map(|p| m.transform_point3(Vec3::from(*p)).to_array()).collect()
}

pub fn transform_directions(dirs: &[[f32; 3]], m: Mat4) -> Vec<[f32; 3]> {
    dirs.iter()
        .map(|d| {
            let r = m.transform_vector3(Vec3::from(*d));
            let len = r.length();
            if len > 1e-8 { (r / len).to_array() } else { r.to_array() }
        })
        .collect()
}

fn legacy_skin_correction(nif: &NifFile, block: &NifBlock) -> Option<Mat4> {
    let mut skin_id = block.get_field("Skin Instance").map(ref_id).unwrap_or(-1);
    if skin_id < 0 {
        skin_id = block.get_field("Skin").map(ref_id).unwrap_or(-1);
    }
    let skin = block_at(nif, skin_id)?;
    let data = block_at(nif, skin.get_field("Data").map(ref_id)?)?;
    let st = match data.get_field("Skin Transform") {
        Some(v @ NifValue::Struct(_)) => v,
        _ => return None,
    };
    let shape_scale = scale_of(block.get_field("Scale")).unwrap_or(1.0);
    let shape_local = local_transform(block.get_field("Translation"), block.get_field("Rotation"), shape_scale);
    let skin_scale = field_num(st, "Scale").map(|s| s as f32).filter(|s| *s != 0.0).unwrap_or(1.0);
    let skin_space = local_transform(field(st, "Translation"), field(st, "Rotation"), skin_scale);
    let pair = (shape_local * skin_space).to_cols_array();
    let identity = Mat4::IDENTITY.to_cols_array();
    if pair.iter().zip(&identity).all(|(a, b)| (a - b).abs() <= 1e-4 + 1e-4 * b.abs()) {
        return None;
    }
    Some(shape_local.inverse() * skin_space)
}

fn color4(v: &NifValue) -> [f32; 4] {
    match v {
        NifValue::Color4(c) | NifValue::Vec4(c) => *c,
        NifValue::Color3(c) | NifValue::Vec3(c) => [c[0], c[1], c[2], 1.0],
        _ => {
            let c = |n: &str| field_num(v, n).unwrap_or(1.0) as f32;
            [c("r"), c("g"), c("b"), c("a")]
        }
    }
}

pub fn truthy(value: Option<&NifValue>) -> bool {
    match value {
        None | Some(NifValue::Null) => false,
        Some(NifValue::Bool(b)) => *b,
        Some(NifValue::Int(i)) => *i != 0,
        Some(NifValue::UInt(u)) => *u != 0,
        Some(NifValue::Float(f)) => *f != 0.0,
        Some(NifValue::Array(a)) => !a.is_empty(),
        Some(NifValue::Struct(s)) => !s.is_empty(),
        Some(NifValue::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

pub fn bare_shape(block: &NifBlock, name: String) -> PreparedShape {
    PreparedShape {
        block_id: block.block_id as u32,
        name,
        verts: Vec::new(),
        normals: Vec::new(),
        uvs: Vec::new(),
        tris: Vec::new(),
        colors: None,
        tangents: None,
        bitangents: None,
        transform: shape_transform(block),
        external_mesh_paths: Vec::new(),
        uv2: None,
        texture_slices: None,
    }
}

pub fn triangle_list(items: &[NifValue]) -> Vec<[u32; 3]> {
    items
        .iter()
        .map(|t| {
            let t = triangle(t).unwrap_or([0; 3]);
            [t[0] as u32, t[1] as u32, t[2] as u32]
        })
        .collect()
}

pub fn extract_legacy_shape(nif: &NifFile, block: &NifBlock) -> Option<PreparedShape> {
    extract_legacy_shape_with(nif, block, true)
}

/// `bake_skin_transform` moves skinned vertices by the NiSkinData overall transform (the renderer's rest
/// pose); without it the vertices stay as stored, in the space the bone transforms expect.
pub fn extract_legacy_shape_with(nif: &NifFile, block: &NifBlock, bake_skin_transform: bool) -> Option<PreparedShape> {
    let data = block_at(nif, block.get_field("Data").map(ref_id)?)?;
    let vertices = array(data.get_field("Vertices"));
    if vertices.is_empty() {
        return None;
    }
    let mut verts: Vec<[f32; 3]> = vertices.iter().map(f3).collect();
    let normal_list = array(data.get_field("Normals"));
    let has_normals = truthy(data.get_field("Has Normals")) && !normal_list.is_empty();
    let mut normals: Vec<[f32; 3]> = if has_normals {
        normal_list
            .iter()
            .map(|n| {
                let c = |k: &str, d: f64| field_num(n, k).unwrap_or(d) as f32;
                [c("x", 0.0), c("y", 0.0), c("z", 1.0)]
            })
            .collect()
    } else {
        vec![[0.0; 3]; verts.len()]
    };
    let uvs: Vec<[f32; 2]> = match array(data.get_field("UV Sets")).first() {
        Some(NifValue::Array(set)) if !set.is_empty() => set.iter().map(|uv| f2(uv, "u", "v")).collect(),
        _ => vec![[0.0; 2]; verts.len()],
    };
    let color_list = array(data.get_field("Vertex Colors"));
    let colors: Vec<[f32; 4]> = if truthy(data.get_field("Has Vertex Colors")) && !color_list.is_empty() {
        let mut c: Vec<[f32; 4]> = color_list.iter().map(color4).collect();
        if c.iter().flatten().any(|v| *v > 1.0) {
            c.iter_mut().flatten().for_each(|v| *v /= 255.0);
        }
        c
    } else {
        vec![[1.0; 4]; verts.len()]
    };
    let (tl, bl) = (array(data.get_field("Tangents")), array(data.get_field("Bitangents")));
    let (tangents, bitangents) = if !tl.is_empty() && !bl.is_empty() {
        (Some(tl.iter().map(f3).collect()), Some(bl.iter().map(f3).collect()))
    } else {
        (None, None)
    };
    let tris = if is_type(&block.type_name, "NiTriStrips") {
        let lengths: Vec<i64> = array(data.get_field("Strip Lengths")).iter().map(NifValue::as_i64).collect();
        triangles_from_strips(&lengths, array(data.get_field("Points")))
    } else {
        triangle_list(array(data.get_field("Triangles")))
    };
    if tris.is_empty() {
        return None;
    }
    if let Some(correction) = legacy_skin_correction(nif, block).filter(|_| bake_skin_transform) {
        verts = transform_positions(&verts, correction);
        if has_normals {
            normals = transform_directions(&normals, correction);
        }
    }
    if !has_normals {
        normals = compute_normals(&verts, &tris);
    }
    Some(PreparedShape {
        verts,
        normals,
        uvs,
        tris,
        colors: Some(colors),
        tangents,
        bitangents,
        ..bare_shape(block, shape_name(block, "Shape"))
    })
}

/// Skyrim SE skinned shapes keep their vertices and triangles in the NiSkinPartition (Data Size 0 on the shape):
/// the partition's full vertex buffer plus each partition's `Triangles Copy`, which index that buffer.
fn skin_partition_geometry<'a>(nif: &'a NifFile, block: &NifBlock) -> Option<(&'a [NifValue], Vec<[u32; 3]>, Option<Mat4>)> {
    let skin = block_at(nif, block.get_field("Skin").map(ref_id)?)?;
    let partition = block_at(nif, skin.get_field("Skin Partition").map(ref_id)?)?;
    let vertex_data = array(partition.get_field("Vertex Data"));
    let tris: Vec<[u32; 3]> =
        array(partition.get_field("Partitions")).iter().flat_map(|p| triangle_list(array(field(p, "Triangles Copy")))).collect();
    (!vertex_data.is_empty() && !tris.is_empty()).then(|| (vertex_data, tris, legacy_skin_correction(nif, block)))
}

pub fn extract_modern_shape(nif: &NifFile, block: &NifBlock) -> Option<PreparedShape> {
    extract_modern_shape_with(nif, block, true)
}

pub fn extract_modern_shape_with(nif: &NifFile, block: &NifBlock, bake_skin_transform: bool) -> Option<PreparedShape> {
    let own_data = array(block.get_field("Vertex Data"));
    let own_tris = array(block.get_field("Triangles"));
    let (vertex_data, tris, skin_correction) = if own_data.is_empty() || own_tris.is_empty() {
        skin_partition_geometry(nif, block)?
    } else {
        (own_data, triangle_list(own_tris), None)
    };
    // BSDynamicTriShape: positions live in `Vertices` (w = bitangent X), not in the vertex data.
    let dynamic = array(block.get_field("Vertices"));
    let n = vertex_data.len();
    let mut verts = vec![[0.0f32; 3]; n];
    let mut normals = vec![[0.0f32; 3]; n];
    let mut uvs = vec![[0.0f32; 2]; n];
    let mut colors = vec![[1.0f32; 4]; n];
    let mut tangents = vec![[0.0f32; 3]; n];
    let mut bitangents = vec![[0.0f32; 3]; n];
    let (mut has_normals, mut has_tangents) = (false, false);
    for (i, vd) in vertex_data.iter().enumerate() {
        if let Some(v) = dynamic.get(i).or_else(|| field(vd, "Vertex")) {
            verts[i] = f3(v);
        }
        if let Some(nv) = field(vd, "Normal").filter(|v| truthy(Some(v))) {
            normals[i] = f3(nv);
            has_normals = true;
        }
        if let Some(uv) = field(vd, "UV").filter(|v| truthy(Some(v))) {
            uvs[i] = f2(uv, "u", "v");
        }
        if let Some(vc) = field(vd, "Vertex Colors").filter(|v| truthy(Some(v))) {
            let [r, g, b, a] = match vc {
                NifValue::Struct(_) => {
                    let c = |k: &str| field_num(vc, k).unwrap_or(255.0) as f32;
                    [c("r"), c("g"), c("b"), c("a")]
                }
                other => color4(other),
            };
            let scale = if r.max(g).max(b).max(a) > 1.0 { 1.0 / 255.0 } else { 1.0 };
            colors[i] = [r * scale, g * scale, b * scale, a * scale];
        }
        if let Some(t @ NifValue::Struct(_)) = field(vd, "Tangent") {
            tangents[i] = f3(t);
            bitangents[i] = match field(vd, "Bitangent") {
                Some(bt @ NifValue::Struct(_)) => f3(bt),
                _ => {
                    let c = |k: &str| field_num(vd, k).unwrap_or(0.0) as f32;
                    let w = dynamic.get(i).and_then(|v| match v {
                        NifValue::Vec4(p) => Some(p[3]),
                        other => field_num(other, "w").map(|w| w as f32),
                    });
                    let x = w.unwrap_or_else(|| c("Bitangent X"));
                    [x, c("Bitangent Y"), c("Bitangent Z")]
                }
            };
            has_tangents = true;
        }
    }
    if let Some(correction) = skin_correction.filter(|_| bake_skin_transform) {
        verts = transform_positions(&verts, correction);
        normals = transform_directions(&normals, correction);
        if has_tangents {
            tangents = transform_directions(&tangents, correction);
            bitangents = transform_directions(&bitangents, correction);
        }
    }
    if !has_normals {
        normals = compute_normals(&verts, &tris);
    }
    let mut shape = PreparedShape {
        verts,
        normals,
        uvs,
        tris,
        colors: Some(colors),
        tangents: has_tangents.then_some(tangents),
        bitangents: has_tangents.then_some(bitangents),
        ..bare_shape(block, shape_name(block, "Shape"))
    };
    shape.texture_slices = split_fo76_texture_array_shape(nif, block, &shape);
    Some(shape)
}

/// The direct reference, else a matching `Properties[]` entry.
fn shape_property_block<'a>(nif: &'a NifFile, shape: &NifBlock, field_name: &str, property_type: &str) -> Option<&'a NifBlock> {
    if let Some(prop) = shape.get_field(field_name).and_then(|v| block_at(nif, ref_id(v))) {
        return Some(prop);
    }
    ref_list(shape.get_field("Properties"))
        .into_iter()
        .filter_map(|id| block_at(nif, id))
        .find(|p| p.type_name == property_type || is_type(&p.type_name, property_type))
}

/// FO76 `Shader Property Data` texture arrays: one list of paths per texture slot.
fn fo76_texture_arrays(shader_prop: &NifBlock) -> Vec<Vec<String>> {
    let Some(data @ NifValue::Struct(_)) = shader_prop.get_field("Shader Property Data") else {
        return Vec::new();
    };
    if !truthy(field(data, "Has Texture Arrays")) {
        return Vec::new();
    }
    array(field(data, "Texture Arrays"))
        .iter()
        .map(|entry| array(field(entry, "Texture Array")).iter().map(|v| value_string(v).unwrap_or_default()).collect())
        .collect()
}

fn fo76_texture_array_paths(arrays: &[Vec<String>], slice_index: i64) -> BTreeMap<String, String> {
    const SLOTS: [(usize, &str); 4] = [(0, "diffuse"), (1, "normal"), (9, "reflectivity"), (10, "lighting")];
    SLOTS
        .iter()
        .filter_map(|(slot, semantic)| {
            let path = arrays.get(*slot)?.get(usize::try_from(slice_index).ok()?)?;
            (!path.is_empty()).then(|| (semantic.to_string(), path.clone()))
        })
        .collect()
}

fn split_fo76_texture_array_shape(nif: &NifFile, block: &NifBlock, shape: &PreparedShape) -> Option<Vec<PreparedTextureSlice>> {
    let encoded = shape.bitangents.as_ref()?;
    if shape.tris.is_empty() {
        return None;
    }
    let shader_prop = shape_property_block(nif, block, "Shader Property", "BSShaderProperty")?;
    let arrays = fo76_texture_arrays(shader_prop);
    if arrays.is_empty() {
        return None;
    }
    let triangle_slices: Vec<i64> = shape
        .tris
        .iter()
        .map(|t| {
            let mean = t.iter().map(|&i| encoded[i as usize][0]).sum::<f32>() / 3.0;
            mean.round_ties_even() as i64
        })
        .collect();
    let reconstructed: Option<Vec<[f32; 3]>> = shape.tangents.as_ref().map(|tangents| {
        shape
            .normals
            .iter()
            .zip(tangents)
            .zip(encoded)
            .map(|((n, t), enc)| {
                let mut b = Vec3::from(*n).cross(Vec3::from(*t));
                if b.y * enc[1] + b.z * enc[2] < 0.0 {
                    b = -b;
                }
                let len = b.length();
                (if len > 1e-8 { b / len } else { b }).to_array()
            })
            .collect()
    });
    let mut unique = triangle_slices.clone();
    unique.sort_unstable();
    unique.dedup();
    let mut parts = Vec::new();
    for slice_index in unique {
        let texture_paths = fo76_texture_array_paths(&arrays, slice_index);
        if !texture_paths.contains_key("diffuse") {
            continue;
        }
        let slice_tris: Vec<[u32; 3]> =
            shape.tris.iter().zip(&triangle_slices).filter(|(_, s)| **s == slice_index).map(|(t, _)| *t).collect();
        let mut vertex_ids: Vec<u32> = slice_tris.iter().flatten().copied().collect();
        vertex_ids.sort_unstable();
        vertex_ids.dedup();
        let remap = |i: u32| vertex_ids.binary_search(&i).unwrap_or_default() as u32;
        let pick3 = |src: &Vec<[f32; 3]>| vertex_ids.iter().map(|&i| src[i as usize]).collect::<Vec<_>>();
        parts.push(PreparedTextureSlice {
            slice_index,
            verts: pick3(&shape.verts),
            normals: pick3(&shape.normals),
            uvs: vertex_ids.iter().map(|&i| shape.uvs[i as usize]).collect(),
            tris: slice_tris.iter().map(|t| t.map(remap)).collect(),
            colors: shape.colors.as_ref().map(|c| vertex_ids.iter().map(|&i| c[i as usize]).collect()),
            tangents: shape.tangents.as_ref().map(pick3),
            bitangents: reconstructed.as_ref().map(pick3),
            texture_paths,
            uv2: shape.uv2.as_ref().map(|u| vertex_ids.iter().map(|&i| u[i as usize]).collect()),
        });
    }
    (!parts.is_empty()).then_some(parts)
}
