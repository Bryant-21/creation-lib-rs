//! Starfield `.mesh` binary reader for the external geometry of `BSGeometry` blocks.
//!
//! Layout ported 1:1 from `creation_lib.renderer.sf_mesh_loader.parse_sf_mesh`.

use byteorder::{LittleEndian, ReadBytesExt};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use crate::skin::bone_remap::VertexInfluences;

#[derive(Debug)]
pub struct SfMeshData {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub uv2: Option<Vec<[f32; 2]>>,
    pub triangles: Vec<[u32; 3]>,
    pub vertex_colors: Option<Vec<[u8; 4]>>,
    pub bone_influences: Option<Vec<VertexInfluences>>,
}

pub fn read_sf_mesh(path: &Path) -> Result<SfMeshData, String> {
    let data = source_vfs::read(path)
        .map_err(|e| format!("sf mesh: failed to read {}: {e}", path.display()))?;
    parse_sf_mesh(&data)
}

pub fn resolve_geometry_path(geometries_root: &Path, mesh_id: &str) -> PathBuf {
    let normalized = mesh_id.replace('\\', "/");
    let trimmed = normalized
        .strip_suffix(".mesh")
        .or_else(|| normalized.strip_suffix(".MESH"))
        .unwrap_or(normalized.as_str());
    // FaceGen NIFs name their per-NPC meshes `Geometries\<hash>\<hash>`, relative to Data.
    let trimmed = match trimmed.split_once('/') {
        Some((first, rest)) if first.eq_ignore_ascii_case("geometries") => rest,
        _ => trimmed,
    };
    let mut path = geometries_root.to_path_buf();
    for part in trimmed.split('/').filter(|s| !s.is_empty()) {
        path.push(part);
    }
    path.set_extension("mesh");
    path
}

pub(crate) fn parse_sf_mesh(data: &[u8]) -> Result<SfMeshData, String> {
    let mut cur = Cursor::new(data);

    let version = read_u32(&mut cur, "version")?;
    if version > 2 {
        return Err(format!("sf mesh: unsupported version {version}"));
    }

    let indices_size = read_u32(&mut cur, "index count")? as usize;
    let num_tris = indices_size / 3;
    if num_tris == 0 {
        return Err("sf mesh: zero triangles".to_string());
    }
    let mut raw_indices = vec![0u16; indices_size];
    cur.read_u16_into::<LittleEndian>(&mut raw_indices)
        .map_err(|e| format!("sf mesh: truncated triangle indices: {e}"))?;
    // Starfield and FO4 both use CCW-front winding, so indices carry over unchanged (as in the FO4->SF writer).
    let triangles: Vec<[u32; 3]> = raw_indices
        .chunks_exact(3)
        .map(|c| [c[0] as u32, c[1] as u32, c[2] as u32])
        .collect();

    let scale = cur
        .read_f32::<LittleEndian>()
        .map_err(|e| format!("sf mesh: truncated at scale: {e}"))?;
    let weights_per_vert = read_u32(&mut cur, "weights_per_vert")? as usize;
    let num_positions = read_u32(&mut cur, "position count")? as usize;
    if !scale.is_finite() || scale <= 0.0 || num_positions == 0 {
        return Err("sf mesh: invalid scale or zero positions".to_string());
    }

    let mut raw_positions = vec![0i16; num_positions * 3];
    cur.read_i16_into::<LittleEndian>(&mut raw_positions)
        .map_err(|e| format!("sf mesh: truncated positions: {e}"))?;
    let positions: Vec<[f32; 3]> = raw_positions
        .chunks_exact(3)
        .map(|c| {
            [
                c[0] as f32 / 32767.0 * scale,
                c[1] as f32 / 32767.0 * scale,
                c[2] as f32 / 32767.0 * scale,
            ]
        })
        .collect();
    if triangles
        .iter()
        .flatten()
        .any(|&index| index as usize >= num_positions)
    {
        return Err("sf mesh: triangle index exceeds position count".to_string());
    }

    let uvs = read_uv_channel(&mut cur, num_positions)?;
    let uv2_count_end = cur.position() + 4;
    let uv2 = read_uv_channel(&mut cur, num_positions)?;
    let uv2 = (cur.position() > uv2_count_end).then_some(uv2);

    let vertex_colors = read_bgra_colors(&mut cur)?.map(|raw| {
        raw.into_iter().map(|[b, g, r, a]| [r, g, b, a]).collect()
    });

    let num_normals = read_u32(&mut cur, "normal count")? as usize;
    let normals = if num_normals > 0 {
        let mut raw = vec![0u32; num_normals];
        cur.read_u32_into::<LittleEndian>(&mut raw)
            .map_err(|e| format!("sf mesh: truncated normals: {e}"))?;
        raw.iter().map(|&p| decode_udec_normal(p)).collect()
    } else {
        compute_normals(&positions, &triangles)
    };

    let num_tangents = read_u32(&mut cur, "tangent count")? as usize;
    let tangent_bytes = num_tangents
        .checked_mul(4)
        .filter(|&size| size <= data.len().saturating_sub(cur.position() as usize))
        .ok_or_else(|| "sf mesh: truncated tangents".to_string())?;
    cur.set_position(cur.position() + tangent_bytes as u64);

    let num_weights = read_u32(&mut cur, "weight count")? as usize;
    if num_positions.checked_mul(weights_per_vert) != Some(num_weights) {
        return Err("sf mesh: weight count does not match vertex count and stride".to_string());
    }
    let bone_influences = if weights_per_vert > 0 {
        if num_weights
            .checked_mul(4)
            .is_none_or(|size| size > data.len().saturating_sub(cur.position() as usize))
        {
            return Err("sf mesh: truncated bone weights".to_string());
        }
        let mut vertices = Vec::with_capacity(num_positions);
        for _ in 0..num_positions {
            let mut slots = Vec::with_capacity(weights_per_vert);
            for _ in 0..weights_per_vert {
                let bone = cur.read_u16::<LittleEndian>().unwrap() as usize;
                let weight = cur.read_u16::<LittleEndian>().unwrap();
                if weight != 0 {
                    slots.push((bone, weight as f32 / 65535.0));
                }
            }
            vertices.push(VertexInfluences { slots });
        }
        Some(vertices)
    } else {
        None
    };

    Ok(SfMeshData {
        positions,
        normals,
        uvs,
        uv2,
        triangles,
        vertex_colors,
        bone_influences,
    })
}


