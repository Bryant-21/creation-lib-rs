//! Wireframe lines and selectable shape meshes from `Collision Object` blocks, shared by the NIF viewport and the 3ds Max importer.

use std::collections::HashSet;

use glam::{DMat3, DMat4, DQuat, DVec3};
use havok_native::collision::preview::{PreviewMesh, extract_preview_meshes_from_blob};
use havok_native::geometry::preview as shapes;
use havok_native::hkx::packfile::parse_packfile;
use crate::model::{NifBlock, NifFile, NifValue};

pub const HAVOK_SCALE_FO4: f64 = 69.99125;
pub const COLLISION_COLOR: [f32; 4] = [0.9, 0.7, 0.4, 0.85];

const HKX_MAGIC: [u8; 8] = [0x57, 0xe0, 0xe0, 0x57, 0x10, 0xc0, 0xc0, 0x10];

#[derive(Debug, Clone, PartialEq)]
pub struct CollisionShapeOverlay {
    pub source_block_id: usize,
    pub body_id: Option<usize>,
    pub shape_index: Option<usize>,
    pub shape_type: String,
    pub vertices: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
    pub positions: Vec<[f32; 3]>,
    /// Scaled shape space to the node (columns); already applied to `vertices`.
    pub transform: [[f64; 4]; 4],
}

#[derive(Debug, Clone, PartialEq)]
pub struct CollisionOverlay {
    pub positions: Vec<[f32; 3]>,
    pub color: [f32; 4],
    pub shapes: Vec<CollisionShapeOverlay>,
}

type Mesh = (Vec<[f64; 3]>, Vec<[usize; 3]>);
type Lines = Vec<[f64; 3]>;
type LineFallback = fn(&NifFile, &NifBlock, Option<f64>) -> Option<Lines>;

fn ref_id(value: Option<&NifValue>) -> Option<usize> {
    match value? {
        NifValue::Ref(r) => usize::try_from(*r).ok(),
        NifValue::Int(i) => usize::try_from(*i).ok(),
        NifValue::UInt(u) => usize::try_from(*u).ok(),
        _ => None,
    }
}

fn number(value: &NifValue) -> Option<f64> {
    match value {
        NifValue::Float(f) => Some(*f),
        NifValue::Int(i) => Some(*i as f64),
        NifValue::UInt(u) => Some(*u as f64),
        _ => None,
    }
}

fn member(value: &NifValue, name: &str) -> Option<f64> {
    match value {
        NifValue::Struct(fields) => fields.get(name).and_then(number),
        _ => None,
    }
}

fn vec3(value: Option<&NifValue>) -> [f64; 3] {
    match value {
        Some(NifValue::Vec3(v)) => v.map(f64::from),
        Some(s @ NifValue::Struct(_)) => ["x", "y", "z"].map(|k| member(s, k).unwrap_or(0.0)),
        _ => [0.0; 3],
    }
}

fn vec3_list(value: Option<&NifValue>) -> Lines {
    match value {
        Some(NifValue::Array(items)) => items.iter().map(|v| vec3(Some(v))).collect(),
        _ => Vec::new(),
    }
}

fn scalar(block: &NifBlock, name: &str) -> Option<f64> {
    block.get_field(name).and_then(number)
}

fn physics_blob(block: &NifBlock) -> Option<Vec<u8>> {
    let NifValue::Struct(fields) = block.get_field("Binary Data")? else {
        return None;
    };
    match fields.get("Data")? {
        NifValue::Bytes(bytes) if !bytes.is_empty() => Some(bytes.clone()),
        NifValue::Array(items) if !items.is_empty() => items
            .iter()
            .map(|v| number(v).filter(|n| (0.0..256.0).contains(n)).map(|n| n as u8))
            .collect(),
        _ => None,
    }
}

