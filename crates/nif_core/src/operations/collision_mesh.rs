//! Mesh collision shapes: MOPP trees (Skyrim LE, FO3, FNV) and compressed
//! meshes (Skyrim SE) built from triangle geometry.

use super::access::{array, field, field_num, ref_id, structure, triangle, triangle_value, vec3_lenient, vec3_value, vec4_value};
use super::collision::HAVOK_SCALE;
use super::mopp_compiler::compile_mopp;
use crate::model::{NifFile, NifValue};

pub const RADIUS_SKYRIM: f64 = 0.005;
/// Also FO3/FNV.
pub const RADIUS_OBLIVION: f64 = 0.1;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExtractedMesh {
    pub vertices: Vec<[f32; 3]>,
    pub triangles: Vec<[i32; 3]>,
    pub materials: Vec<i32>,
}

/// bhkMoppBvTreeShape -> bhkPackedNiTriStripsShape -> hkPackedNiTriStripsData;
/// returns the three block ids in that order.
pub fn create_mopp_shape(
    nif: &mut NifFile,
    verts_nif: &[[f32; 3]],
    triangles: &[[i32; 3]],
    radius: f64,
    havok_scale_factor: f64,
) -> Option<(usize, usize, usize)> {
    if triangles.is_empty() {
        return None;
    }
    // numpy multiplies the f32 array by a weak Python float: f32 arithmetic.
    let factor = (1.0 / havok_scale_factor) as f32;
    let scaled: Vec<[f32; 3]> = verts_nif.iter().map(|v| v.map(|c| c * factor)).collect();
    let verts64: Vec<[f64; 3]> = scaled.iter().map(|v| v.map(f64::from)).collect();
    let tris: Vec<[usize; 3]> = triangles.iter().map(|t| t.map(|i| i as usize)).collect();
    if tris.iter().flatten().any(|&i| i >= verts64.len()) {
        return None;
    }
    let (mopp_bytes, origin, mopp_scale) = compile_mopp(&verts64, &tris, radius, None);
    if mopp_bytes.is_empty() {
        return None;
    }

    let tri_data: Vec<NifValue> = triangles
        .iter()
        .map(|t| {
            structure([
                ("Triangle", triangle_value(t.map(i64::from))),
                ("Welding Info", NifValue::UInt(0)),
                ("Normal", vec3_value([0.0, 0.0, 1.0])),
            ])
        })
        .collect();
    let data = nif.add_block_zeroed(
        "hkPackedNiTriStripsData",
        [
            ("Num Triangles", NifValue::UInt(triangles.len() as u64)),
            ("Triangles", NifValue::Array(tri_data)),
            ("Num Vertices", NifValue::UInt(scaled.len() as u64)),
            (
                "Vertices",
                NifValue::Array(scaled.iter().map(|v| vec3_value(v.map(f64::from))).collect()),
            ),
        ],
    );
    let unit_scale = || vec4_value([1.0, 1.0, 1.0, 0.0]);
    let packed = nif.add_block_zeroed(
        "bhkPackedNiTriStripsShape",
        [
            ("Radius", NifValue::Float(radius)),
            ("Scale", unit_scale()),
            ("Radius Copy", NifValue::Float(radius)),
            ("Scale Copy", unit_scale()),
            ("Data", NifValue::Ref(data as i32)),
        ],
    );
    let mopp = nif.add_block_zeroed(
        "bhkMoppBvTreeShape",
        [
            ("Shape", NifValue::Ref(packed as i32)),
            ("Scale", NifValue::Float(1.0)),
            (
                "MOPP Code",
                structure([
                    ("Offset", vec4_value([origin[0], origin[1], origin[2], mopp_scale])),
                    ("Data Size", NifValue::UInt(mopp_bytes.len() as u64)),
                    (
                        "Data",
                        NifValue::Array(mopp_bytes.iter().map(|b| NifValue::UInt(u64::from(*b))).collect()),
                    ),
                ]),
            ),
        ],
    );
    Some((mopp, packed, data))
}