/// Render-side decode of a `.mesh` (`/511` UDec normals, UV2, tangents, bitangents).
/// `SfMeshData` is the conversion-side decode and differs.
#[derive(Debug)]
pub struct SfRenderMesh {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub uv2: Vec<[f32; 2]>,
    /// False when the file stores no UV2 channel (`uv2` is then zero-filled).
    pub has_uv2: bool,
    /// Raw BGRA bytes as stored.
    pub vertex_colors: Option<Vec<[u8; 4]>>,
    pub triangles: Vec<[u32; 3]>,
    pub tangents: Option<Vec<[f32; 3]>>,
    pub bitangents: Option<Vec<[f32; 3]>>,
}

pub fn read_sf_render_mesh(path: &Path) -> Result<SfRenderMesh, String> {
    let data = source_vfs::read(path)
        .map_err(|e| format!("sf mesh: failed to read {}: {e}", path.display()))?;
    parse_sf_render_mesh(&data)
}

pub fn parse_sf_render_mesh(data: &[u8]) -> Result<SfRenderMesh, String> {
    let mut cur = Cursor::new(data);
    if read_u32(&mut cur, "version")? > 2 {
        return Err("sf mesh: unsupported version".to_string());
    }
    let indices_size = read_u32(&mut cur, "index count")? as usize;
    if indices_size / 3 == 0 {
        return Err("sf mesh: zero triangles".to_string());
    }
    let mut raw_indices = vec![0u16; indices_size];
    cur.read_u16_into::<LittleEndian>(&mut raw_indices)
        .map_err(|e| format!("sf mesh: truncated triangle indices: {e}"))?;
    let triangles: Vec<[u32; 3]> = raw_indices
        .chunks_exact(3)
        .map(|c| [c[0] as u32, c[1] as u32, c[2] as u32])
        .collect();
    let scale = cur
        .read_f32::<LittleEndian>()
        .map_err(|e| format!("sf mesh: truncated at scale: {e}"))?;
    let _weights_per_vert = read_u32(&mut cur, "weights_per_vert")?;
    let num_positions = read_u32(&mut cur, "position count")? as usize;
    if scale.is_nan() || scale <= 0.0 || num_positions == 0 {
        return Err("sf mesh: invalid scale or zero positions".to_string());
    }
    let mut raw_positions = vec![0i16; num_positions * 3];
    cur.read_i16_into::<LittleEndian>(&mut raw_positions)
        .map_err(|e| format!("sf mesh: truncated positions: {e}"))?;
    let positions: Vec<[f32; 3]> = raw_positions
        .chunks_exact(3)
        .map(|c| {
            [
                c[0] as f32 / 32767.0 * scale,
                c[1] as f32 / 32767.0 * scale,
                c[2] as f32 / 32767.0 * scale,
            ]
        })
        .collect();
    let uvs = read_uv_channel(&mut cur, num_positions)?;
    let uv2_pos = cur.position() as usize;
    let uv2 = read_uv_channel(&mut cur, num_positions)?;
    let has_uv2 = data[uv2_pos..uv2_pos + 4] != [0; 4];
    let vertex_colors = read_bgra_colors(&mut cur)?;

    let read_packed = |cur: &mut Cursor<&[u8]>, what: &str| -> Result<Vec<u32>, String> {
        let count = read_u32(cur, what)? as usize;
        let mut raw = vec![0u32; count];
        cur.read_u32_into::<LittleEndian>(&mut raw)
            .map_err(|e| format!("sf mesh: truncated {what}: {e}"))?;
        Ok(raw)
    };
    let raw_normals = read_packed(&mut cur, "normals")?;
    let decode = |p: u32| {
        [
            (p & 0x3FF) as f32 / 511.0 - 1.0,
            ((p >> 10) & 0x3FF) as f32 / 511.0 - 1.0,
            ((p >> 20) & 0x3FF) as f32 / 511.0 - 1.0,
        ]
    };
    let decoded_normals: Option<Vec<[f32; 3]>> =
        (!raw_normals.is_empty()).then(|| raw_normals.iter().map(|&p| decode(p)).collect());
    let raw_tangents = read_packed(&mut cur, "tangents")?;
    let (mut tangents, mut bitangents) = (None, None);
    if !raw_tangents.is_empty() {
        let t: Vec<[f32; 3]> = raw_tangents.iter().map(|&p| decode(p)).collect();
        if let Some(n) = &decoded_normals {
            bitangents = Some(
                t.iter()
                    .zip(n)
                    .zip(&raw_tangents)
                    .map(|((t, n), &p)| {
                        let w = if (p >> 30) & 0x3 >= 2 { 1.0 } else { -1.0 };
                        [
                            (n[1] * t[2] - n[2] * t[1]) * w,
                            (n[2] * t[0] - n[0] * t[2]) * w,
                            (n[0] * t[1] - n[1] * t[0]) * w,
                        ]
                    })
                    .collect(),
            );
        }
        tangents = Some(t);
    }
    let normals = decoded_normals.unwrap_or_else(|| compute_normals(&positions, &triangles));
    Ok(SfRenderMesh { positions, normals, uvs, uv2, has_uv2, vertex_colors, triangles, tangents, bitangents })
}
fn read_u32(cur: &mut Cursor<&[u8]>, field: &str) -> Result<u32, String> {
    cur.read_u32::<LittleEndian>()
        .map_err(|e| format!("sf mesh: truncated at {field}: {e}"))
}