pub fn extract_collision_overlay(
    nif: &NifFile,
    node: &NifBlock,
    havok_scale: Option<f64>,
) -> Option<CollisionOverlay> {
    let coll = nif.get_block(ref_id(node.get_field("Collision Object"))?)?;
    let (shapes, fallback): (Vec<_>, LineFallback) =
        match coll.type_name.as_str() {
            "bhkCollisionObject" => (legacy_shapes(nif, coll, havok_scale), legacy_lines),
            "bhkNPCollisionObject" => (np_shapes(nif, coll, havok_scale), np_lines),
            _ => return None,
        };
    let positions: Vec<[f32; 3]> = if shapes.is_empty() {
        fallback(nif, coll, havok_scale)?
            .iter()
            .map(|p| p.map(|c| c as f32))
            .collect()
    } else {
        shapes.iter().flat_map(|s| s.positions.iter().copied()).collect()
    };
    (!positions.is_empty()).then_some(CollisionOverlay {
        positions,
        color: COLLISION_COLOR,
        shapes,
    })
}

fn wireframe(vertices: &[[f64; 3]], triangles: &[[usize; 3]]) -> Lines {
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for &[a, b, c] in triangles {
        for (first, second) in [(a, b), (b, c), (c, a)] {
            if seen.insert((first.min(second), first.max(second))) {
                lines.push(vertices[first]);
                lines.push(vertices[second]);
            }
        }
    }
    lines
}

fn mesh_overlay(
    (raw_vertices, triangles): &Mesh,
    source_block_id: usize,
    shape_type: &str,
    body_id: Option<usize>,
    shape_index: Option<usize>,
    transform: Option<&DMat4>,
) -> Option<CollisionShapeOverlay> {
    if raw_vertices.is_empty() || triangles.is_empty() {
        return None;
    }
    let vertices: Vec<[f32; 3]> = raw_vertices
        .iter()
        .map(|v| {
            let p = DVec3::from_array(*v);
            transform.map_or(p, |t| t.transform_point3(p)).to_array().map(|c| c as f32)
        })
        .collect();
    let widened: Lines = vertices.iter().map(|v| v.map(f64::from)).collect();
    let positions = wireframe(&widened, triangles)
        .iter()
        .map(|p| p.map(|c| c as f32))
        .collect();
    Some(CollisionShapeOverlay {
        source_block_id,
        body_id,
        shape_index,
        shape_type: shape_type.to_string(),
        vertices,
        triangles: triangles.iter().map(|t| t.map(|i| i as u32)).collect(),
        positions,
        transform: transform.copied().unwrap_or(DMat4::IDENTITY).to_cols_array_2d(),
    })
}

fn convex_hull(points: &[[f64; 3]]) -> Option<Vec<[usize; 3]>> {
    shapes::convex_hull_simplices(points).ok()
}

fn matrix_from_rows(rows: [[f64; 4]; 4]) -> DMat4 {
    DMat4::from_cols_array_2d(&rows).transpose()
}

fn legacy_transform(value: Option<&NifValue>, scale: f64) -> DMat4 {
    let mut m = [[0.0f64; 4]; 4];
    for (i, row) in m.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    match value {
        Some(NifValue::Matrix44(rows)) => {
            for (r, row) in m.iter_mut().enumerate().take(3) {
                for (c, cell) in row.iter_mut().enumerate().take(3) {
                    *cell = f64::from(rows[r][c]);
                }
                row[3] = f64::from(rows[r][3]) * scale;
            }
        }
        Some(s @ NifValue::Struct(fields)) => {
            for (r, row) in m.iter_mut().enumerate().take(3) {
                for (c, cell) in row.iter_mut().enumerate().take(3) {
                    if let Some(v) = member(s, &format!("m{}{}", r + 1, c + 1)) {
                        *cell = v;
                    }
                }
            }
            for r in 0..3 {
                m[r][3] = match fields.get("Translation") {
                    Some(t @ NifValue::Struct(_)) => member(t, ["x", "y", "z"][r]).unwrap_or(0.0),
                    _ => member(s, &format!("m{}4", r + 1)).unwrap_or(0.0),
                } * scale;
            }
        }
        _ => {}
    }
    matrix_from_rows(m)
}

