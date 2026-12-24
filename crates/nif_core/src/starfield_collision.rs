use crate::fo76_collision::nif_vertices_to_havok;
use crate::model::{NifFile, NifValue, value_f64};

/// Every `CollisionPrim` vertex is in Starfield metres, never FO4 render units.
#[derive(Debug, Clone)]
pub enum CollisionPrim {
    Box {
        center: [f32; 3],
        half_extents: [f32; 3],
        rotation: [f32; 4],
    },
    ConvexHull {
        verts: Vec<[f32; 3]>,
    },
    Mesh {
        verts: Vec<[f32; 3]>,
        triangles: Vec<[u32; 3]>,
    },
}

/// What a converted static's NIF embeds for collision: a `BSXFlags "BSX"` extra-data of `bsx_flags_value` on the
/// root, a `bhkNPCollisionObject` (`Target` = root node id, set by `starfield_write`; `Data` = the physics-system
/// block id; `Body ID` = `body_id`; `Flags` = `collision_object_flags`), and a `bhkPhysicsSystem` whose
/// `Binary Data` is `physics_system_binary_data` (the patched TAG0 blob).
pub struct StarfieldCollisionOut {
    pub bsx_flags_value: u64,
    pub collision_object_flags: u32,
    pub body_id: i32,
    pub physics_system_binary_data: Vec<u8>,
}

/// Minimum full extent (metres) a degenerate/flat AABB-fallback axis is inflated to.
/// `compute_hull_topology_robust` errors on exactly-zero-extent input.
const DEGENERATE_MIN_EXTENT: f32 = 0.01;

/// The `bodyCinfo` array item's DATA offset inside a blob built by `build_convex_collision`. Fixed because that
/// builder always writes the system, material and motion-properties items before it.
const STATIC_BODYCINFO_DATA_OFFSET: usize = 304;

const STATIC_LAYER: u32 = 1;

/// `(flags, collisionFilterInfo, motionType)` of a vanilla hinged door's moving part: ANIMSTATIC layer, moved by
/// its animated node.
const ANIMSTATIC_BODY: (u32, u32, u32) = (4, 2, 1);
const STATIC_BODY: (u32, u32, u32) = (0, STATIC_LAYER, 0);

pub(crate) const BSX_HAVOK_FLAG: u64 = 0x02;

const COLLISION_OBJECT_SYNC_ON_UPDATE: u32 = 0x80;

/// Decodes FO4 `bhkPhysicsSystem` collision blocks; best-effort, never fails hard. No block returns an empty `Vec`
/// (a legal "no collision" outcome). A decodable body carries through 1:1 as `CollisionPrim::ConvexHull`, a
/// compressed mesh as `Mesh`; an undecodable one (mopp / parse failure) falls back to an axis-aligned box over the
/// render geometry, divided by `HAVOK_SCALE`, with degenerate axes inflated.
pub fn extract_fo4_collision_prims(fo4_nif_bytes: &[u8]) -> Result<Vec<CollisionPrim>, String> {
    let nif = NifFile::from_bytes(fo4_nif_bytes, None)
        .map_err(|error| format!("failed to read FO4 NIF: {error}"))?;
    extract_fo4_collision_prims_from_nif(&nif)
}

pub fn extract_fo4_collision_prims_from_nif(nif: &NifFile) -> Result<Vec<CollisionPrim>, String> {
    let physics_blocks: Vec<_> = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "bhkPhysicsSystem")
        .collect();

    if physics_blocks.is_empty() {
        return Ok(Vec::new());
    }

    let mut prims = Vec::new();
    for block in &physics_blocks {
        let Some(binary_data) = block.get_field("Binary Data") else {
            continue;
        };
        let Ok(blob) = crate::cloth::byte_array_to_bytes(binary_data) else {
            continue;
        };
        // havok_scale = 1.0: FO4 collision vertices are already Havok metres, which is Starfield space.
        let Ok(meshes) =
            havok_native::collision::extract_preview_meshes_from_blob(&blob, 1.0, None)
        else {
            continue;
        };
        prims.extend(meshes.into_iter().filter_map(prim_from_preview));
    }

    if !prims.is_empty() {
        return Ok(prims);
    }

    Ok(aabb_fallback_from_render_geometry(nif)
        .into_iter()
        .collect())
}

pub(crate) fn prim_from_preview(mesh: havok_native::collision::PreviewMesh) -> Option<CollisionPrim> {
    match (mesh.shape_type.as_str(), mesh.vertices.is_empty()) {
        (_, true) => None,
        ("compressed_mesh", _) if mesh.triangles.is_empty() => None,
        ("compressed_mesh", _) => Some(CollisionPrim::Mesh { verts: mesh.vertices, triangles: mesh.triangles }),
        _ => Some(CollisionPrim::ConvexHull { verts: mesh.vertices }),
    }
}

/// Emits the Starfield-side collision payload, patched onto the STATIC layer with static motion properties: with
/// any `Mesh` prim, one `hknpCompressedMeshShape` over every prim's triangles; else one hull over all `prims`'
/// vertices. `Ok(None)` when `prims` is empty (a legal "no collision" outcome).
pub fn emit_starfield_collision(
    prims: &[CollisionPrim],
) -> Result<Option<StarfieldCollisionOut>, String> {
    emit_convex(prims, Some(STATIC_BODY))
}

/// [`emit_starfield_collision`] on the ANIMSTATIC layer, for a part an animation moves (a door).
pub fn emit_starfield_animated_collision(
    prims: &[CollisionPrim],
) -> Result<Option<StarfieldCollisionOut>, String> {
    emit_convex(prims, Some(ANIMSTATIC_BODY))
}

/// [`emit_starfield_collision`] left on the blob's own WEAPON layer with dynamic motion, so a converted weapon
/// ships it unpatched. `Mesh` prims are ignored: a dynamic body cannot carry a compressed mesh.
pub fn emit_starfield_weapon_collision(
    prims: &[CollisionPrim],
) -> Result<Option<StarfieldCollisionOut>, String> {
    emit_convex(prims, None)
}