pub fn extract_mopp_geometry(
    nif: &NifFile,
    mopp_block_id: usize,
    havok_scale_factor: f64,
) -> Result<ExtractedMesh, String> {
    let mopp = nif
        .get_block(mopp_block_id)
        .filter(|b| b.type_name == "bhkMoppBvTreeShape")
        .ok_or_else(|| format!("Block {mopp_block_id} is not bhkMoppBvTreeShape"))?;
    let packed = mopp
        .get_field("Shape")
        .and_then(|r| nif.get_block(ref_id(r).max(0) as usize))
        .filter(|_| mopp.get_field("Shape").is_some_and(|r| ref_id(r) >= 0))
        .ok_or("Missing bhkPackedNiTriStripsShape")?;
    let data = packed
        .get_field("Data")
        .filter(|r| ref_id(r) >= 0)
        .and_then(|r| nif.get_block(ref_id(r) as usize))
        .ok_or("Missing hkPackedNiTriStripsData")?;

    // Python scales the f32 array by a double-precision factor, then stores f32.
    let vertices = array(data.get_field("Vertices"))
        .iter()
        .map(|v| {
            let p = vec3_lenient(Some(v));
            p.map(|c| (f64::from(c as f32) * havok_scale_factor) as f32)
        })
        .collect();
    let triangles: Vec<[i32; 3]> = array(data.get_field("Triangles"))
        .iter()
        .map(|t| {
            let t = field(t, "Triangle").and_then(triangle).unwrap_or([0; 3]);
            t.map(|i| i as i32)
        })
        .collect();
    let materials = vec![0; triangles.len()];
    Ok(ExtractedMesh { vertices, triangles, materials })
}

/// bhkCompressedMeshShape + bhkCompressedMeshShapeData using only the
/// uncompressed "big verts/tris" arrays; returns `(shape_id, data_id)`.
pub fn create_compressed_mesh_shape(
    nif: &mut NifFile,
    verts_nif: &[[f32; 3]],
    triangles: &[[i32; 3]],
    havok_scale_factor: f64,
    material: i64,
    radius: f64,
) -> Option<(usize, usize)> {
    if triangles.is_empty() {
        return None;
    }
    let factor = (1.0 / havok_scale_factor) as f32;
    let scaled: Vec<[f32; 3]> = verts_nif.iter().map(|v| v.map(|c| c * factor)).collect();
    let mins = [0, 1, 2].map(|a| scaled.iter().map(|v| v[a]).fold(f32::INFINITY, f32::min));
    let maxs = [0, 1, 2].map(|a| scaled.iter().map(|v| v[a]).fold(f32::NEG_INFINITY, f32::max));
    let aabb_corner = |c: [f32; 3]| vec4_value([f64::from(c[0]), f64::from(c[1]), f64::from(c[2]), 0.0]);
    let big_verts: Vec<NifValue> = scaled
        .iter()
        .map(|v| vec4_value([f64::from(v[0]), f64::from(v[1]), f64::from(v[2]), 0.0]))
        .collect();
    let big_tris: Vec<NifValue> = triangles
        .iter()
        .map(|t| {
            structure([
                ("Triangle", triangle_value(t.map(i64::from))),
                ("Material", NifValue::Int(material)),
                ("Welding Info", NifValue::UInt(0)),
            ])
        })
        .collect();
    let zero = || NifValue::UInt(0);
    let empty = || NifValue::Array(Vec::new());
    let data = nif.add_block_zeroed(
        "bhkCompressedMeshShapeData",
        [
            ("Bits Per Index", NifValue::UInt(17)),
            ("Bits Per W Index", NifValue::UInt(18)),
            ("Mask W Index", NifValue::UInt(0x3FFFF)),
            ("Mask Index", NifValue::UInt(0x1FFFF)),
            ("Error", NifValue::Float(0.001)),
            (
                "AABB",
                structure([("Min", aabb_corner(mins)), ("Max", aabb_corner(maxs))]),
            ),
            ("Num Materials", NifValue::UInt(1)),
            (
                "Chunk Materials",
                NifValue::Array(vec![structure([
                    ("Material", NifValue::Int(material)),
                    (
                        "Filter",
                        structure([
                            ("Layer", NifValue::UInt(1)),
                            ("Flags and Part Number", zero()),
                            ("Group", zero()),
                        ]),
                    ),
                ])]),
            ),
            ("Num Transforms", NifValue::UInt(1)),
            (
                "Chunk Transforms",
                NifValue::Array(vec![structure([
                    ("Translation", vec4_value([0.0; 4])),
                    ("Rotation", vec4_value([0.0, 0.0, 0.0, 1.0])),
                ])]),
            ),
            ("Num Big Verts", NifValue::UInt(big_verts.len() as u64)),
            ("Big Verts", NifValue::Array(big_verts)),
            ("Num Big Tris", NifValue::UInt(big_tris.len() as u64)),
            ("Big Tris", NifValue::Array(big_tris)),
            ("Num Chunks", zero()),
            ("Chunks", empty()),
            ("Num Materials 32", zero()),
            ("Materials 32", empty()),
            ("Num Materials 16", zero()),
            ("Materials 16", empty()),
            ("Num Materials 8", zero()),
            ("Materials 8", empty()),
            ("Num Named Materials", zero()),
            ("Num Convex Piece A", zero()),
        ],
    );
    let unit_scale = || vec4_value([1.0, 1.0, 1.0, 0.0]);
    let shape = nif.add_block_zeroed(
        "bhkCompressedMeshShape",
        [
            ("Radius", NifValue::Float(radius)),
            ("Radius Copy", NifValue::Float(radius)),
            ("Scale", unit_scale()),
            ("Scale Copy", unit_scale()),
            ("Data", NifValue::Ref(data as i32)),
        ],
    );
    Some((shape, data))
}