/// `bhkRigidBodyT` bakes its own rotation and translation into the shape; `bhkRigidBody` does not.
fn legacy_body_transform(body: Option<&NifBlock>, scale: f64) -> DMat4 {
    let Some(body) = body.filter(|b| b.type_name == "bhkRigidBodyT") else {
        return DMat4::IDENTITY;
    };
    let info = ["Rigid Body Info:550_660", "Rigid Body Info:2010", "Rigid Body Info"]
        .iter()
        .find_map(|k| body.get_field(k).filter(|v| !matches!(v, NifValue::Null)));
    let Some(NifValue::Struct(fields)) = info else {
        return DMat4::IDENTITY;
    };
    let mut transform = DMat4::IDENTITY;
    let rotation = match fields.get("Rotation") {
        Some(NifValue::Quaternion(q)) => Some(q.map(f64::from)),
        Some(s @ NifValue::Struct(_)) => Some(["x", "y", "z", "w"].map(|k| member(s, k).unwrap_or(0.0))),
        _ => None,
    };
    if let Some([x, y, z, w]) = rotation {
        let norm = (x * x + y * y + z * z + w * w).sqrt();
        if norm > 1e-6 {
            transform = DMat4::from_quat(DQuat::from_xyzw(x / norm, y / norm, z / norm, w / norm));
        }
    }
    if let Some(t) = fields.get("Translation") {
        transform.w_axis = (DVec3::from_array(vec3(Some(t))) * scale).extend(1.0);
    }
    transform
}

fn convex_mesh(block: &NifBlock, scale: f64) -> Option<Mesh> {
    let vertices: Lines = vec3_list(block.get_field("Vertices"))
        .iter()
        .map(|v| v.map(|c| c * scale))
        .collect();
    if vertices.len() < 4 {
        return None;
    }
    let triangles = convex_hull(&vertices)?;
    Some((vertices, triangles))
}

fn packed_strips_mesh(nif: &NifFile, block: &NifBlock, scale: f64) -> Option<Mesh> {
    let data = nif.get_block(ref_id(block.get_field("Data"))?)?;
    if data.type_name != "hkPackedNiTriStripsData" {
        return None;
    }
    if data.get_field("Compressed").is_some_and(|v| v.as_i64() != 0) {
        return None;
    }
    let axis_scale = match block.get_field("Scale") {
        Some(s @ NifValue::Struct(_)) => ["x", "y", "z"].map(|k| member(s, k).filter(|v| *v != 0.0).unwrap_or(1.0)),
        _ => [1.0; 3],
    };
    let vertices: Lines = vec3_list(data.get_field("Vertices"))
        .iter()
        .map(|v| std::array::from_fn(|i| v[i] * axis_scale[i] * scale))
        .collect();
    let mut triangles = Vec::new();
    if let Some(NifValue::Array(entries)) = data.get_field("Triangles") {
        for entry in entries {
            let NifValue::Struct(fields) = entry else { continue };
            let tri = fields.get("Triangle").unwrap_or(entry);
            let idx = ["v1", "v2", "v3"].map(|k| member(tri, k).unwrap_or(0.0) as usize);
            if idx.iter().all(|&i| i < vertices.len()) {
                triangles.push(idx);
            }
        }
    }
    (vertices.len() >= 3 && !triangles.is_empty()).then_some((vertices, triangles))
}

fn widen(mesh: &shapes::PreviewMesh) -> Mesh {
    (mesh.vertices.clone(), mesh.triangles.clone())
}

fn legacy_shapes(nif: &NifFile, coll: &NifBlock, scale: Option<f64>) -> Vec<CollisionShapeOverlay> {
    legacy_shapes_with(nif, coll, scale.unwrap_or(HAVOK_SCALE_FO4), &|_, _, _| None)
}

/// A shape block the walker doesn't decode itself, as (scaled vertices, triangles).
pub type ExtraShapeReader<'a> = &'a dyn Fn(&NifFile, &NifBlock, f64) -> Option<(Vec<[f64; 3]>, Vec<[usize; 3]>)>;