fn emit_convex(prims: &[CollisionPrim], body: Option<(u32, u32, u32)>) -> Result<Option<StarfieldCollisionOut>, String> {
    if let Some(body) = body.filter(|_| prims.iter().any(|p| matches!(p, CollisionPrim::Mesh { .. }))) {
        let (verts, triangles) = triangle_soup(prims);
        // On error (every triangle degenerate) the hull over the same vertices below still blocks.
        if let Ok(blob) = havok_native::collision::starfield_compressed_mesh::build_starfield_compressed_mesh(&verts, &triangles, body) {
            return Ok(Some(collision_out(blob)));
        }
    }
    let mut verts: Vec<[f32; 3]> = Vec::new();
    for prim in prims {
        match prim {
            CollisionPrim::Box {
                center,
                half_extents,
                rotation,
            } => verts.extend(box_corners(*center, *half_extents, *rotation)),
            CollisionPrim::ConvexHull { verts: hull_verts } => {
                verts.extend(hull_verts.iter().copied());
            }
            CollisionPrim::Mesh { verts: mesh_verts, .. } => {
                if body.is_some() {
                    verts.extend(mesh_verts.iter().copied());
                }
            }
        }
    }

    if verts.is_empty() {
        return Ok(None);
    }

    let hull = |verts: &[[f32; 3]]| {
        havok_native::api::starfield_convex_collision_blob(verts, 0.5, 0.3, STATIC_LAYER as u8, 0.0)
    };
    // Flat FO4 hulls (coplanar/collinear) get their own AABB, thin axes inflated, instead.
    let blob = hull(&verts)
        .or_else(|_| hull(&inflated_aabb_corners(&verts)))
        .map_err(|error| format!("starfield_convex_collision_blob failed: {error}"))?;
    let patched = match body {
        Some(body) => patch_body(&blob, body)?,
        None => blob,
    };

    Ok(Some(collision_out(patched)))
}

fn collision_out(physics_system_binary_data: Vec<u8>) -> StarfieldCollisionOut {
    StarfieldCollisionOut {
        bsx_flags_value: BSX_HAVOK_FLAG,
        collision_object_flags: COLLISION_OBJECT_SYNC_ON_UPDATE,
        body_id: 0,
        physics_system_binary_data,
    }
}

fn triangle_soup(prims: &[CollisionPrim]) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
    let (mut verts, mut triangles) = (Vec::new(), Vec::new());
    let mut add = |v: &[[f32; 3]], t: &[[u32; 3]]| {
        let base = verts.len() as u32;
        verts.extend_from_slice(v);
        triangles.extend(t.iter().map(|tri| tri.map(|i| i + base)));
    };
    for prim in prims {
        let hull_input = match prim {
            CollisionPrim::Mesh { verts, triangles } => {
                add(verts, triangles);
                continue;
            }
            CollisionPrim::ConvexHull { verts } => verts.clone(),
            CollisionPrim::Box { center, half_extents, rotation } => box_corners(*center, *half_extents, *rotation),
        };
        let hull = |input: &[[f32; 3]]| havok_native::collision::hull::compute_hull_topology_robust(input);
        let Ok(hull) = hull(&hull_input).or_else(|_| hull(&inflated_aabb_corners(&hull_input))) else { continue };
        let fan: Vec<[u32; 3]> = hull
            .faces
            .iter()
            .flat_map(|&(first, count, _)| {
                let face = &hull.indices[usize::from(first)..usize::from(first) + usize::from(count)];
                (1..face.len().saturating_sub(1)).map(move |k| [face[0], face[k], face[k + 1]].map(u32::from))
            })
            .collect();
        add(&hull.vertices, &fan);
    }
    (verts, triangles)
}

/// Patches the emitted blob's `bodyCinfo` collision layer and `motionPropertiesId`: the blob
/// `starfield_convex_collision_blob` builds carries a WEAPON body, so unpatched statics would ship on the WEAPON
/// layer with dynamic motion. Refuses to patch unless the `bodyCinfo` item (`kind == 0x20 && type_idx == 9`) sits
/// at DATA offset 304.
fn patch_body(blob: &[u8], (flags, filter, motion): (u32, u32, u32)) -> Result<Vec<u8>, String> {
    let parsed = havok_native::collision::parse_tagged_collision(blob)
        .map_err(|error| format!("failed to parse TAG0 collision blob for patching: {error}"))?;

    let bodycinfo_item = parsed
        .items
        .iter()
        .find(|item| item.kind == 0x20 && item.type_idx == 9)
        .ok_or_else(|| "TAG0 blob has no bodyCinfo (kind=0x20, type_idx=9) item".to_string())?;

    if bodycinfo_item.data_offset != STATIC_BODYCINFO_DATA_OFFSET {
        return Err(format!(
            "donor-blob layout guard failed: bodyCinfo item is at DATA offset {} (expected {STATIC_BODYCINFO_DATA_OFFSET}); \
             refusing to patch — a donor-blob swap must update this guard, or every converted \
             static would silently revert to the WEAPON collision layer",
            bodycinfo_item.data_offset,
        ));
    }

    let data_start = find_tag0_section_offset(blob, "DATA")?;
    let base = data_start + bodycinfo_item.data_offset;
    let mut patched = blob.to_vec();
    write_u32_le(&mut patched, base + 8, flags);
    write_u32_le(&mut patched, base + 16, filter);
    write_u32_le(&mut patched, base + 40, motion);
    Ok(patched)
}