fn read_bgra_colors(cur: &mut Cursor<&[u8]>) -> Result<Option<Vec<[u8; 4]>>, String> {
    let num_colors = read_u32(cur, "color count")? as usize;
    if num_colors == 0 {
        return Ok(None);
    }
    let mut raw = vec![0u8; num_colors * 4];
    cur.read_exact(&mut raw)
        .map_err(|e| format!("sf mesh: truncated vertex colors: {e}"))?;
    Ok(Some(raw.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect()))
}

fn read_uv_channel(cur: &mut Cursor<&[u8]>, num_positions: usize) -> Result<Vec<[f32; 2]>, String> {
    let count = read_u32(cur, "uv count")? as usize;
    if count == 0 {
        return Ok(vec![[0.0f32; 2]; num_positions]);
    }
    let mut raw = vec![0u16; count * 2];
    cur.read_u16_into::<LittleEndian>(&mut raw)
        .map_err(|e| format!("sf mesh: truncated uv data: {e}"))?;
    let mut uvs: Vec<[f32; 2]> = raw
        .chunks_exact(2)
        .map(|c| [half_to_f32(c[0]), half_to_f32(c[1])])
        .collect();
    if uvs.len() < num_positions {
        uvs.resize(num_positions, [0.0, 0.0]);
    }
    Ok(uvs)
}