pub fn legacy_shapes_with(nif: &NifFile, coll: &NifBlock, scale: f64, extra: ExtraShapeReader) -> Vec<CollisionShapeOverlay> {
    let body = ref_id(coll.get_field("Body")).and_then(|id| nif.get_block(id));
    let Some(shape_id) = body.and_then(|b| ref_id(b.get_field("Shape"))) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    walk_legacy(nif, shape_id, legacy_body_transform(body, scale), scale, extra, &mut Vec::new(), &mut out);
    out
}

fn walk_legacy(
    nif: &NifFile,
    id: usize,
    transform: DMat4,
    scale: f64,
    extra: ExtraShapeReader,
    path: &mut Vec<usize>,
    out: &mut Vec<CollisionShapeOverlay>,
) {
    if path.contains(&id) {
        return;
    }
    let Some(block) = nif.get_block(id) else { return };
    path.push(id);
    let type_name = block.type_name.as_str();
    match type_name {
        "bhkTransformShape" | "bhkConvexTransformShape" => {
            if let Some(child) = ref_id(block.get_field("Shape")) {
                let local = legacy_transform(block.get_field("Transform"), scale);
                walk_legacy(nif, child, transform * local, scale, extra, path, out);
            }
        }
        "bhkListShape" => {
            if let Some(NifValue::Array(children)) = block.get_field("Sub Shapes") {
                for child in children.iter().filter_map(|c| ref_id(Some(c))) {
                    walk_legacy(nif, child, transform, scale, extra, path, out);
                }
            }
        }
        "bhkMoppBvTreeShape" => {
            if let Some(child) = ref_id(block.get_field("Shape")) {
                walk_legacy(nif, child, transform, scale, extra, path, out);
            }
        }
        _ => {
            let mesh = match type_name {
                "bhkPackedNiTriStripsShape" => packed_strips_mesh(nif, block, scale),
                "bhkConvexVerticesShape" => convex_mesh(block, scale),
                "bhkBoxShape" => Some(widen(&shapes::box_from_half_extents(
                    vec3(block.get_field("Dimensions")),
                    scale,
                    [0.0; 3],
                ))),
                "bhkSphereShape" => Some(widen(&shapes::sphere_from_center(
                    [0.0; 3],
                    scalar(block, "Radius").unwrap_or(0.0),
                    scale,
                    12,
                    8,
                ))),
                "bhkCapsuleShape" => {
                    let radius = scalar(block, "Radius").or_else(|| scalar(block, "Radius 1")).unwrap_or(0.0);
                    shapes::capsule_from_endpoints(
                        vec3(block.get_field("First Point")),
                        vec3(block.get_field("Second Point")),
                        radius,
                        scale,
                        12,
                        4,
                    )
                    .ok()
                    .map(|m| widen(&m))
                }
                _ => None,
            }
            .or_else(|| extra(nif, block, scale));
            if let Some(overlay) = mesh.and_then(|m| mesh_overlay(&m, id, type_name, None, None, Some(&transform))) {
                out.push(overlay);
            }
        }
    }
    path.pop();
}

fn legacy_lines(nif: &NifFile, coll: &NifBlock, scale: Option<f64>) -> Option<Lines> {
    let body = nif.get_block(ref_id(coll.get_field("Body"))?)?;
    shape_lines(nif, ref_id(body.get_field("Shape"))?, scale)
}

fn shape_lines(nif: &NifFile, id: usize, scale: Option<f64>) -> Option<Lines> {
    let block = nif.get_block(id)?;
    let scale_value = scale.unwrap_or(HAVOK_SCALE_FO4);
    match block.type_name.as_str() {
        "bhkConvexVerticesShape" => Some(convex_shape_lines(block, scale_value)),
        "bhkBoxShape" => Some(box_shape_lines(block, scale_value, [0.0; 3])),
        "bhkTransformShape" | "bhkConvexTransformShape" => {
            let child_id = ref_id(block.get_field("Shape"))?;
            let child = nif.get_block(child_id)?;
            let offset = match block.get_field("Transform") {
                Some(NifValue::Matrix44(rows)) => [0, 1, 2].map(|r| f64::from(rows[r][3]) * scale_value),
                Some(s @ NifValue::Struct(_)) => {
                    ["m14", "m24", "m34"].map(|k| member(s, k).unwrap_or(0.0) * scale_value)
                }
                _ => [0.0; 3],
            };
            if child.type_name == "bhkBoxShape" {
                return Some(box_shape_lines(child, scale_value, offset));
            }
            let lines = shape_lines(nif, child_id, scale)?;
            Some(lines.iter().map(|p| std::array::from_fn(|i| p[i] + offset[i])).collect())
        }
        "bhkListShape" => {
            let Some(NifValue::Array(children)) = block.get_field("Sub Shapes") else {
                return None;
            };
            let all: Lines = children
                .iter()
                .filter_map(|c| ref_id(Some(c)))
                .filter_map(|c| shape_lines(nif, c, scale))
                .flatten()
                .collect();
            (!all.is_empty()).then_some(all)
        }
        _ => None,
    }
}