/// A vanilla Starfield character-controller `bhkPhysicsSystem` blob (one `hknpCapsuleShape` body) with the capsule
/// moved to the segment `a`-`b` of `radius` (metres). Every other byte stays the template's.
pub fn starfield_capsule_from_template(template: &[u8], a: [f32; 3], b: [f32; 3], radius: f32) -> Result<Vec<u8>, String> {
    let tagfile = havok_native::hkx::parse_tagfile(template).map_err(|error| format!("capsule template: {error}"))?;
    let registry = &tagfile.type_registry;
    let type_name = |id: usize| registry.types.get(id).map_or("", |t| t.name.as_str());
    let field_offset = |mut id: usize, name: &str| {
        while let Some(t) = registry.types.get(id) {
            if let Some(field) = t.fields.iter().find(|f| f.name == name) {
                return Some(field.offset);
            }
            if t.parent_id == 0 || t.parent_id == id {
                break;
            }
            id = t.parent_id;
        }
        None
    };
    let capsules: Vec<_> = tagfile.items.iter().filter(|item| type_name(item.type_id) == "hknpCapsuleShape").collect();
    let [capsule] = capsules[..] else {
        return Err(format!("capsule template has {} hknpCapsuleShape items, expected 1", capsules.len()));
    };
    let radius_at = field_offset(capsule.type_id, "convexRadius").ok_or("hknpCapsuleShape has no convexRadius field")?;
    // The hull's two vertices are the next 2-element array after the shape.
    let vertices = tagfile
        .items
        .iter()
        .filter(|item| item.count == 2 && item.offset > capsule.offset)
        .min_by_key(|item| item.offset)
        .ok_or("capsule template has no 2-vertex hull array")?;
    let data = tagfile.section("DATA").ok_or("capsule template has no DATA section")?.content_offset;
    let mut out = template.to_vec();
    let read = |at: usize| out.get(at..at + 4).map(|b| f32::from_le_bytes(b.try_into().unwrap()));
    let (v0, v1, base) = (data + vertices.offset, data + vertices.offset + 12, data + capsule.offset + radius_at);
    // Guard: a capsule's end vertices share x and z; anything else means the offsets are wrong.
    match (read(v0), read(v0 + 8), read(v1), read(v1 + 8), read(base)) {
        (Some(x0), Some(z0), Some(x1), Some(z1), Some(r)) if x0 == x1 && z0 == z1 && r > 0.0 => {}
        found => return Err(format!("capsule template layout guard failed: {found:?}")),
    }
    for (at, value) in [(base, radius)].into_iter().chain((0..3).map(|i| (v0 + 4 * i, a[i]))).chain((0..3).map(|i| (v1 + 4 * i, b[i]))) {
        out[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    Ok(out)
}

fn write_u32_le(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Minimal TAG0 section walker mirroring `havok_native`'s private `collision::payload::walk_sections`: locates the
/// absolute byte offset of a leaf section's content by tag name.
fn find_tag0_section_offset(blob: &[u8], target_tag: &str) -> Result<usize, String> {
    fn walk(data: &[u8], offset: usize, end: usize, target: &str) -> Result<Option<usize>, String> {
        let mut pos = offset;
        while pos < end {
            if pos + 8 > end {
                break;
            }
            let raw = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap());
            let type_byte = ((raw >> 24) & 0xFF) as u8;
            let size = (raw & 0x00FF_FFFF) as usize;
            if size < 8 || pos + size > end {
                return Err(format!("invalid TAG0 section at offset {pos}: size={size}"));
            }
            let tag = std::str::from_utf8(&data[pos + 4..pos + 8])
                .map_err(|_| "TAG0 section tag is not valid UTF-8".to_string())?;
            let content_start = pos + 8;
            let content_end = pos + size;
            if tag == target {
                return Ok(Some(content_start));
            }
            let is_leaf = (type_byte & 0x40) != 0;
            if !is_leaf {
                if let Some(found) = walk(data, content_start, content_end, target)? {
                    return Ok(Some(found));
                }
            }
            pos += size;
        }
        Ok(None)
    }

    walk(blob, 0, blob.len(), target_tag)?
        .ok_or_else(|| format!("TAG0 blob missing {target_tag} section"))
}

fn inflated_aabb_corners(verts: &[[f32; 3]]) -> Vec<[f32; 3]> {
    let mut center = [0.0f32; 3];
    let mut half_extents = [0.0f32; 3];
    for axis in 0..3 {
        let (lo, hi) = verts.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), v| (lo.min(v[axis]), hi.max(v[axis])));
        center[axis] = (lo + hi) * 0.5;
        half_extents[axis] = ((hi - lo) * 0.5).max(DEGENERATE_MIN_EXTENT * 0.5);
    }
    box_corners(center, half_extents, [0.0, 0.0, 0.0, 1.0])
}

fn box_corners(center: [f32; 3], half_extents: [f32; 3], rotation: [f32; 4]) -> Vec<[f32; 3]> {
    let signs = [-1.0f32, 1.0f32];
    let mut corners = Vec::with_capacity(8);
    for &sx in &signs {
        for &sy in &signs {
            for &sz in &signs {
                let local = [
                    sx * half_extents[0],
                    sy * half_extents[1],
                    sz * half_extents[2],
                ];
                let rotated = rotate_vector(local, rotation);
                corners.push([
                    center[0] + rotated[0],
                    center[1] + rotated[1],
                    center[2] + rotated[2],
                ]);
            }
        }
    }
    corners
}

fn rotate_vector(v: [f32; 3], q: [f32; 4]) -> [f32; 3] {
    let [qx, qy, qz, qw] = q;
    let uv = [
        qy * v[2] - qz * v[1],
        qz * v[0] - qx * v[2],
        qx * v[1] - qy * v[0],
    ];
    let uuv = [
        qy * uv[2] - qz * uv[1],
        qz * uv[0] - qx * uv[2],
        qx * uv[1] - qy * uv[0],
    ];
    [
        v[0] + 2.0 * (qw * uv[0] + uuv[0]),
        v[1] + 2.0 * (qw * uv[1] + uuv[1]),
        v[2] + 2.0 * (qw * uv[2] + uuv[2]),
    ]
}