fn decode_udec_normal(packed: u32) -> [f32; 3] {
    let x = (packed & 0x3FF) as f32 / 511.5 - 1.0;
    let y = ((packed >> 10) & 0x3FF) as f32 / 511.5 - 1.0;
    let z = ((packed >> 20) & 0x3FF) as f32 / 511.5 - 1.0;
    [x, y, z]
}

fn compute_normals(positions: &[[f32; 3]], triangles: &[[u32; 3]]) -> Vec<[f32; 3]> {
    let mut normals = vec![[0f32; 3]; positions.len()];
    for tri in triangles {
        let v0 = positions[tri[0] as usize];
        let v1 = positions[tri[1] as usize];
        let v2 = positions[tri[2] as usize];
        let e1 = [v1[0] - v0[0], v1[1] - v0[1], v1[2] - v0[2]];
        let e2 = [v2[0] - v0[0], v2[1] - v0[1], v2[2] - v0[2]];
        let face_normal = [
            e1[1] * e2[2] - e1[2] * e2[1],
            e1[2] * e2[0] - e1[0] * e2[2],
            e1[0] * e2[1] - e1[1] * e2[0],
        ];
        for &idx in tri {
            let n = &mut normals[idx as usize];
            n[0] += face_normal[0];
            n[1] += face_normal[1];
            n[2] += face_normal[2];
        }
    }
    for n in normals.iter_mut() {
        let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        let len = if len < 1e-8 { 1.0 } else { len };
        n[0] /= len;
        n[1] /= len;
        n[2] /= len;
    }
    normals
}