fn hull_edge_lines(points: &[[f64; 3]]) -> Lines {
    let Some(triangles) = convex_hull(points) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for tri in triangles {
        for k in 0..3 {
            let (a, b) = (tri[k], tri[(k + 1) % 3]);
            if seen.insert((a.min(b), a.max(b))) {
                lines.push(points[a]);
                lines.push(points[b]);
            }
        }
    }
    lines
}

fn through_f32(v: [f64; 3]) -> [f64; 3] {
    v.map(|c| f64::from(c as f32))
}

fn convex_shape_lines(block: &NifBlock, scale: f64) -> Lines {
    let points: Lines = vec3_list(block.get_field("Vertices"))
        .iter()
        .map(|v| through_f32(v.map(|c| c * scale)))
        .collect();
    if points.len() < 4 {
        return Vec::new();
    }
    hull_edge_lines(&points)
}

fn box_shape_lines(block: &NifBlock, scale: f64, [ox, oy, oz]: [f64; 3]) -> Lines {
    let dims = block.get_field("Dimensions").map_or([0.5; 3], |v| vec3(Some(v)));
    let [hx, hy, hz] = dims.map(|c| c * scale);
    let corners = [
        [ox - hx, oy - hy, oz - hz],
        [ox + hx, oy - hy, oz - hz],
        [ox + hx, oy + hy, oz - hz],
        [ox - hx, oy + hy, oz - hz],
        [ox - hx, oy - hy, oz + hz],
        [ox + hx, oy - hy, oz + hz],
        [ox + hx, oy + hy, oz + hz],
        [ox - hx, oy + hy, oz + hz],
    ];
    const EDGES: [(usize, usize); 12] =
        [(0, 1), (1, 2), (2, 3), (3, 0), (4, 5), (5, 6), (6, 7), (7, 4), (0, 4), (1, 5), (2, 6), (3, 7)];
    EDGES.iter().flat_map(|&(a, b)| [corners[a], corners[b]]).collect()
}

fn np_blob(nif: &NifFile, coll: &NifBlock) -> Option<(usize, Vec<u8>)> {
    let id = ref_id(coll.get_field("Data"))?;
    let data = nif.get_block(id)?;
    (data.type_name == "bhkPhysicsSystem").then_some(())?;
    Some((id, physics_blob(data)?))
}

fn body_id_of(coll: &NifBlock) -> Option<usize> {
    coll.get_field("Body ID").map(NifValue::as_usize)
}

fn preview_meshes(blob: &[u8], scale: f64, body_id: Option<usize>) -> Vec<PreviewMesh> {
    extract_preview_meshes_from_blob(blob, scale as f32, body_id).unwrap_or_default()
}

fn preview_to_mesh(preview: &PreviewMesh) -> Mesh {
    (
        preview.vertices.iter().map(|v| v.map(f64::from)).collect(),
        preview.triangles.iter().map(|t| t.map(|i| i as usize)).collect(),
    )
}

fn np_shapes(nif: &NifFile, coll: &NifBlock, scale: Option<f64>) -> Vec<CollisionShapeOverlay> {
    let Some((data_id, blob)) = np_blob(nif, coll) else {
        return Vec::new();
    };
    let body_id = body_id_of(coll).unwrap_or(0);
    preview_meshes(&blob, scale.unwrap_or(HAVOK_SCALE_FO4), Some(body_id))
        .iter()
        .enumerate()
        .filter_map(|(index, preview)| {
            let shape_type = if preview.shape_type.is_empty() { "unknown" } else { &preview.shape_type };
            mesh_overlay(&preview_to_mesh(preview), data_id, shape_type, Some(body_id), Some(index), None)
        })
        .collect()
}