fn aabb_fallback_from_render_geometry(nif: &NifFile) -> Option<CollisionPrim> {
    let mut mins = [f32::INFINITY; 3];
    let mut maxs = [f32::NEG_INFINITY; 3];
    let mut found = false;

    for block in &nif.blocks {
        if !matches!(
            block.type_name.as_str(),
            "BSTriShape" | "BSSubIndexTriShape" | "BSMeshLODTriShape"
        ) {
            continue;
        }
        let Some(NifValue::Array(entries)) = block.get_field("Vertex Data") else {
            continue;
        };
        for entry in entries {
            let NifValue::Struct(fields) = entry else {
                continue;
            };
            let Some(position) = vec3_value(fields.get("Vertex")) else {
                continue;
            };
            for axis in 0..3 {
                mins[axis] = mins[axis].min(position[axis]);
                maxs[axis] = maxs[axis].max(position[axis]);
            }
            found = true;
        }
    }

    if !found {
        return None;
    }

    let converted = nif_vertices_to_havok(&[mins, maxs]);
    let (havok_mins, havok_maxs) = (converted[0], converted[1]);

    let mut center = [0.0f32; 3];
    let mut half_extents = [0.0f32; 3];
    for axis in 0..3 {
        center[axis] = (havok_mins[axis] + havok_maxs[axis]) * 0.5;
        let half = (havok_maxs[axis] - havok_mins[axis]) * 0.5;
        half_extents[axis] = half.max(DEGENERATE_MIN_EXTENT * 0.5);
    }

    Some(CollisionPrim::Box {
        center,
        half_extents,
        rotation: [0.0, 0.0, 0.0, 1.0],
    })
}