// Public-domain half-precision decode (Jeroen van der Zijp-style table-free variant).
fn half_to_f32(bits: u16) -> f32 {
    let sign: u32 = (bits as u32 & 0x8000) << 16;
    let mut exponent: i32 = ((bits & 0x7C00) >> 10) as i32;
    let mut mantissa: u32 = (bits & 0x03FF) as u32;

    if exponent == 0 {
        if mantissa == 0 {
            return f32::from_bits(sign);
        }
        exponent = 1;
        while mantissa & 0x0400 == 0 {
            mantissa <<= 1;
            exponent -= 1;
        }
        mantissa &= 0x03FF;
        return f32::from_bits(sign | (((exponent + 112) as u32) << 23) | (mantissa << 13));
    }
    if exponent == 0x1F {
        return f32::from_bits(sign | 0x7F80_0000 | (mantissa << 13));
    }
    f32::from_bits(sign | (((exponent + 112) as u32) << 23) | (mantissa << 13))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_udec_normal_recovers_unit_axes() {
        let packed = 511u32 | (511u32 << 10) | (1023u32 << 20);
        let n = decode_udec_normal(packed);
        assert!((n[0] - 0.0).abs() < 1e-3);
        assert!((n[1] - 0.0).abs() < 1e-3);
        assert!((n[2] - 1.0).abs() < 1e-3);
        assert_eq!(decode_udec_normal(0), [-1.0; 3]);
        assert_eq!(decode_udec_normal(0x3fffffff), [1.0; 3]);
        assert!(
            decode_udec_normal(0x5ff7fdff)
                .iter()
                .all(|value| *value < 0.0 && *value > -0.001)
        );
    }

    #[test]
    fn triangle_winding_agrees_with_stored_normals() {
        let mut data = build_minimal_mesh();
        let normals_at = data.len() - 12;
        let plus_z = 511u32 | (511 << 10) | (1023 << 20);
        let mut normals = 3u32.to_le_bytes().to_vec();
        (0..3).for_each(|_| normals.extend_from_slice(&plus_z.to_le_bytes()));
        data.splice(normals_at..normals_at + 4, normals);
        let mesh = parse_sf_mesh(&data).expect("parses");
        assert_eq!(mesh.triangles[0], [0, 1, 2]);
        assert!(mesh.bone_influences.is_none());
        for t in &mesh.triangles {
            let [a, b, c] = t.map(|i| mesh.positions[i as usize]);
            let (e1, e2) = ([b[0] - a[0], b[1] - a[1], b[2] - a[2]], [c[0] - a[0], c[1] - a[1], c[2] - a[2]]);
            let face = [e1[1] * e2[2] - e1[2] * e2[1], e1[2] * e2[0] - e1[0] * e2[2], e1[0] * e2[1] - e1[1] * e2[0]];
            for &i in t {
                let n = mesh.normals[i as usize];
                assert!(face[0] * n[0] + face[1] * n[1] + face[2] * n[2] > 0.0, "{t:?} faces away from {n:?}");
            }
        }
    }

    #[test]
    fn a_second_uv_set_is_kept_only_when_stored() {
        assert!(parse_sf_mesh(&build_minimal_mesh()).unwrap().uv2.is_none());
        let mut data = build_minimal_mesh();
        let uv2_at = data.len() - 20;
        let mut uv2 = 3u32.to_le_bytes().to_vec();
        for half in [0x3400u16, 0x3800, 0x3A00, 0x3800, 0x3400, 0x3C00] {
            uv2.extend_from_slice(&half.to_le_bytes());
        }
        data.splice(uv2_at..uv2_at + 4, uv2);
        assert_eq!(parse_sf_mesh(&data).unwrap().uv2, Some(vec![[0.25, 0.5], [0.75, 0.5], [0.25, 1.0]]));
    }

    #[test]
    fn skin_weights_preserve_vertex_major_bone_indices_and_unorm_values() {
        let mut data = build_minimal_mesh();
        data[18..22].copy_from_slice(&2u32.to_le_bytes());
        let count_offset = data.len() - 4;
        data[count_offset..].copy_from_slice(&6u32.to_le_bytes());
        for (bone, weight) in [
            (2u16, 49151u16),
            (5, 16384),
            (7, 65535),
            (0, 0),
            (1, 0),
            (9, 65535),
        ] {
            data.extend_from_slice(&bone.to_le_bytes());
            data.extend_from_slice(&weight.to_le_bytes());
        }
        let mesh = parse_sf_mesh(&data).unwrap();
        let influences = mesh.bone_influences.unwrap();
        assert_eq!(influences[0].slots.len(), 2);
        assert_eq!(influences[0].slots[0].0, 2);
        assert_eq!(influences[0].slots[1].0, 5);
        assert!((influences[0].slots[0].1 - 0.75).abs() < 0.00002);
        assert_eq!(influences[1].slots, vec![(7, 1.0)]);
        assert_eq!(influences[2].slots, vec![(9, 1.0)]);
    }

    #[test]
    fn malformed_skin_weight_count_and_truncated_payload_are_rejected() {
        let mut data = build_minimal_mesh();
        data[18..22].copy_from_slice(&2u32.to_le_bytes());
        assert!(parse_sf_mesh(&data).unwrap_err().contains("weight count"));
        let count_offset = data.len() - 4;
        data[count_offset..].copy_from_slice(&6u32.to_le_bytes());
        assert!(
            parse_sf_mesh(&data)
                .unwrap_err()
                .contains("truncated bone weights")
        );
    }

    fn build_minimal_mesh() -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&2u32.to_le_bytes()); // version
        buf.extend_from_slice(&3u32.to_le_bytes()); // indices_size
        for idx in [0u16, 1u16, 2u16] {
            buf.extend_from_slice(&idx.to_le_bytes());
        }
        buf.extend_from_slice(&1.0f32.to_le_bytes()); // scale
        buf.extend_from_slice(&0u32.to_le_bytes()); // weights_per_vert
        buf.extend_from_slice(&3u32.to_le_bytes()); // num_positions
        for v in [[0i16, 0, 0], [10000i16, 0, 0], [0i16, 10000, 0]] {
            for c in v {
                buf.extend_from_slice(&c.to_le_bytes());
            }
        }
        buf.extend_from_slice(&0u32.to_le_bytes()); // num_uv1
        buf.extend_from_slice(&0u32.to_le_bytes()); // num_uv2
        buf.extend_from_slice(&0u32.to_le_bytes()); // num_colors
        buf.extend_from_slice(&0u32.to_le_bytes()); // num_normals
        buf.extend_from_slice(&0u32.to_le_bytes()); // num_tangents
        buf.extend_from_slice(&0u32.to_le_bytes()); // num_weights
        buf
    }
}