fn np_lines(nif: &NifFile, coll: &NifBlock, scale: Option<f64>) -> Option<Lines> {
    let (_, data) = np_blob(nif, coll)?;
    let lines: Lines = preview_meshes(&data, scale.unwrap_or(HAVOK_SCALE_FO4), body_id_of(coll))
        .iter()
        .flat_map(|preview| {
            let (vertices, triangles) = preview_to_mesh(preview);
            wireframe(&vertices, &triangles)
        })
        .collect();
    if !lines.is_empty() {
        return Some(lines);
    }
    if data.len() > 8 && &data[4..8] == b"TAG0" {
        return tagged_lines(&data, scale.unwrap_or(1.0));
    }
    packfile_lines(&data, scale.unwrap_or(HAVOK_SCALE_FO4))
}

fn f32_at(data: &[u8], at: usize) -> f32 {
    f32::from_le_bytes(data[at..at + 4].try_into().expect("4-byte slice"))
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().expect("4-byte slice"))
}

/// FO4/FO76 packfile: hkVector4 vertices tagged with a `w = 0x3F0000XX` running index.
fn packfile_lines(data: &[u8], scale: f64) -> Option<Lines> {
    let is_index = |j: usize, expected: u8| {
        data[j + 15] == 0x3F && data[j + 14] == 0 && data[j + 13] == 0 && data[j + 12] == expected
    };
    let mut hulls: Vec<Lines> = Vec::new();
    let mut i = 0;
    while i + 16 <= data.len() {
        if is_index(i, 0) {
            let mut verts = Vec::new();
            let mut j = i;
            while j + 16 <= data.len() && verts.len() <= 255 && is_index(j, verts.len() as u8) {
                let p = [f32_at(data, j), f32_at(data, j + 4), f32_at(data, j + 8)];
                if !p.iter().all(|c| c.abs() < 50.0) {
                    break;
                }
                verts.push(through_f32(p.map(|c| f64::from(c) * scale)));
                j += 16;
            }
            if verts.len() >= 4 {
                hulls.push(verts);
                i = j;
                continue;
            }
        }
        i += 4;
    }
    if hulls.len() >= 2
        && let Some(transforms) = compound_instance_transforms(data, scale)
        && transforms.len() == hulls.len()
    {
        for (hull, (rot, trans)) in hulls.iter_mut().zip(transforms) {
            for v in hull.iter_mut() {
                *v = through_f32((rot * DVec3::from_array(*v) + trans).to_array());
            }
        }
    }
    hulls_to_lines(&hulls)
}

fn hulls_to_lines(hulls: &[Lines]) -> Option<Lines> {
    let lines: Lines = hulls.iter().flat_map(|h| hull_edge_lines(h)).collect();
    (!lines.is_empty()).then_some(lines)
}