/// Reads a NIF `Vec3`-shaped field: the compact `NifValue::Vec3` or the `Struct{"x", "y", "z"}` the schema-driven
/// reader produces.
fn vec3_value(value: Option<&NifValue>) -> Option<[f32; 3]> {
    match value? {
        NifValue::Vec3(value) => Some(*value),
        NifValue::Struct(fields) => Some([
            value_f64(fields.get("x")).unwrap_or(0.0) as f32,
            value_f64(fields.get("y")).unwrap_or(0.0) as f32,
            value_f64(fields.get("z")).unwrap_or(0.0) as f32,
        ]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;

    use crate::fo76_collision::HAVOK_SCALE;

    use super::*;

    fn vertex_data(vertex: [f32; 3]) -> NifValue {
        let mut data = IndexMap::new();
        data.insert("Vertex".to_string(), NifValue::Vec3(vertex));
        data.insert("Unused W".to_string(), NifValue::UInt(0));
        data.insert("UV".to_string(), tex_coord([0.0, 0.0]));
        data.insert("Normal".to_string(), NifValue::Vec3([0.0, 0.0, 1.0]));
        data.insert("Bitangent Y".to_string(), NifValue::Float(0.0));
        NifValue::Struct(data)
    }

    fn tex_coord(uv: [f32; 2]) -> NifValue {
        let mut data = IndexMap::new();
        data.insert("u".to_string(), NifValue::Float(uv[0] as f64));
        data.insert("v".to_string(), NifValue::Float(uv[1] as f64));
        NifValue::Struct(data)
    }

    fn triangle(v1: i64, v2: i64, v3: i64) -> NifValue {
        let mut data = IndexMap::new();
        data.insert("v1".to_string(), NifValue::Int(v1));
        data.insert("v2".to_string(), NifValue::Int(v2));
        data.insert("v3".to_string(), NifValue::Int(v3));
        NifValue::Struct(data)
    }

    fn fo4_fixture_nif_bytes(vertices: &[[f32; 3]], physics_binary: Option<Vec<u8>>) -> Vec<u8> {
        let mut nif = NifFile::new("fo4");

        let mut fields = IndexMap::new();
        fields.insert("Name".to_string(), NifValue::String("Fixture".to_string()));
        fields.insert("Num Extra Data List".to_string(), NifValue::UInt(0));
        fields.insert("Extra Data List".to_string(), NifValue::Array(Vec::new()));
        fields.insert("Controller".to_string(), NifValue::Ref(-1));
        fields.insert("Flags".to_string(), NifValue::UInt(14));
        fields.insert("Translation".to_string(), NifValue::Vec3([0.0, 0.0, 0.0]));
        fields.insert(
            "Rotation".to_string(),
            NifValue::Matrix33([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]),
        );
        fields.insert("Scale".to_string(), NifValue::Float(1.0));
        fields.insert("Collision Object".to_string(), NifValue::Ref(-1));
        fields.insert(
            "Bounding Sphere".to_string(),
            NifValue::Struct(IndexMap::new()),
        );
        fields.insert("Skin".to_string(), NifValue::Ref(-1));
        fields.insert("Shader Property".to_string(), NifValue::Ref(-1));
        fields.insert("Alpha Property".to_string(), NifValue::Ref(-1));
        fields.insert(
            "Vertex Desc".to_string(),
            NifValue::Int(193_514_046_685_700),
        );
        fields.insert(
            "Vertex Data".to_string(),
            NifValue::Array(vertices.iter().map(|v| vertex_data(*v)).collect()),
        );
        fields.insert(
            "Num Vertices".to_string(),
            NifValue::UInt(vertices.len() as u64),
        );
        fields.insert(
            "Triangles".to_string(),
            NifValue::Array(vec![triangle(0, 1, 2)]),
        );
        fields.insert("Num Triangles".to_string(), NifValue::UInt(1));
        fields.insert("Data Size".to_string(), NifValue::UInt(0));

        let shape_id = nif.add_block("BSTriShape", Some(fields));

        if let Some(binary) = physics_binary {
            let mut physics_fields = IndexMap::new();
            physics_fields.insert(
                "Binary Data".to_string(),
                crate::cloth::bytes_to_byte_array(&binary),
            );
            nif.add_block("bhkPhysicsSystem", Some(physics_fields));
        }

        let root = nif.blocks.get_mut(0).expect("root block");
        root.set_field("Num Children", NifValue::UInt(1));
        root.set_field(
            "Children",
            NifValue::Array(vec![NifValue::Ref(shape_id as i32)]),
        );

        nif.to_bytes().expect("write fixture NIF")
    }

    /// Decodes the `hknpConvexHull::Face` array directly from the ITEM table by fixed emission order, bypassing
    /// `parse_tagged_collision`'s unreliable byte-size classifier. A convex hull blob's geometry items (`kind == 0x20`,
    /// `count > 1`) appear as vertices, planes, faces, indices, edges, per-vertex first-edge: faces is the third.
    fn decode_faces_directly(
        blob: &[u8],
        data_start: usize,
        parsed: &havok_native::collision::ParsedCollision,
    ) -> Vec<(u16, u8, u8)> {
        let mut geometry_items: Vec<_> = parsed
            .items
            .iter()
            .filter(|item| item.kind == 0x20 && item.count > 1)
            .collect();
        geometry_items.sort_by_key(|item| item.data_offset);
        assert_eq!(
            geometry_items.len(),
            6,
            "expected exactly 6 geometry arrays (vertices/planes/faces/indices/edges/vertex-edges), got {geometry_items:?}"
        );
        let faces_item = geometry_items[2];
        (0..faces_item.count)
            .map(|j| {
                let off = data_start + faces_item.data_offset + j * 4;
                let first_idx = u16::from_le_bytes(blob[off..off + 2].try_into().unwrap());
                (first_idx, blob[off + 2], blob[off + 3])
            })
            .collect()
    }

    /// A structurally real TAG0 blob whose magic bytes are then zeroed: every TAG0/packfile parser bails out cleanly at
    /// format detection, so this reaches the "nothing decoded" fallback without an out-of-bounds panic.
    fn unparseable_collision_blob() -> Vec<u8> {
        let verts = box_corners([0.0, 0.0, 0.0], [0.5, 0.5, 0.5], [0.0, 0.0, 0.0, 1.0]);
        let mut blob = havok_native::api::starfield_convex_collision_blob(&verts, 0.5, 0.3, 1, 0.0)
            .expect("build reference blob for corruption");
        blob[0..8].fill(0);
        blob
    }

    #[test]
    fn eight_vert_box_hull_topology_and_patched_layer() {
        let prim = CollisionPrim::Box {
            center: [0.0, 0.0, 0.0],
            half_extents: [0.5, 0.5, 0.5],
            rotation: [0.0, 0.0, 0.0, 1.0],
        };
        let out = emit_starfield_collision(&[prim])
            .expect("emit must not error")
            .expect("non-empty prims must produce Some");

        let blob = &out.physics_system_binary_data;

        // Assert on the TAG0 container directly: the summary and preview readers both fail on vanilla blobs.
        assert_eq!(&blob[4..8], b"TAG0", "TAG0 magic");
        let sdkv_start = find_tag0_section_offset(blob, "SDKV").expect("SDKV section");
        assert_eq!(&blob[sdkv_start..sdkv_start + 8], b"20190200", "SDKV");

        let parsed =
            havok_native::collision::parse_tagged_collision(blob).expect("parse TAG0 blob");
        let data_start = find_tag0_section_offset(blob, "DATA").expect("DATA section");
        assert_eq!(parsed.vertices.len(), 8, "hull vertices");
        assert_eq!(parsed.planes.len(), 6, "hull planes");
        // `parsed.faces` is unreliable here: `parse_tagged_collision` infers an item's length from the next item's offset,
        // which includes alignment padding. A 6-element (u16,u8,u8) face array inflates from 24 to 32 bytes, outside the
        // parser's `4.0 +/- 0.5` tolerance, so the item is dropped. Decode it from the ITEM table instead.
        let faces = decode_faces_directly(blob, data_start, &parsed);
        assert_eq!(faces.len(), 6, "hull faces");
        assert_eq!(parsed.indices.len(), 24, "hull face-index list");
        assert_eq!(parsed.edges.len(), 24, "hull edges");
        assert_eq!(parsed.vertex_edges.len(), 8, "hull per-vertex first-edge");

        let bodycinfo = parsed
            .items
            .iter()
            .find(|item| item.kind == 0x20 && item.type_idx == 9)
            .expect("bodyCinfo item");
        assert_eq!(bodycinfo.data_offset, STATIC_BODYCINFO_DATA_OFFSET);

        let base = data_start + bodycinfo.data_offset;
        let layer = u32::from_le_bytes(blob[base + 16..base + 20].try_into().unwrap());
        let motion = u32::from_le_bytes(blob[base + 40..base + 44].try_into().unwrap());
        assert_eq!(layer, 1, "collision layer must be STATIC after patch");
        assert_eq!(motion, 0, "motionPropertiesId must be static after patch");

        assert_eq!(out.bsx_flags_value, 2);
        assert_eq!(out.collision_object_flags, 0x80);
        assert_eq!(out.body_id, 0);
    }

    #[test]
    fn guard_trips_on_doctored_bodycinfo_offset() {
        let verts = box_corners([0.0, 0.0, 0.0], [0.5, 0.5, 0.5], [0.0, 0.0, 0.0, 1.0]);
        let blob = havok_native::api::starfield_convex_collision_blob(&verts, 0.5, 0.3, 1, 0.0)
            .expect("build blob");

        let parsed = havok_native::collision::parse_tagged_collision(&blob).expect("parse");
        let bodycinfo = parsed
            .items
            .iter()
            .find(|item| item.kind == 0x20 && item.type_idx == 9)
            .expect("bodyCinfo item");
        assert_eq!(
            bodycinfo.data_offset, STATIC_BODYCINFO_DATA_OFFSET,
            "precondition: donor layout unchanged"
        );

        let item_start = find_tag0_section_offset(&blob, "ITEM").expect("ITEM section");
        let record_offset = item_start + bodycinfo.index * 12;

        let mut doctored = blob.clone();
        doctored[record_offset + 4..record_offset + 8].copy_from_slice(&999u32.to_le_bytes());

        let error =
            patch_body(&doctored, STATIC_BODY).expect_err("guard must reject an item not at offset 304");
        assert!(
            error.contains("304"),
            "error should cite the expected offset: {error}"
        );
        assert!(
            error.contains("999"),
            "error should cite the actual (doctored) offset: {error}"
        );
    }

    #[test]
    fn animated_and_static_bodies_read_back_as_vanilla() {
        use havok_native::hkx::types::HkxValue;
        let body = |out: StarfieldCollisionOut| -> Vec<(String, i64)> {
            let hkx = havok_native::hkx::HkxFile::read(&out.physics_system_binary_data).expect("blob reads");
            let system = hkx.objects().iter().find(|o| o.class_name == "hknpPhysicsSystemData").expect("system");
            let Some(HkxValue::Array(bodies)) = system.members.iter().rev().find(|m| m.name == "bodyCinfos").map(|m| &m.value) else { panic!("bodyCinfos") };
            let members = bodies[0].as_object_members().expect("body");
            ["flags", "collisionFilterInfo", "motionType"]
                .iter()
                .map(|key| {
                    let value = match members.iter().rev().find(|m| m.name == *key).map(|m| &m.value) {
                        Some(HkxValue::U8(v)) => i64::from(*v),
                        Some(HkxValue::U16(v)) => i64::from(*v),
                        Some(HkxValue::U32(v)) => i64::from(*v),
                        Some(HkxValue::I32(v)) => i64::from(*v),
                        other => panic!("{key}: {other:?}"),
                    };
                    (key.to_string(), value)
                })
                .collect()
        };
        let prim = CollisionPrim::Box { center: [0.0; 3], half_extents: [0.5; 3], rotation: [0.0, 0.0, 0.0, 1.0] };
        let fields = |values: [i64; 3]| ["flags", "collisionFilterInfo", "motionType"].iter().map(|k| k.to_string()).zip(values).collect::<Vec<_>>();
        let door = body(emit_starfield_animated_collision(std::slice::from_ref(&prim)).unwrap().unwrap());
        assert_eq!(door, fields([4, 2, 1]));
        let wall = body(emit_starfield_collision(&[prim]).unwrap().unwrap());
        assert_eq!(wall, fields([0, 1, 0]));
    }

    #[test]
    fn unparseable_fo4_collision_falls_back_to_render_aabb() {
        // FO4 render-space unit cube: 0..HAVOK_SCALE on every axis -> 0..1 m.
        let vertices = [
            [0.0, 0.0, 0.0],
            [HAVOK_SCALE, 0.0, 0.0],
            [0.0, HAVOK_SCALE, 0.0],
            [0.0, 0.0, HAVOK_SCALE],
        ];
        let nif_bytes = fo4_fixture_nif_bytes(&vertices, Some(unparseable_collision_blob()));

        let prims = extract_fo4_collision_prims(&nif_bytes).expect("extract");
        assert_eq!(prims.len(), 1);
        match &prims[0] {
            CollisionPrim::Box {
                center,
                half_extents,
                ..
            } => {
                for axis in 0..3 {
                    assert!(
                        (half_extents[axis] - 0.5).abs() < 1e-3,
                        "axis {axis} half-extent: {half_extents:?}"
                    );
                    assert!(
                        (center[axis] - 0.5).abs() < 1e-3,
                        "axis {axis} center: {center:?}"
                    );
                }
            }
            other => panic!("expected AABB Box fallback, got {other:?}"),
        }
    }

    #[test]
    fn degenerate_flat_axis_is_inflated() {
        let z = 5.0 * HAVOK_SCALE;
        let vertices = [
            [0.0, 0.0, z],
            [HAVOK_SCALE, 0.0, z],
            [0.0, HAVOK_SCALE, z],
            [HAVOK_SCALE, HAVOK_SCALE, z],
        ];
        let nif_bytes = fo4_fixture_nif_bytes(&vertices, Some(unparseable_collision_blob()));

        let prims = extract_fo4_collision_prims(&nif_bytes).expect("extract");
        assert_eq!(prims.len(), 1);
        let CollisionPrim::Box { half_extents, .. } = &prims[0] else {
            panic!("expected AABB Box fallback");
        };
        assert!(
            (half_extents[2] - DEGENERATE_MIN_EXTENT * 0.5).abs() < 1e-6,
            "flat Z axis must be inflated to the minimum extent, got {}",
            half_extents[2]
        );
        assert!((half_extents[0] - 0.5).abs() < 1e-3);
        assert!((half_extents[1] - 0.5).abs() < 1e-3);

        // The point of the inflation: hull computation must not error on the resulting box.
        let emitted =
            emit_starfield_collision(&prims).expect("emit must not error on inflated box");
        assert!(emitted.is_some());
    }

    #[test]
    fn fo4_compressed_mesh_becomes_a_starfield_compressed_mesh() {
        use havok_native::collision::starfield_compressed_mesh::validate_starfield_compressed_mesh;
        // A 2 m x 1 m L of two walls, in metres (FO4 collision space).
        let verts = [[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [2.0, 0.0, 3.0], [0.0, 0.0, 3.0], [2.0, 1.0, 0.0], [2.0, 1.0, 3.0]];
        let tris = [[0, 1, 2], [0, 2, 3], [1, 4, 5], [1, 5, 2]];
        let fo4_blob = havok_native::api::fo4_compressed_mesh_collision_blob(&verts, &tris, 0.5, 0.3, 1, 0.0, None).unwrap();
        let render: Vec<[f32; 3]> = verts.iter().map(|v| v.map(|c| c * HAVOK_SCALE)).collect();
        let prims = extract_fo4_collision_prims(&fo4_fixture_nif_bytes(&render, Some(fo4_blob))).unwrap();
        let [CollisionPrim::Mesh { triangles, .. }] = &prims[..] else { panic!("expected one mesh prim, got {prims:?}") };
        assert_eq!(triangles.len(), 4);

        let hull = CollisionPrim::ConvexHull { verts: box_corners([5.0, 5.0, 0.5], [0.5; 3], [0.0, 0.0, 0.0, 1.0]) };
        let mixed = [prims[0].clone(), hull];
        for (out, body) in [(emit_starfield_collision(&mixed), STATIC_BODY), (emit_starfield_animated_collision(&mixed), ANIMSTATIC_BODY)] {
            let blob = out.unwrap().unwrap().physics_system_binary_data;
            let summary = validate_starfield_compressed_mesh(&blob).unwrap();
            assert_eq!(summary.triangles, 4 + 12, "walls plus the triangulated box");
            assert!((summary.max[0] - 5.5).abs() < 1e-3 && summary.min[1].abs() < 1e-3);
            let tag = havok_native::hkx::tag0_rewrite::Tag0::parse(&blob).unwrap();
            let bodies = tag.items.iter().find(|i| tag.type_name(i.type_id) == "hknpPhysicsSystemData::bodyCinfoWithAttachment").unwrap();
            let u32_at = |o: usize| u32::from_le_bytes(bodies.data[o..o + 4].try_into().unwrap());
            assert_eq!((u32_at(8), u32_at(16), u32::from(bodies.data[40])), body);
        }
        let weapon = emit_starfield_weapon_collision(&mixed).unwrap().unwrap().physics_system_binary_data;
        assert!(validate_starfield_compressed_mesh(&weapon).is_err());
    }
}

#[cfg(test)]
mod ragdoll_blob_tests {
    use crate::model::NifFile;
    use havok_native::hkx::tag0_rewrite::Tag0;

    /// Every vanilla Starfield `skeleton_ref.nif` ragdoll (and skeleton physics) blob through the
    /// TAG0 rewriter unchanged is byte-identical; growing an array item keeps the file parseable.
    #[test]
    #[ignore = "needs extracted/starfield"]
    fn vanilla_ragdoll_blobs_rewrite_byte_identical() {
        let actors = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../extracted/starfield/meshes/actors"));
        let (mut blobs, mut files) = (0, 0);
        for actor in std::fs::read_dir(actors).unwrap().flatten() {
            for name in ["skeleton_ref.nif", "skeleton.nif"] {
                let path = actor.path().join("characterassets").join(name);
                let Ok(bytes) = source_vfs::read(&path) else { continue };
                let nif = NifFile::from_bytes(&bytes, None).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                files += 1;
                for block in nif.blocks.iter().filter(|b| matches!(b.type_name.as_str(), "bhkRagdollSystem" | "bhkPhysicsSystem")) {
                    let Some(data) = block.fields.get("Binary Data") else { continue };
                    let blob = crate::cloth::byte_array_to_bytes(data).unwrap();
                    let doc = Tag0::parse(&blob).unwrap_or_else(|e| panic!("{} {}: {e}", path.display(), block.type_name));
                    let out = doc.write().unwrap();
                    assert!(out == blob, "{} {}: rewrite differs ({} vs {} bytes)", path.display(), block.type_name, out.len(), blob.len());
                    if block.type_name == "bhkRagdollSystem" {
                        let mut grown = doc.clone();
                        let at = grown.items.iter().position(|i| i.head >> 4 == 2 && i.count > 1).unwrap();
                        let elem = grown.items[at].data.len() / grown.items[at].count;
                        let copy = grown.items[at].data[..elem].to_vec();
                        grown.items[at].data.extend_from_slice(&copy);
                        grown.items[at].count += 1;
                        let reparsed = Tag0::parse(&grown.write().unwrap()).unwrap();
                        assert_eq!(reparsed.items.len(), doc.items.len());
                        assert_eq!(reparsed.items[at].count, doc.items[at].count + 1);
                        assert_eq!(reparsed.patches, doc.patches, "pointer sites follow their items");
                    }
                    blobs += 1;
                }
            }
        }
        println!("{blobs} blobs in {files} files rewritten byte-identical");
        assert!(blobs > 20);
    }
}

#[cfg(test)]
mod compressed_mesh_corpus_tests {
    use std::path::{Path, PathBuf};

    use havok_native::collision::MultiBodyShape;
    use havok_native::collision::compressed_mesh::compressed_triangle_is_safe;
    use havok_native::collision::starfield_compressed_mesh::{build_starfield_compressed_mesh, validate_starfield_compressed_mesh};

    use super::*;

    fn nifs_under(root: &Path) -> Vec<PathBuf> {
        let (mut files, mut dirs) = (Vec::new(), vec![root.to_path_buf()]);
        while let Some(dir) = dirs.pop() {
            for path in std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()) {
                if source_vfs::is_dir(&path) {
                    if !path.file_name().is_some_and(|n| n.eq_ignore_ascii_case("precombined")) {
                        dirs.push(path);
                    }
                } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("nif")) {
                    files.push(path);
                }
            }
        }
        files.sort();
        files
    }

    fn physics_blobs(nif: &NifFile) -> Vec<Vec<u8>> {
        nif.blocks
            .iter()
            .filter(|b| b.type_name == "bhkPhysicsSystem")
            .filter_map(|b| crate::cloth::byte_array_to_bytes(b.get_field("Binary Data")?).ok())
            .collect()
    }

    fn step() -> usize {
        std::env::var("B21_SF_MESH_STEP").ok().and_then(|s| s.parse().ok()).unwrap_or(10)
    }

    fn corpus() -> PathBuf {
        PathBuf::from(std::env::var_os("B21_SF_SKIN_CORPUS").expect("B21_SF_SKIN_CORPUS"))
    }

    /// Vanilla compressed meshes hold the invariants our validator checks, and rebuilding each from its own decoded
    /// triangles holds them too, with the same triangles (less those too small for Havok) and bounds.
    #[test]
    #[ignore = "set B21_SF_SKIN_CORPUS to the repo root holding extracted/starfield"]
    fn vanilla_starfield_compressed_meshes_validate_and_rebuild() {
        let (mut blobs, mut shapes, mut source_tris, mut rebuilt_tris) = (0, 0, 0, 0);
        for path in nifs_under(&corpus().join("extracted/starfield/meshes/architecture")).iter().step_by(step()) {
            let Ok(nif) = NifFile::load(path) else { continue };
            for blob in physics_blobs(&nif) {
                if !blob.windows(23).any(|w| w == b"hknpCompressedMeshShape") {
                    continue;
                }
                validate_starfield_compressed_mesh(&blob).unwrap_or_else(|e| panic!("vanilla {}: {e}", path.display()));
                blobs += 1;
                let Ok(decoded) = havok_native::collision::direct_starfield::decode_starfield_collision(&blob) else { continue };
                for shape in decoded {
                    let MultiBodyShape::CompressedMesh { vertices, triangles } = shape else { continue };
                    let safe = triangles.iter().filter(|t| compressed_triangle_is_safe(&vertices, t)).count();
                    let rebuilt = build_starfield_compressed_mesh(&vertices, &triangles, (0, 1, 0)).unwrap_or_else(|e| panic!("rebuild {}: {e}", path.display()));
                    let summary = validate_starfield_compressed_mesh(&rebuilt).unwrap();
                    assert!(summary.triangles <= safe && summary.triangles * 100 >= safe * 90, "{}: {} of {safe} triangles", path.display(), summary.triangles);
                    let (lo, hi) = vertices.iter().fold(([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]), |(lo, hi), v| ([0, 1, 2].map(|a| lo[a].min(v[a])), [0, 1, 2].map(|a| hi[a].max(v[a]))));
                    for axis in 0..3 {
                        let step = (hi[axis] - lo[axis]) / 1023.0 + 1e-3;
                        assert!(summary.min[axis] >= lo[axis] - step && summary.max[axis] <= hi[axis] + step, "{}: bounds {summary:?} vs {lo:?}..{hi:?}", path.display());
                    }
                    shapes += 1;
                    source_tris += triangles.len();
                    rebuilt_tris += summary.triangles;
                }
            }
        }
        println!("{blobs} vanilla blobs valid; {shapes} shapes rebuilt, {rebuilt_tris} of {source_tris} triangles kept");
        assert!(blobs > 100 && shapes > 100 && rebuilt_tris * 1000 >= source_tris * 995);
    }

}


#[cfg(test)]
mod output_tests {
    use super::*;

    fn blob(o: Result<Option<StarfieldCollisionOut>, String>) -> Vec<u8> {
        o.unwrap().unwrap().physics_system_binary_data
    }

    fn fnv1a(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xCBF2_9CE4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01B3))
    }

    fn cloud(n: usize, seed: u32, extent: [f32; 3]) -> Vec<[f32; 3]> {
        let mut s = seed;
        let mut next = || {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (s >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
        };
        (0..n).map(|_| [next() * extent[0], next() * extent[1], next() * extent[2]]).collect()
    }

    fn grid(n: usize, size: f32) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        let mut verts = Vec::new();
        for y in 0..=n {
            for x in 0..=n {
                let (fx, fy) = (x as f32 / n as f32 * size, y as f32 / n as f32 * size);
                verts.push([fx, fy, (fx * 0.7).sin() * 0.5 + (fy * 0.3).cos() * 0.25]);
            }
        }
        let mut tris = Vec::new();
        let w = n as u32 + 1;
        for y in 0..n as u32 {
            for x in 0..n as u32 {
                let i = y * w + x;
                tris.push([i, i + 1, i + w + 1]);
                tris.push([i, i + w + 1, i + w]);
            }
        }
        (verts, tris)
    }

    fn bx() -> CollisionPrim {
        CollisionPrim::Box { center: [0.1, 0.2, 0.3], half_extents: [0.5, 0.25, 1.0], rotation: [0.0, 0.0, 0.382_683_43, 0.923_879_5] }
    }

    fn hull(verts: Vec<[f32; 3]>) -> CollisionPrim {
        CollisionPrim::ConvexHull { verts }
    }

    fn mesh((verts, triangles): (Vec<[f32; 3]>, Vec<[u32; 3]>)) -> CollisionPrim {
        CollisionPrim::Mesh { verts, triangles }
    }

    /// Hashes of what BACUP writes for these inputs: a changed byte of converted Starfield collision fails here.
    #[test]
    fn converted_collision_bytes_are_unchanged() {
        let (verts, tris) = grid(100, 120.0);
        let cases = [
            ("box static", blob(emit_starfield_collision(&[bx()])), 0x9253_0c26_ff4f_6246),
            ("box animated", blob(emit_starfield_animated_collision(&[bx()])), 0xfb59_9cec_5436_db88),
            ("box weapon", blob(emit_starfield_weapon_collision(&[bx()])), 0x0355_9c6b_afcd_4fea),
            ("icosahedron static", blob(emit_starfield_collision(&[hull(havok_native::test_support::icosahedron())])), 0x6ab2_4723_526c_4032),
            ("cloud static", blob(emit_starfield_collision(&[hull(cloud(200, 7, [0.6, 0.1, 0.25]))])), 0x05b0_44f3_ebce_4ddb),
            ("cloud weapon", blob(emit_starfield_weapon_collision(&[hull(cloud(300, 11, [0.8, 0.05, 0.2]))])), 0xfe80_2fa5_a7a3_09b8),
            ("hull and box weapon", blob(emit_starfield_weapon_collision(&[hull(cloud(40, 3, [0.3, 0.3, 0.3])), bx()])), 0x94fa_8289_3a19_0963),
            ("cloud animated", blob(emit_starfield_animated_collision(&[hull(cloud(150, 5, [1.0, 2.0, 0.1]))])), 0xe9ae_bc0f_f923_0d2a),
            ("flat hull static", blob(emit_starfield_collision(&[hull(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [1.0, 1.0, 0.0]])])), 0x61b1_f212_1c24_3b67),
            ("small mesh static", blob(emit_starfield_collision(&[mesh(grid(4, 2.0))])), 0x06c8_3590_6794_845f),
            ("large mesh static", blob(emit_starfield_collision(&[mesh(grid(60, 40.0))])), 0x7058_c518_4249_960d),
            ("large mesh animated", blob(emit_starfield_animated_collision(&[mesh(grid(30, 12.0))])), 0xe31d_4c4b_4627_ea07),
            ("mixed static", blob(emit_starfield_collision(&[mesh(grid(8, 4.0)), bx(), hull(havok_native::test_support::icosahedron())])), 0xfa10_844c_c623_eea3),
            ("mixed weapon", blob(emit_starfield_weapon_collision(&[mesh(grid(8, 4.0)), bx()])), 0x0355_9c6b_afcd_4fea),
            ("huge mesh", havok_native::collision::starfield_compressed_mesh::build_starfield_compressed_mesh(&verts, &tris, (0, 1, 0)).unwrap(), 0xa2b5_f702_0198_caf4),
            ("wide cloud", havok_native::api::starfield_convex_collision_blob(&cloud(500, 13, [2.0, 1.0, 0.5]), 0.5, 0.3, 1, 0.0).unwrap(), 0x9704_c233_3c6a_a55b),
        ];
        let changed: Vec<String> = cases.iter().filter(|(_, b, h)| fnv1a(b) != *h).map(|(n, b, _)| format!("{n}: {:#018x}", fnv1a(b))).collect();
        assert!(changed.is_empty(), "{changed:?}");
    }
}