pub fn extract_compressed_mesh(
    nif: &NifFile,
    data_block_id: usize,
    havok_scale_factor: f64,
) -> Result<ExtractedMesh, String> {
    let data = nif
        .get_block(data_block_id)
        .filter(|b| b.type_name == "bhkCompressedMeshShapeData")
        .ok_or_else(|| format!("Block {data_block_id} is not bhkCompressedMeshShapeData"))?;

    let mut verts: Vec<[f64; 3]> = Vec::new();
    let mut tris: Vec<[i32; 3]> = Vec::new();
    let mut materials: Vec<i32> = Vec::new();

    for v in array(data.get_field("Big Verts")) {
        let p = vec3_lenient(Some(v));
        verts.push(p.map(|c| c * havok_scale_factor));
    }
    for big_tri in array(data.get_field("Big Tris")) {
        let t = field(big_tri, "Triangle").or(Some(big_tri)).and_then(triangle).unwrap_or([0; 3]);
        tris.push(t.map(|i| i as i32));
        materials.push(field_num(big_tri, "Material").unwrap_or(0.0) as i32);
    }

    for chunk in array(data.get_field("Chunks")) {
        let indices: Vec<i64> = array(field(chunk, "Indices")).iter().map(NifValue::as_i64).collect();
        let strips: Vec<i64> = array(field(chunk, "Strip Lengths")).iter().map(NifValue::as_i64).collect();
        let offset = vec3_lenient(field(chunk, "Offset"));
        let material_index = field_num(chunk, "Material Index").unwrap_or(0.0) as i32;
        let base = verts.len() as i64;
        for cv in array(field(chunk, "Vertices")) {
            let c = |name: &str| field_num(cv, name).unwrap_or(0.0);
            verts.push([
                (c("x") / 1000.0 + offset[0]) * havok_scale_factor,
                (c("y") / 1000.0 + offset[1]) * havok_scale_factor,
                (c("z") / 1000.0 + offset[2]) * havok_scale_factor,
            ]);
        }
        let at = |i: usize| indices.get(i).copied().ok_or("compressed mesh index out of range");
        if !strips.is_empty() {
            let mut pos = 0usize;
            for &strip_len in &strips {
                for i in 0..(strip_len - 2).max(0) as usize {
                    let (a, b, c) = (at(pos + i)? + base, at(pos + i + 1)? + base, at(pos + i + 2)? + base);
                    tris.push(if i % 2 == 0 {
                        [a as i32, b as i32, c as i32]
                    } else {
                        [a as i32, c as i32, b as i32]
                    });
                    materials.push(material_index);
                }
                pos += strip_len.max(0) as usize;
            }
        } else {
            let mut i = 0;
            while i + 2 < indices.len() {
                tris.push([
                    (indices[i] + base) as i32,
                    (indices[i + 1] + base) as i32,
                    (indices[i + 2] + base) as i32,
                ]);
                materials.push(material_index);
                i += 3;
            }
        }
    }

    Ok(ExtractedMesh {
        vertices: verts.iter().map(|v| v.map(|c| c as f32)).collect(),
        triangles: tris,
        materials,
    })
}

pub const DEFAULT_HAVOK_SCALE: f64 = HAVOK_SCALE;