fn compound_instance_transforms(data: &[u8], scale: f64) -> Option<Vec<(DMat3, DVec3)>> {
    if data.len() < 16 || data[..8] != HKX_MAGIC {
        return None;
    }
    let pack = parse_packfile(data).ok()?;
    let ds = pack.section("__data__")?.offset;
    pack.section("__classnames__")?;
    let class_of = |pos: u32| {
        pack.classnames
            .iter()
            .find(|c| c.position == pos as usize)
            .map(|c| c.name.as_str())
    };
    let mut compound_rel = None;
    let mut shape_count = 0usize;
    for fixup in &pack.virtual_fixups {
        match class_of(fixup.classname_offset) {
            Some("hknpDynamicCompoundShape") => compound_rel = Some(fixup.source as usize),
            Some("hknpConvexPolytopeShape") => shape_count += 1,
            _ => {}
        }
    }
    let compound_rel = compound_rel.filter(|_| shape_count >= 2)?;
    let mut object_offsets: Vec<usize> = pack.virtual_fixups.iter().map(|f| f.source as usize).collect();
    object_offsets.sort_unstable();
    let compound_end = object_offsets
        .into_iter()
        .find(|&o| o > compound_rel)
        .unwrap_or(data.len().saturating_sub(ds));
    let mut local: Vec<_> = pack.local_fixups.iter().collect();
    local.sort_by_key(|f| (f.source, f.target));
    let fixup = local
        .into_iter()
        .find(|f| compound_rel < f.source as usize && (f.source as usize) < compound_end)?;
    let (inst_rel, member_rel) = (fixup.target as usize, fixup.source as usize);
    let count_pos = ds + member_rel + 8;
    if count_pos + 4 > data.len() {
        return None;
    }
    let count = u32_at(data, count_pos) as usize;
    if count != shape_count || count == 0 || count > 64 {
        return None;
    }
    let inst_size = compound_end.checked_sub(inst_rel)? / count;
    if inst_size < 0x40 {
        return None;
    }
    (0..count)
        .map(|i| {
            let base = ds + inst_rel + i * inst_size;
            if base + 0x40 > data.len() {
                return None;
            }
            let row = |off: usize| {
                DVec3::new(
                    f64::from(f32_at(data, base + off)),
                    f64::from(f32_at(data, base + off + 4)),
                    f64::from(f32_at(data, base + off + 8)),
                )
            };
            let rotation = DMat3::from_cols(row(0), row(0x10), row(0x20)).transpose();
            Some((rotation, row(0x30) * scale))
        })
        .collect()
}

/// Havok 2019+ tagged format (Starfield): hkFloat3 vertex arrays referenced from ITEM entries.
fn tagged_lines(data: &[u8], scale: f64) -> Option<Lines> {
    let (mut data_start, mut data_end, mut item_offset, mut item_size) = (0usize, 0usize, 0usize, 0usize);
    let mut pos = 8usize;
    while pos + 8 < data.len() {
        let header = u32::from_be_bytes(data[pos..pos + 4].try_into().expect("4-byte slice"));
        let tag_type = (header >> 24) & 0xFF;
        let tag_size = (header & 0x00FF_FFFF) as usize;
        match &data[pos + 4..pos + 8] {
            b"DATA" => {
                data_start = pos + 8;
                data_end = pos + tag_size;
            }
            b"ITEM" => {
                item_offset = pos + 8;
                item_size = tag_size.saturating_sub(8);
            }
            _ => {}
        }
        pos += if tag_type == 0 { 8 } else { tag_size.max(1) };
    }
    if data_start == 0 || item_size == 0 {
        return None;
    }
    let section = &data[data_start..data_end.clamp(data_start, data.len())];
    let items = &data[item_offset.min(data.len())..(item_offset + item_size).min(data.len())];
    let mut entries: Vec<(usize, usize)> = items
        .chunks_exact(12)
        .map(|c| (u32_at(c, 4) as usize, u32_at(c, 8) as usize))
        .filter(|&(offset, count)| count > 0 && offset < section.len())
        .collect();
    if entries.is_empty() {
        return None;
    }
    entries.sort_by_key(|e| e.0);
    let mut hulls = Vec::new();
    for (idx, &(offset, count)) in entries.iter().enumerate() {
        let next = entries.get(idx + 1).map_or(section.len(), |e| e.0);
        let elem_size = (next - offset) as f64 / count as f64;
        if (elem_size - 12.0).abs() >= 0.01 || count < 4 {
            continue;
        }
        let mut verts = Vec::with_capacity(count);
        for j in 0..count {
            let at = offset + j * 12;
            if at + 12 > section.len() {
                break;
            }
            let p = [f32_at(section, at), f32_at(section, at + 4), f32_at(section, at + 8)];
            if p.iter().map(|c| c * c).sum::<f32>() > 2500.0 {
                break;
            }
            verts.push(through_f32(p.map(|c| f64::from(c) * scale)));
        }
        if verts.len() == count {
            hulls.push(verts);
        }
    }
    hulls_to_lines(&hulls)
}
