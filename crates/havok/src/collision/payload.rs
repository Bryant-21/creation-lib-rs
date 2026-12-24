//! Havok 2019 tagged binary (TAG0) collision data: parser and builder.
//! Direct port of the TAG0 half of `py_creation_lib/python/creation_lib/havok/collision_payload.py` (lines 1-768).
use super::tagged_writer::{PatchEntry, TaggedBlobBuilder, TaggedItem};
use crate::error::{HavokError, HavokResult};

#[derive(Debug, Clone, PartialEq)]
pub struct ItemRecord {
    pub index: usize,
    /// 0x10 = single object, 0x20 = array
    pub kind: u32,
    pub type_idx: u32,
    pub data_offset: usize,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PatchRecord {
    pub src: u32,
    pub flag: u32,
    pub target: u32,
}

#[derive(Debug, Clone)]
pub struct ParsedCollision {
    pub vertices: Vec<[f32; 3]>,
    pub planes: Vec<[f32; 4]>,
    pub faces: Vec<(u16, u8, u8)>,
    pub edges: Vec<(u16, u8, u8)>,
    pub indices: Vec<u8>,
    pub vertex_edges: Vec<u32>,
    pub friction: f32,
    pub restitution: f32,
    pub layer: u32,
    pub mass: f32,
    pub motion_type: u32,
    /// Fixed (single-object) items: ITEM index → raw DATA bytes
    pub fixed_objects: Vec<(usize, Vec<u8>)>,
    pub items: Vec<ItemRecord>,
    pub patches: Vec<PatchRecord>,
    pub type_section: Vec<u8>,
    pub ptch_trailing: Vec<u8>,
}

fn align16(size: usize) -> usize {
    (size + 15) & !15
}

/// Walks TAG0 children and returns a map of tag_name -> (content_start, content_end).
/// Each section has an 8-byte header: (type_byte << 24 | size) big-endian, then a 4-byte ASCII tag name.
/// type_byte 0x40 = leaf (content follows header), 0x00 = container (children follow header).
fn walk_sections(
    data: &[u8],
    offset: usize,
    end: usize,
    out: &mut std::collections::HashMap<String, (usize, usize)>,
) -> HavokResult<()> {
    let mut pos = offset;
    while pos < end {
        if pos + 8 > end {
            break;
        }
        let raw = read_u32_be(data, pos)?;
        let type_byte = ((raw >> 24) & 0xFF) as u8;
        let size = (raw & 0x00FF_FFFF) as usize;
        if size < 8 || pos + size > end {
            return Err(HavokError::InvalidInput(format!(
                "invalid TAG0 section at offset {pos}: size={size}"
            )));
        }
        let tag = std::str::from_utf8(&data[pos + 4..pos + 8])
            .map_err(|_| {
                HavokError::InvalidInput("TAG0 section tag is not valid UTF-8".to_string())
            })?
            .to_string();
        let is_leaf = (type_byte & 0x40) != 0;
        if is_leaf {
            let content_start = pos + 8;
            let content_end = pos + size;
            out.insert(tag, (content_start, content_end));
        } else {
            walk_sections(data, pos + 8, pos + size, out)?;
        }
        pos += size;
    }
    Ok(())
}

fn parse_items_raw(data: &[u8], item_start: usize, item_end: usize) -> Vec<ItemRecord> {
    let mut items = Vec::new();
    let mut i = 0usize;
    let mut record_idx = 0usize;
    while item_start + i + 12 <= item_end {
        let packed =
            u32::from_le_bytes(data[item_start + i..item_start + i + 4].try_into().unwrap());
        let data_off = u32::from_le_bytes(
            data[item_start + i + 4..item_start + i + 8]
                .try_into()
                .unwrap(),
        ) as usize;
        let count = u32::from_le_bytes(
            data[item_start + i + 8..item_start + i + 12]
                .try_into()
                .unwrap(),
        ) as usize;
        let kind = (packed >> 24) & 0xFF;
        let type_idx = packed & 0x00FF_FFFF;
        if record_idx != 0 {
            // skip the null entry at index 0
            items.push(ItemRecord {
                index: record_idx,
                kind,
                type_idx,
                data_offset: data_off,
                count,
            });
        }
        i += 12;
        record_idx += 1;
    }
    items
}

fn parse_patches_raw(data: &[u8], ptch_start: usize, ptch_end: usize) -> Vec<PatchRecord> {
    let num_full = (ptch_end - ptch_start) / 12;
    (0..num_full)
        .map(|i| {
            let off = ptch_start + i * 12;
            PatchRecord {
                src: u32::from_le_bytes(data[off..off + 4].try_into().unwrap()),
                flag: u32::from_le_bytes(data[off + 4..off + 8].try_into().unwrap()),
                target: u32::from_le_bytes(data[off + 8..off + 12].try_into().unwrap()),
            }
        })
        .collect()
}

/// Parses a Havok 2019 TAG0 blob and extracts collision geometry. Port of `parse_tagged_collision` in
/// `py_creation_lib/python/creation_lib/havok/collision_payload.py`.
pub fn parse_tagged_collision(blob: &[u8]) -> HavokResult<ParsedCollision> {
    use std::collections::HashMap;

    let mut sections: HashMap<String, (usize, usize)> = HashMap::new();
    walk_sections(blob, 0, blob.len(), &mut sections)?;

    let (data_start, data_end) = sections.get("DATA").copied().ok_or_else(|| {
        HavokError::InvalidInput("TAG0 collision payload missing DATA section".to_string())
    })?;
    let data_size = data_end - data_start;

    let type_section = extract_type_section(blob, &sections);

    let (item_start, item_end) = sections.get("ITEM").copied().ok_or_else(|| {
        HavokError::InvalidInput("TAG0 collision payload missing ITEM section".to_string())
    })?;
    let (ptch_start, ptch_end) = sections.get("PTCH").copied().ok_or_else(|| {
        HavokError::InvalidInput("TAG0 collision payload missing PTCH section".to_string())
    })?;

    let items = parse_items_raw(blob, item_start, item_end);
    let patches = parse_patches_raw(blob, ptch_start, ptch_end);

    let num_patch_bytes = patches.len() * 12;
    let ptch_trailing = blob[ptch_start + num_patch_bytes..ptch_end].to_vec();

    let mut sorted_items: Vec<&ItemRecord> = items.iter().collect();
    sorted_items.sort_by_key(|it| it.data_offset);

    let mut item_ranges: std::collections::HashMap<usize, (usize, usize)> = HashMap::new();
    for (i, item) in sorted_items.iter().enumerate() {
        let start = item.data_offset;
        let end = sorted_items
            .get(i + 1)
            .map(|next| next.data_offset)
            .unwrap_or(data_size);
        item_ranges.insert(item.index, (start, end));
    }

    let mut vertices: Vec<[f32; 3]> = Vec::new();
    let mut planes: Vec<[f32; 4]> = Vec::new();
    let mut vec4_arrays: Vec<(&ItemRecord, usize, usize)> = Vec::new();
    let mut four_byte_arrays: Vec<(&ItemRecord, usize, usize)> = Vec::new();
    let mut indices: Vec<u8> = Vec::new();
    let mut fixed_objects: Vec<(usize, Vec<u8>)> = Vec::new();

    for item in &items {
        let (start, end) = item_ranges[&item.index];
        let total_bytes = end - start;
        let abs_start = data_start + start;
        let abs_end = data_start + end;

        if item.kind == 0x10 {
            fixed_objects.push((item.index, blob[abs_start..abs_end].to_vec()));
            continue;
        }

        if item.count == 0 {
            continue;
        }

        let elem_size = total_bytes as f64 / item.count as f64;

        if item.count > 1 && (elem_size - 12.0).abs() < 0.5 {
            vertices = (0..item.count)
                .map(|j| {
                    let off = abs_start + j * 12;
                    [
                        read_f32_le(blob, off),
                        read_f32_le(blob, off + 4),
                        read_f32_le(blob, off + 8),
                    ]
                })
                .collect();
        } else if item.count > 1 && (elem_size - 16.0).abs() < 0.5 {
            vec4_arrays.push((item, abs_start, abs_end));
        } else if item.count > 1 && (elem_size - 4.0).abs() < 0.5 {
            four_byte_arrays.push((item, abs_start, abs_end));
        } else if item.count > 1 && total_bytes >= item.count && elem_size < 2.0 {
            indices = blob[abs_start..abs_start + item.count].to_vec();
        } else if item.count == 1 {
            fixed_objects.push((item.index, blob[abs_start..abs_end].to_vec()));
        }
    }

    if vertices.is_empty() {
        if let Some((item, abs_start, _)) = vec4_arrays.first().copied() {
            vertices = (0..item.count)
                .map(|j| {
                    let off = abs_start + j * 16;
                    [
                        read_f32_le(blob, off),
                        read_f32_le(blob, off + 4),
                        read_f32_le(blob, off + 8),
                    ]
                })
                .collect();
        }
    }
    if planes.is_empty() {
        let plane_source = vec4_arrays.get(1).or_else(|| vec4_arrays.first()).copied();
        if let Some((item, abs_start, _)) = plane_source {
            planes = (0..item.count)
                .map(|j| {
                    let off = abs_start + j * 16;
                    [
                        read_f32_le(blob, off),
                        read_f32_le(blob, off + 4),
                        read_f32_le(blob, off + 8),
                        read_f32_le(blob, off + 12),
                    ]
                })
                .collect();
        }
    }

    // Disambiguate 4-byte arrays using vertex/plane counts
    let n_verts = vertices.len();
    let n_planes = planes.len();

    let mut faces: Vec<(u16, u8, u8)> = Vec::new();
    let mut edges: Vec<(u16, u8, u8)> = Vec::new();
    let mut vertex_edges: Vec<u32> = Vec::new();

    for (item, abs_start, _abs_end) in &four_byte_arrays {
        if item.count == n_planes {
            faces = (0..item.count)
                .map(|j| {
                    let off = abs_start + j * 4;
                    let first_idx = u16::from_le_bytes(blob[off..off + 2].try_into().unwrap());
                    let num_idx = blob[off + 2];
                    let min_half = blob[off + 3];
                    (first_idx, num_idx, min_half)
                })
                .collect();
        } else if item.count == n_verts {
            vertex_edges = (0..item.count)
                .map(|j| {
                    let off = abs_start + j * 4;
                    let face_idx =
                        u16::from_le_bytes(blob[off..off + 2].try_into().unwrap()) as u32;
                    let edge_idx = blob[off + 2] as u32;
                    face_idx | (edge_idx << 16)
                })
                .collect();
        } else {
            edges = (0..item.count)
                .map(|j| {
                    let off = abs_start + j * 4;
                    let face_idx = u16::from_le_bytes(blob[off..off + 2].try_into().unwrap());
                    let edge_idx = blob[off + 2];
                    let pad = blob[off + 3];
                    (face_idx, edge_idx, pad)
                })
                .collect();
        }
    }

    fixed_objects.sort_by_key(|(idx, _)| *idx);

    Ok(ParsedCollision {
        vertices,
        planes,
        faces,
        edges,
        indices,
        vertex_edges,
        friction: 0.0,
        restitution: 0.0,
        layer: 0,
        mass: 0.0,
        motion_type: 0,
        fixed_objects,
        items,
        patches,
        type_section,
        ptch_trailing,
    })
}

/// Extracts the full TYPE container bytes: `blob[type_container_start..last_child_end]`. The TPTR first child's header
/// starts 8 bytes before TPTR content_start, and the TYPE container header starts 8 bytes before that.
fn extract_type_section(
    blob: &[u8],
    sections: &std::collections::HashMap<String, (usize, usize)>,
) -> Vec<u8> {
    // The TYPE container wraps TPTR, TST1, TNA1, FST1, TBDY, THSH, TPAD.
    let type_children = ["TPTR", "TST1", "TNA1", "FST1", "TBDY", "THSH", "TPAD"];

    let tptr = match sections.get("TPTR") {
        Some(&v) => v,
        None => return Vec::new(),
    };

    let tptr_leaf_header = tptr.0.saturating_sub(8);
    let type_container_start = tptr_leaf_header.saturating_sub(8);

    let last_end = type_children
        .iter()
        .filter_map(|name| sections.get(*name))
        .map(|&(_, end)| end)
        .max()
        .unwrap_or(tptr.1);

    if last_end > blob.len() || type_container_start >= blob.len() {
        return Vec::new();
    }

    blob[type_container_start..last_end].to_vec()
}

fn serialize_vertices(verts: &[[f32; 3]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(verts.len() * 12);
    for v in verts {
        out.extend_from_slice(&v[0].to_le_bytes());
        out.extend_from_slice(&v[1].to_le_bytes());
        out.extend_from_slice(&v[2].to_le_bytes());
    }
    out
}

fn serialize_planes(planes: &[[f32; 4]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(planes.len() * 16);
    for p in planes {
        out.extend_from_slice(&p[0].to_le_bytes());
        out.extend_from_slice(&p[1].to_le_bytes());
        out.extend_from_slice(&p[2].to_le_bytes());
        out.extend_from_slice(&p[3].to_le_bytes());
    }
    out
}

fn serialize_faces(faces: &[(u16, u8, u8)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(faces.len() * 4);
    for &(first_idx, num_idx, min_half) in faces {
        out.extend_from_slice(&first_idx.to_le_bytes());
        out.push(num_idx);
        out.push(min_half);
    }
    out
}

fn serialize_edges(edges: &[(u16, u8, u8)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(edges.len() * 4);
    for &(face_idx, edge_idx, pad) in edges {
        out.extend_from_slice(&face_idx.to_le_bytes());
        out.push(edge_idx);
        out.push(pad);
    }
    out
}

fn serialize_vertex_edges(vertex_edges: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vertex_edges.len() * 4);
    for &ve in vertex_edges {
        let face_idx = (ve & 0xFFFF) as u16;
        let edge_idx = ((ve >> 16) & 0xFF) as u8;
        out.extend_from_slice(&face_idx.to_le_bytes());
        out.push(edge_idx);
        out.push(0u8);
    }
    out
}

/// Identifies which variable array type an ITEM represents. Port of `_identify_var_array` in
/// `py_creation_lib/python/creation_lib/havok/collision_payload.py`.
fn identify_var_array(
    item: &ItemRecord,
    total_bytes: usize,
    n_verts: usize,
    n_planes: usize,
) -> Option<&'static str> {
    if item.count == 0 {
        return None;
    }
    let elem_size = total_bytes as f64 / item.count as f64;

    if item.count > 1 && (elem_size - 12.0).abs() < 0.5 {
        Some("vertices")
    } else if item.count > 1 && (elem_size - 16.0).abs() < 0.5 {
        Some("planes")
    } else if item.count > 1 && (elem_size - 4.0).abs() < 0.5 {
        if item.count == n_planes {
            Some("faces")
        } else if item.count == n_verts {
            Some("vertex_edges")
        } else {
            Some("edges")
        }
    } else if item.count > 1 && elem_size < 2.0 {
        Some("indices")
    } else {
        None
    }
}

/// Reconstructs the exact blob from ParsedCollision data. Port of `_rebuild_from_parsed` in
/// `py_creation_lib/python/creation_lib/havok/collision_payload.py`.
pub fn rebuild_tag0_collision(parsed: &ParsedCollision) -> HavokResult<Vec<u8>> {
    let mut sorted_items: Vec<&ItemRecord> = parsed.items.iter().collect();
    sorted_items.sort_by_key(|it| it.data_offset);

    if sorted_items.is_empty() {
        return Err(HavokError::InvalidInput(
            "no ITEM records to rebuild".to_string(),
        ));
    }

    let n_verts = parsed.vertices.len();
    let n_planes = parsed.planes.len();

    let fixed_map: std::collections::HashMap<usize, &Vec<u8>> = parsed
        .fixed_objects
        .iter()
        .map(|(idx, bytes)| (*idx, bytes))
        .collect();

    let mut item_alloc: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for i in 0..sorted_items.len() {
        let item = sorted_items[i];
        let alloc = if i + 1 < sorted_items.len() {
            sorted_items[i + 1].data_offset - item.data_offset
        } else {
            if let Some(raw) = fixed_map.get(&item.index) {
                raw.len()
            } else {
                let var_sizes = var_array_sizes(parsed);
                let arr_type = identify_var_array(item, 0, n_verts, n_planes);
                *var_sizes.get(arr_type.unwrap_or("")).unwrap_or(&0)
            }
        };
        item_alloc.insert(item.index, alloc);
    }

    let total_data_size = sorted_items
        .iter()
        .map(|item| item.data_offset + item_alloc[&item.index])
        .max()
        .unwrap_or(0);

    let mut data = vec![0u8; total_data_size];

    for item in &sorted_items {
        let off = item.data_offset;
        let alloc = item_alloc[&item.index];

        if let Some(raw) = fixed_map.get(&item.index) {
            let copy_len = raw.len().min(alloc);
            data[off..off + copy_len].copy_from_slice(&raw[..copy_len]);
            continue;
        }

        let arr_type = identify_var_array(item, alloc, n_verts, n_planes);
        let serialized = match arr_type {
            Some("vertices") => serialize_vertices(&parsed.vertices),
            Some("planes") => serialize_planes(&parsed.planes),
            Some("faces") => serialize_faces(&parsed.faces),
            Some("indices") => parsed.indices.clone(),
            Some("edges") => serialize_edges(&parsed.edges),
            Some("vertex_edges") => serialize_vertex_edges(&parsed.vertex_edges),
            _ => Vec::new(),
        };

        let copy_len = serialized.len().min(alloc);
        if copy_len > 0 {
            data[off..off + copy_len].copy_from_slice(&serialized[..copy_len]);
        }
    }

    let mut tagged_items: Vec<TaggedItem> = vec![TaggedItem {
        kind: 0,
        type_idx: 0,
        data_offset: 0,
        count: 0,
    }];
    for item in &parsed.items {
        tagged_items.push(TaggedItem {
            kind: item.kind,
            type_idx: item.type_idx,
            data_offset: item.data_offset as u32,
            count: item.count as u32,
        });
    }

    let tagged_patches: Vec<PatchEntry> = parsed
        .patches
        .iter()
        .map(|p| PatchEntry {
            src: p.src,
            flag: p.flag,
            target: p.target,
        })
        .collect();

    let mut builder = TaggedBlobBuilder::new("20190200");
    builder.set_type_section(parsed.type_section.clone());
    builder.set_data(data);
    builder.set_items(tagged_items);
    builder.set_patches(tagged_patches);
    if !parsed.ptch_trailing.is_empty() {
        builder.set_ptch_trailer(parsed.ptch_trailing.clone());
    }
    Ok(builder.build())
}

fn var_array_sizes(parsed: &ParsedCollision) -> std::collections::HashMap<&'static str, usize> {
    let n_indices_padded = align16(parsed.indices.len());
    let mut m = std::collections::HashMap::new();
    m.insert("vertices", parsed.vertices.len() * 12);
    m.insert("planes", parsed.planes.len() * 16);
    m.insert("faces", parsed.faces.len() * 4);
    m.insert("indices", n_indices_padded);
    m.insert("edges", parsed.edges.len() * 4);
    m.insert("vertex_edges", parsed.vertex_edges.len() * 4);
    m
}

const CONVEX_SHAPE_FLAGS: u16 = 0x43;
const CONVEX_DISPATCH: u8 = 2;
const MASS_PROPERTIES_KEY: u16 = 0xF100;
/// `(flags, collisionFilterInfo, motionType)`: a dynamic body on the WEAPON layer. Converted weapons
/// keep it; other callers patch their own body in.
const WEAPON_BODY: (u32, u32, u8) = (0x8A, 5, 2);

// Every converted hull carries these values of one vanilla weapon body, whatever its geometry.
const FRICTION: f32 = 0.4;
const RESTITUTION: f32 = 0.1;
const CONVEX_RADIUS: f32 = 0.006_479_248_4;
const MAX_ALLOWED_PENETRATION: f32 = 0.011_047_363;
const SHAPE_USER_DATA: u64 = 0x479F_2744;
const BODY_MASS: f32 = 3.41;
const CENTER_OF_MASS_AND_VOLUME: [f32; 4] = [-0.000_314_712_52, 0.043_451_31, 0.036_291_122, 0.004_261_284];
const MAJOR_AXIS_SPACE: [f32; 4] = [0.019_667_266, 0.004_133_436, -0.001_266_712_3, 0.999_797_2];
const INERTIA_TENSOR: [f32; 4] = [0.037_612_688, 0.003_133_196_6, 0.035_149_09, 0.0];
const COMPRESSED_CENTER_OF_MASS: [i16; 4] = [-165, 22781, 19027, 11776];
const COMPRESSED_INERTIA: [i16; 4] = [21008, 1750, 19632, 12032];
const COMPRESSED_MAJOR_AXIS_SPACE: [i16; 4] = [-32178, -32644, 32730, -2775];
const SHAPE_MASS: f32 = 4.261_284_4;
const MOTION_PROPERTIES: [(&str, f32); 20] = [
    ("gravityFactor", 1.0),
    ("timeFactor", 1.0),
    ("maxLinearSpeed", 100.0),
    ("maxAngularSpeed", 200.0),
    ("linearDamping", 0.1),
    ("angularDamping", 0.05),
    ("solverStabilizationSpeedThreshold", 0.166_770_01),
    ("solverStabilizationSpeedReduction", 0.490_500_03),
    ("deactivationSettings.maxDistSqrd", 0.002_500_000_2),
    ("deactivationSettings.maxRotSqrd", 0.002_500_000_2),
    ("deactivationSettings.invBlockSize", 1.0),
    ("fullCastSettings.minSeparation", -0.5),
    ("fullCastSettings.minExtraSeparation", -0.125),
    ("fullCastSettings.toiSeparation", -0.25),
    ("fullCastSettings.toiExtraSeparation", -0.0875),
    ("fullCastSettings.toiAccuracy", 0.01),
    ("fullCastSettings.relativeSafeDeltaTime", 0.025),
    ("fullCastSettings.absoluteSafeDeltaTime", 2.5e-5),
    ("fullCastSettings.keepTime", 0.05),
    ("fullCastSettings.keepDistance", 0.05),
];
const MOTION_DEACTIVATION_BYTES: [(&str, u8); 5] = [
    ("deactivationSettings.numDeactivationFrequencyPasses", 4),
    ("deactivationSettings.deactivationVelocityScaleSquare", 0x73),
    ("deactivationSettings.minimumPathingVelocityScaleSquare", 0x75),
    ("deactivationSettings.spikingVelocityScaleThresholdSquared", 6),
    ("deactivationSettings.minimumSpikingVelocityScaleSquared", 0x73),
];
const PATHING_THRESHOLDS: [u16; 2] = [0x67FF, 0x999B];
const FULL_CAST_MAX_ITERATIONS: i32 = 5;

fn i16s(values: [i16; 4]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// Builds a Havok 2019 tagged binary blob for Starfield convex collision: one dynamic WEAPON-layer body whose
/// `hknpConvexShape` is the hull of `verts`. Items 1-7 and 14-15 are the system, material, motion properties, body,
/// shape, mass distribution and shape properties (fixed values above); 8-13 are the hull arrays, laid out in DATA
/// before items 6 and 7.
pub fn build_convex_collision(verts: &[[f32; 3]]) -> HavokResult<Vec<u8>> {
    use super::hull::compute_hull_topology_robust;
    use super::starfield_types::{Object, StarfieldFile, body, half16, material, write_file};

    let hull = compute_hull_topology_robust(verts)?;
    let motion = MOTION_PROPERTIES.iter().fold(Object::array("hknpMotionProperties", 1), |object, (path, value)| object.f32s(path, &[*value]));
    let motion = MOTION_DEACTIVATION_BYTES.iter().fold(motion, |object, (path, value)| object.set(path, &[*value]));
    let objects = [
        Object::new("hknpPhysicsSystemData").ptr("materials", 2).ptr("motionProperties", 3).ptr("bodyCinfos", 4).set("microStepMultiplier", &[1]),
        material(FRICTION, RESTITUTION),
        motion
            .set("deactivationSettings.pathingUpperThreshold", &PATHING_THRESHOLDS[0].to_le_bytes())
            .set("deactivationSettings.pathingLowerThreshold", &PATHING_THRESHOLDS[1].to_le_bytes())
            .set("fullCastSettings.maxIterations", &FULL_CAST_MAX_ITERATIONS.to_le_bytes()),
        body(WEAPON_BODY)
            .set("motionPropertiesId", &0u16.to_le_bytes())
            .ptr("shape", 5)
            .ptr("massDistribution", 6)
            .f32s("mass", &[BODY_MASS]),
        Object::new("hknpConvexShape")
            .set("flags", &CONVEX_SHAPE_FLAGS.to_le_bytes())
            .set("dispatchType", &[CONVEX_DISPATCH])
            .f32s("convexRadius", &[CONVEX_RADIUS])
            .set("userData", &SHAPE_USER_DATA.to_le_bytes())
            .set("maxAllowedPenetration", &half16(MAX_ALLOWED_PENETRATION))
            .ptr("properties", 7)
            .ptr("hull.vertices", 8)
            .ptr("hull.planes", 9)
            .ptr("hull.faces", 10)
            .ptr("hull.indices", 11)
            .ptr("hull.faceLinks", 12)
            .ptr("hull.vertexEdges", 13),
        Object::new("hknpRefMassDistribution")
            .f32s("massDistribution.centerOfMassAndVolume", &CENTER_OF_MASS_AND_VOLUME)
            .f32s("massDistribution.majorAxisSpace", &MAJOR_AXIS_SPACE)
            .f32s("massDistribution.inertiaTensor", &INERTIA_TENSOR),
        Object::new("hkRefCountedProperties").ptr("entries", 14),
        Object::array("hkFloat3", hull.vertices.len()).bytes(serialize_vertices(&hull.vertices)),
        Object::array("hkVector4", hull.planes.len()).bytes(serialize_planes(&hull.planes)),
        Object::array("hknpConvexHull::Face", hull.faces.len()).bytes(serialize_faces(&hull.faces)),
        Object::array("hkUint8", hull.indices.len()).bytes(hull.indices.clone()),
        Object::array("hknpConvexHull::Edge", hull.edges.len()).bytes(serialize_edges(&hull.edges)),
        Object::array("hknpConvexHull::Edge", hull.vertex_edges.len()).bytes(serialize_vertex_edges(&hull.vertex_edges)),
        Object::array("hkRefCountedProperties::Entry", 1).ptr("object", 15).set("key", &MASS_PROPERTIES_KEY.to_le_bytes()),
        Object::new("hknpShapeMassProperties")
            .set("compressedMassProperties.centerOfMass", &i16s(COMPRESSED_CENTER_OF_MASS))
            .set("compressedMassProperties.inertia", &i16s(COMPRESSED_INERTIA))
            .set("compressedMassProperties.majorAxisSpace", &i16s(COMPRESSED_MAJOR_AXIS_SPACE))
            .f32s("compressedMassProperties.mass", &[SHAPE_MASS])
            .f32s("compressedMassProperties.volume", &[CENTER_OF_MASS_AND_VOLUME[3]]),
    ];
    Ok(write_file(StarfieldFile::Convex, &objects, &[1, 2, 3, 4, 5, 8, 9, 10, 11, 12, 13, 6, 7, 14, 15]))
}

fn read_f32_le(data: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn read_u32_be(data: &[u8], offset: usize) -> HavokResult<u32> {
    if data.len() < offset + 4 {
        return Err(HavokError::InvalidInput(format!(
            "need 4 bytes at offset {offset}, only {} available",
            data.len().saturating_sub(offset)
        )));
    }
    Ok(u32::from_be_bytes(
        data[offset..offset + 4].try_into().unwrap(),
    ))
}
