//! Starfield `hknpCompressedMeshShape` collision (Havok 2019 TAG0) built from a triangle soup in metres, on a
//! one-section template blob through the TAG0 rewriter. Layout, as vanilla Starfield compressed meshes have it:
//! - Sections of at most 255 packed 11-11-10 vertices and 128 primitives (the FO4 split and quantisation); no shared
//!   21-21-22 vertices are written (vanilla uses them, they are optional).
//! - `meshTree.nodes`: Aabb5 master tree over the sections (`2n-1` nodes, `Section::leafIndex` = the section's leaf
//!   node); each section an Aabb4 tree over its primitives (`2n-1` nodes).
//! - Shape key = `section << 8 | primitive << 1 | triangle`; `numPrimitiveKeys` = triangle count,
//!   `maxKeyValue` = the largest key, `bitsPerKey` = bit length of `maxKeyValue + 1`.
//! - `simdTree` (`hasSimdTree` = 1, `isCompact` = 1): 4-wide BVH, node 0 empty, root 1 always internal, a node's
//!   children allocated together; leaf lanes hold primitive keys (triangle bit 0) with the quad's decoded AABB, empty
//!   leaf lanes 0xFFFFFFFF, empty internal lanes 0, empty lanes inverted bounds.
//! - `primitiveStoresIsFlatConvex` = 0xFF, connectivity empty, `triangleIsInterior` all clear.

use super::compressed_mesh::{
    CmAabb, build_master_tree_nodes, compressed_triangle_is_safe, encode_local_compressed_mesh_sections,
};
use crate::error::{HavokError, HavokResult};
use crate::hkx::tag0_rewrite::{Tag0, Tag0Item};

const COMPRESSED_MESH_SHAPE_FLAGS: u16 = 0x4;
const COMPRESSED_MESH_TYPE: u8 = 8;
const COMPOSITE_DISPATCH: u8 = 3;
// One vanilla static's material and shape material id, used for every converted compressed mesh.
const FRICTION: f32 = 0.5;
const RESTITUTION: f32 = 0.4;
const SHAPE_USER_DATA: u64 = 0x18D5_24E1;

/// One STATIC body with a single-section `hknpCompressedMeshShape` and no shape properties; the
/// builder replaces every mesh array.
fn template() -> &'static [u8] {
    use super::starfield_types::{Object, StarfieldFile, body, material, write_file};
    static TEMPLATE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let objects = [
            Object::new("hknpPhysicsSystemData").ptr("materials", 2).ptr("bodyCinfos", 3).set("microStepMultiplier", &[1]),
            material(FRICTION, RESTITUTION),
            body((0, 1, 0)).ptr("shape", 4),
            Object::new("hknpCompressedMeshShape")
                .set("flags", &COMPRESSED_MESH_SHAPE_FLAGS.to_le_bytes())
                .set("type", &[COMPRESSED_MESH_TYPE])
                .set("dispatchType", &[COMPOSITE_DISPATCH])
                .set("userData", &SHAPE_USER_DATA.to_le_bytes())
                // No shape tags.
                .set("shapeTagCodecInfo", &u32::MAX.to_le_bytes())
                .ptr("data", 5)
                .ptr("triangleIsInterior.storage.words", 6),
            Object::new("hknpCompressedMeshShapeData")
                .ptr("meshTree.nodes", 7)
                .set("meshTree.primitiveStoresIsFlatConvex", &[0xFF])
                .ptr("meshTree.sections", 8)
                .ptr("meshTree.primitives", 9)
                .ptr("meshTree.packedVertices", 10)
                .ptr("meshTree.primitiveDataRuns", 11)
                .ptr("simdTree.nodes", 12)
                .set("simdTree.isCompact", &[1])
                .set("hasSimdTree", &[1]),
            // The rewriter keeps the gap after each item, so arrays keep the template's lengths even though the builder
            // replaces each.
            Object::array("hkUint32", 2),
            Object::array("hkcdCompressedAabbCodecs::Aabb5BytesCodec", 1),
            Object::array("hkcdStaticMeshTree::Section", 1).ptr("nodes", 13),
            Object::array("hkcdStaticMeshTree::Primitive", 32),
            Object::array("unsigned int", 32),
            Object::array("hkcdDefaultStaticMeshTree::PrimitiveDataRun", 1),
            Object::array("hkcdSimdTree::Node", 12),
            Object::array("hkcdCompressedAabbCodecs::Aabb4BytesCodec", 63),
        ];
        write_file(StarfieldFile::CompressedMesh, &objects, &[1, 2, 3, 4, 6, 5, 7, 8, 9, 10, 11, 12, 13])
    })
}

const SIMD_NODE: usize = 128;
const EMPTY_LO: u32 = 0x7F7F_FFEE;
const EMPTY_HI: u32 = 0xFF7F_FFEE;
const EMPTY_LEAF_LANE: u32 = u32::MAX;

fn invalid(message: impl Into<String>) -> HavokError {
    HavokError::InvalidInput(message.into())
}

fn u32_at(data: &[u8], at: usize) -> usize {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize
}

fn f32_at(data: &[u8], at: usize) -> f32 {
    f32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

fn put(data: &mut [u8], at: usize, bytes: &[u8]) {
    data[at..at + bytes.len()].copy_from_slice(bytes);
}

fn put_f32s(data: &mut [u8], at: usize, values: &[f32]) {
    for (i, v) in values.iter().enumerate() {
        put(data, at + 4 * i, &v.to_le_bytes());
    }
}

/// Offset of a dotted field path inside `type_id`, searching parents at each step.
fn field(tag: &Tag0, type_id: usize, path: &str) -> HavokResult<usize> {
    let (mut at, mut ty) = (0, type_id);
    for name in path.split('.') {
        let mut t = ty;
        let found = loop {
            let Some(def) = tag.registry.types.get(t) else { break None };
            if let Some(f) = def.fields.iter().find(|f| f.name == name) {
                break Some((f.offset, f.type_id));
            }
            if def.parent_id == 0 || def.parent_id == t {
                break None;
            }
            t = def.parent_id;
        };
        let (offset, next) = found.ok_or_else(|| invalid(format!("{} has no field {name} (in {path})", tag.type_name(ty))))?;
        at += offset;
        ty = next;
    }
    Ok(at)
}

fn typed(tag: &Tag0, name: &str) -> Vec<usize> {
    (0..tag.items.len()).filter(|i| tag.type_name(tag.items[*i].type_id) == name).collect()
}

/// The item an array/pointer field of `item` points at (0 = null).
fn target(tag: &Tag0, item: usize, path: &str) -> HavokResult<usize> {
    let at = field(tag, tag.items[item].type_id, path)?;
    Ok(u32_at(&tag.items[item].data, at))
}

fn aabb_of(points: impl IntoIterator<Item = [f32; 3]>) -> CmAabb {
    points.into_iter().fold(CmAabb { min: [f32::INFINITY; 3], max: [f32::NEG_INFINITY; 3] }, |a, p| a.merged(&CmAabb { min: p, max: p }))
}

fn decode_packed(packed: u32, base: [f32; 3], scale: [f32; 3]) -> [f32; 3] {
    let (x, y, z) = super::unpack_vertex_11_11_10(packed);
    [base[0] + x as f32 * scale[0], base[1] + y as f32 * scale[1], base[2] + z as f32 * scale[2]]
}

fn empty_simd_node() -> [u8; SIMD_NODE] {
    let mut node = [0u8; SIMD_NODE];
    for vec in 0..6 {
        let bits = if vec % 2 == 0 { EMPTY_LO } else { EMPTY_HI };
        for lane in 0..4 {
            put(&mut node, vec * 16 + lane * 4, &bits.to_le_bytes());
        }
    }
    node
}

fn set_lane(node: &mut [u8; SIMD_NODE], lane: usize, aabb: &CmAabb, data: u32) {
    for axis in 0..3 {
        put_f32s(node, axis * 32 + lane * 4, &[aabb.min[axis]]);
        put_f32s(node, axis * 32 + 16 + lane * 4, &[aabb.max[axis]]);
    }
    put(node, 96 + lane * 4, &data.to_le_bytes());
}

/// Splits `group` along the largest centroid axis at a multiple of 4 (keeps leaves full).
fn split_half(leaves: &[(u32, CmAabb)], mut group: Vec<usize>) -> [Vec<usize>; 2] {
    let centroid = |i: usize, axis: usize| leaves[i].1.min[axis] + leaves[i].1.max[axis];
    let spread = |axis: usize| {
        let (lo, hi) = group.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &i| (lo.min(centroid(i, axis)), hi.max(centroid(i, axis))));
        hi - lo
    };
    let axis = (0..3).max_by(|a, b| spread(*a).total_cmp(&spread(*b))).unwrap();
    group.sort_by(|a, b| centroid(*a, axis).total_cmp(&centroid(*b, axis)));
    let mid = (group.len() / 2).div_ceil(4).max(1) * 4;
    let right = group.split_off(mid.min(group.len() - 1));
    [group, right]
}

/// A node's child groups: up to four leaves when `group` fits in 16, else four halved quarters.
fn child_groups(leaves: &[(u32, CmAabb)], group: Vec<usize>) -> Vec<Vec<usize>> {
    if group.len() <= 4 {
        return vec![group];
    }
    let [left, right] = split_half(leaves, group);
    [left, right].into_iter().flat_map(|half| if half.len() <= 4 { vec![half] } else { split_half(leaves, half).into() }).collect()
}

fn fill_internal(nodes: &mut Vec<[u8; SIMD_NODE]>, at: usize, groups: Vec<Vec<usize>>, leaves: &[(u32, CmAabb)]) {
    let first = nodes.len();
    nodes.extend(groups.iter().map(|_| empty_simd_node()));
    for (lane, group) in groups.into_iter().enumerate() {
        let child = first + lane;
        let bounds = group.iter().skip(1).fold(leaves[group[0]].1, |a, &i| a.merged(&leaves[i].1));
        set_lane(&mut nodes[at], lane, &bounds, child as u32);
        if group.len() <= 4 {
            for slot in 0..4 {
                match group.get(slot) {
                    Some(&i) => set_lane(&mut nodes[child], slot, &leaves[i].1, leaves[i].0),
                    None => put(&mut nodes[child], 96 + slot * 4, &EMPTY_LEAF_LANE.to_le_bytes()),
                }
            }
            nodes[child][112] = 1;
        } else {
            let sub = child_groups(leaves, group);
            fill_internal(nodes, child, sub, leaves);
        }
    }
}

fn build_simd_tree(leaves: &[(u32, CmAabb)]) -> Vec<[u8; SIMD_NODE]> {
    let mut nodes = vec![empty_simd_node(), empty_simd_node()];
    let groups = child_groups(leaves, (0..leaves.len()).collect());
    fill_internal(&mut nodes, 1, groups, leaves);
    nodes
}

/// Orders triangle pairs (kept together so they can still become quads) by recursive centroid median splits, so the
/// sequential section split cuts spatially compact sections (a section's quantisation step is extent / 2047, z: /
/// 1023).
fn spatial_order(vertices: &[[f32; 3]], triangles: &mut Vec<[u32; 3]>) {
    let mut pairs: Vec<&[[u32; 3]]> = triangles.chunks(2).collect();
    order_pairs(vertices, &mut pairs);
    *triangles = pairs.concat();
}

fn order_pairs(vertices: &[[f32; 3]], triangles: &mut [&[[u32; 3]]]) {
    if triangles.len() <= 32 {
        return;
    }
    let centroid = |t: &&[[u32; 3]], axis: usize| t[0].iter().map(|&i| vertices[i as usize][axis]).sum::<f32>();
    let spread = |axis: usize| {
        let (lo, hi) = triangles.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), t| (lo.min(centroid(t, axis)), hi.max(centroid(t, axis))));
        hi - lo
    };
    let axis = (0..3).max_by(|a, b| spread(*a).total_cmp(&spread(*b))).unwrap();
    let mid = triangles.len() / 2;
    triangles.select_nth_unstable_by(mid, |a, b| centroid(a, axis).total_cmp(&centroid(b, axis)));
    let (left, right) = triangles.split_at_mut(mid);
    order_pairs(vertices, left);
    order_pairs(vertices, right);
}

/// A Starfield `bhkPhysicsSystem` blob: one body with an `hknpCompressedMeshShape` over `triangles` (metres). `body` =
/// `(flags, collisionFilterInfo, motionType)`. Triangles too small or degenerate are dropped; `Err` when none is left.
/// The result is checked by [`validate_starfield_compressed_mesh`].
pub fn build_starfield_compressed_mesh(vertices: &[[f32; 3]], triangles: &[[u32; 3]], body: (u32, u32, u32)) -> HavokResult<Vec<u8>> {
    let mut safe: Vec<[u32; 3]> = triangles.iter().copied().filter(|t| compressed_triangle_is_safe(vertices, t)).collect();
    spatial_order(vertices, &mut safe);
    let encoded = encode_local_compressed_mesh_sections(vertices, &safe)?;
    if encoded.is_empty() {
        return Err(invalid("compressed mesh has no non-degenerate triangles"));
    }
    let section_aabbs: Vec<CmAabb> = encoded.iter().map(|s| s.aabb).collect();
    let object = section_aabbs.iter().skip(1).fold(section_aabbs[0], |a, s| a.merged(s));
    let (master, leaf_index) = build_master_tree_nodes(&section_aabbs, &object);

    let (mut leaves, mut triangle_count, mut max_key) = (Vec::new(), 0u32, 0u32);
    for (s, sec) in encoded.iter().enumerate() {
        let decoded: Vec<[f32; 3]> = sec.packed_vertices.iter().map(|&p| decode_packed(p, sec.base, sec.scale)).collect();
        for (p, prim) in sec.primitive_bytes.chunks_exact(4).enumerate() {
            let quad = prim[2] != prim[3];
            let key = (s as u32) << 8 | (p as u32) << 1;
            max_key = max_key.max(key | u32::from(quad));
            triangle_count += 1 + u32::from(quad);
            leaves.push((key, aabb_of(prim[..if quad { 4 } else { 3 }].iter().map(|&i| decoded[usize::from(i)]))));
        }
    }
    let bits_per_key = u32::BITS - (max_key + 1).leading_zeros();
    let simd = build_simd_tree(&leaves);

    let mut tag = Tag0::parse(template())?;
    let one = |tag: &Tag0, name: &str| match typed(tag, name)[..] {
        [item] => Ok(item),
        ref found => Err(invalid(format!("template has {} {name} items, expected 1", found.len()))),
    };
    let (shape, data, bodies) = (one(&tag, "hknpCompressedMeshShape")?, one(&tag, "hknpCompressedMeshShapeData")?, one(&tag, "hknpPhysicsSystemData::bodyCinfoWithAttachment")?);
    let [master_item, sections_item, prims_item, verts_item, runs_item, simd_item] =
        ["meshTree.nodes", "meshTree.sections", "meshTree.primitives", "meshTree.packedVertices", "meshTree.primitiveDataRuns", "simdTree.nodes"]
            .map(|path| target(&tag, data, path));
    let (master_item, sections_item, prims_item, verts_item, runs_item, simd_item) = (master_item?, sections_item?, prims_item?, verts_item?, runs_item?, simd_item?);
    let words_item = target(&tag, shape, "triangleIsInterior.storage.words")?;
    let section_ty = tag.items[sections_item].type_id;
    let section_size = tag.type_size(section_ty);
    let nodes_at = field(&tag, section_ty, "nodes")?;
    let section_nodes_item = u32_at(&tag.items[sections_item].data, nodes_at);
    if [master_item, sections_item, prims_item, verts_item, runs_item, simd_item, words_item, section_nodes_item].contains(&0) || tag.items[sections_item].count != 1 {
        return Err(invalid("compressed mesh template layout guard failed"));
    }
    let set = |tag: &mut Tag0, item: usize, count: usize, bytes: Vec<u8>| {
        tag.items[item].count = count;
        tag.items[item].data = bytes;
    };

    // Section nodes: section 0 keeps the template's item, later sections get appended copies.
    let nodes_group = tag.patches.iter().position(|g| g.sites.contains(&(sections_item, nodes_at))).ok_or_else(|| invalid("template section nodes pointer has no PTCH site"))?;
    let proto = Tag0Item { lead: Vec::new(), ..tag.items[section_nodes_item].clone() };
    let mut section_bytes = vec![0u8; section_size * encoded.len()];
    let (mut first_vertex, mut first_primitive) = (0usize, 0usize);
    for (s, sec) in encoded.iter().enumerate() {
        let nodes_item = if s == 0 {
            section_nodes_item
        } else {
            tag.items.push(proto.clone());
            tag.patches[nodes_group].sites.push((sections_item, s * section_size + nodes_at));
            tag.items.len() - 1
        };
        set(&mut tag, nodes_item, sec.section_tree_nodes.len() / 4, sec.section_tree_nodes.clone());
        let out = &mut section_bytes[s * section_size..(s + 1) * section_size];
        let f = |path: &str| field(&tag, section_ty, path);
        put(out, nodes_at, &(nodes_item as u32).to_le_bytes());
        put_f32s(out, f("domain.min")?, &sec.aabb.min);
        put_f32s(out, f("domain.max")?, &sec.aabb.max);
        put_f32s(out, f("codecParms")?, &[sec.base, sec.scale].concat());
        put(out, f("firstPackedVertexIndex")?, &(first_vertex as u32).to_le_bytes());
        put(out, f("firstPrimitiveIndex")?, &(first_primitive as u32).to_le_bytes());
        put(out, f("firstDataRunIndex")?, &(s as u32).to_le_bytes());
        out[f("numPackedVertices")?] = sec.packed_vertices.len() as u8;
        out[f("numPrimitives")?] = (sec.primitive_bytes.len() / 4) as u8;
        out[f("numDataRuns")?] = 1;
        put(out, f("leafIndex")?, &leaf_index[s].to_le_bytes());
        first_vertex += sec.packed_vertices.len();
        first_primitive += sec.primitive_bytes.len() / 4;
    }
    set(&mut tag, sections_item, encoded.len(), section_bytes);
    set(&mut tag, master_item, master.len() / 5, master);
    set(&mut tag, prims_item, first_primitive, encoded.iter().flat_map(|s| s.primitive_bytes.iter().copied()).collect());
    set(&mut tag, verts_item, first_vertex, encoded.iter().flat_map(|s| s.packed_vertices.iter().flat_map(|v| v.to_le_bytes())).collect());
    // PrimitiveDataRun {value: u16 = 0, index: u8 = 0, count: u8}: one run per section.
    set(&mut tag, runs_item, encoded.len(), encoded.iter().flat_map(|s| [0, 0, 0, (s.primitive_bytes.len() / 4) as u8]).collect());
    set(&mut tag, simd_item, simd.len(), simd.concat());
    let interior_bits = max_key as usize + 1;
    set(&mut tag, words_item, interior_bits.div_ceil(32), vec![0; interior_bits.div_ceil(32) * 4]);

    let data_ty = tag.items[data].type_id;
    let [min_at, max_at, keys_at, bits_at, max_key_at] = ["meshTree.domain.min", "meshTree.domain.max", "meshTree.numPrimitiveKeys", "meshTree.bitsPerKey", "meshTree.maxKeyValue"].map(|p| field(&tag, data_ty, p));
    let d = &mut tag.items[data].data;
    put_f32s(d, min_at?, &object.min);
    put_f32s(d, max_at?, &object.max);
    put(d, keys_at?, &triangle_count.to_le_bytes());
    put(d, bits_at?, &bits_per_key.to_le_bytes());
    put(d, max_key_at?, &max_key.to_le_bytes());

    let shape_ty = tag.items[shape].type_id;
    let (key_bits_at, interior_at) = (field(&tag, shape_ty, "numShapeKeyBits")?, field(&tag, shape_ty, "triangleIsInterior.storage.numBits")?);
    tag.items[shape].data[key_bits_at] = bits_per_key as u8;
    put(&mut tag.items[shape].data, interior_at, &(interior_bits as u32).to_le_bytes());

    let body_ty = tag.items[bodies].type_id;
    let (flags_at, filter_at, motion_at) = (field(&tag, body_ty, "flags")?, field(&tag, body_ty, "collisionFilterInfo")?, field(&tag, body_ty, "motionType")?);
    let b = &mut tag.items[bodies].data;
    put(b, flags_at, &body.0.to_le_bytes());
    put(b, filter_at, &body.1.to_le_bytes());
    b[motion_at] = body.2 as u8;

    let blob = tag.write()?;
    let summary = validate_starfield_compressed_mesh(&blob)?;
    if summary.triangles != triangle_count as usize {
        return Err(invalid(format!("written compressed mesh reads back {} triangles, wrote {triangle_count}", summary.triangles)));
    }
    Ok(blob)
}

/// What [`validate_starfield_compressed_mesh`] read, summed over every compressed mesh in the blob.
#[derive(Debug, Clone, PartialEq)]
pub struct CompressedMeshSummary {
    pub shapes: usize,
    pub sections: usize,
    pub primitives: usize,
    pub triangles: usize,
    pub min: [f32; 3],
    pub max: [f32; 3],
}

/// Checks every `hknpCompressedMeshShapeData` in a Starfield TAG0 blob against the invariants vanilla meshes hold (see
/// the module docs): tree node counts and coverage, section ranges, key metadata, and SIMD-tree coverage and
/// containment.
pub fn validate_starfield_compressed_mesh(blob: &[u8]) -> HavokResult<CompressedMeshSummary> {
    let tag = Tag0::parse(blob)?;
    let mut out = CompressedMeshSummary { shapes: 0, sections: 0, primitives: 0, triangles: 0, min: [f32::INFINITY; 3], max: [f32::NEG_INFINITY; 3] };
    for shape in typed(&tag, "hknpCompressedMeshShape") {
        let data = target(&tag, shape, "data")?;
        check_mesh(&tag, shape, data, &mut out).map_err(|e| invalid(format!("compressed mesh item {data}: {e}")))?;
        out.shapes += 1;
    }
    if out.shapes == 0 {
        return Err(invalid("blob has no hknpCompressedMeshShape"));
    }
    Ok(out)
}

fn check_mesh(tag: &Tag0, shape: usize, data: usize, out: &mut CompressedMeshSummary) -> Result<(), String> {
    let e = |e: HavokError| e.to_string();
    let d = &tag.items[data].data;
    let data_ty = tag.items[data].type_id;
    let at = |path: &str| field(tag, data_ty, path).map_err(e);
    let arr = |path: &str| -> Result<&Tag0Item, String> { Ok(&tag.items[target(tag, data, path).map_err(e)?]) };
    let (master, sections, prims, packed, shared, shared_index, simd) = (
        arr("meshTree.nodes")?,
        arr("meshTree.sections")?,
        arr("meshTree.primitives")?,
        arr("meshTree.packedVertices")?,
        arr("meshTree.sharedVertices")?,
        arr("meshTree.sharedVerticesIndex")?,
        arr("simdTree.nodes")?,
    );
    let n_sections = sections.count;
    if n_sections == 0 || master.count != 2 * n_sections - 1 {
        return Err(format!("{} master nodes for {n_sections} sections", master.count));
    }
    let (domain_min, domain_max) = (at("meshTree.domain.min")?, at("meshTree.domain.max")?);
    let object_min = [0, 1, 2].map(|i| f32_at(d, domain_min + 4 * i));
    let object_max = [0, 1, 2].map(|i| f32_at(d, domain_max + 4 * i));

    // Master tree: every section reached once, at its leafIndex.
    let section_ty = sections.type_id;
    let section_size = tag.type_size(section_ty);
    let sf = |path: &str| field(tag, section_ty, path).map_err(e);
    let mut reached = vec![usize::MAX; n_sections];
    let mut stack = vec![0usize];
    while let Some(node) = stack.pop() {
        let bytes = master.data.get(node * 5..node * 5 + 5).ok_or(format!("master node {node} out of range"))?;
        if bytes[3] & 0x80 != 0 {
            let delta = ((usize::from(bytes[3] & 0x7F) << 8) | usize::from(bytes[4])) << 1;
            stack.extend([node + 1, node + delta]);
        } else {
            let section = (usize::from(bytes[3]) << 8) | usize::from(bytes[4]);
            let slot = reached.get_mut(section).ok_or(format!("master leaf {node} names section {section}"))?;
            if *slot != usize::MAX {
                return Err(format!("section {section} reached twice"));
            }
            *slot = node;
        }
    }

    let (mut first_vertex, mut first_primitive) = (0usize, 0usize);
    let runs = arr("meshTree.primitiveDataRuns")?;
    let mut decoded_prims: std::collections::HashMap<u32, Vec<[f32; 3]>> = Default::default();
    let mut max_key = 0u32;
    let (mut triangles, mut customs) = (0usize, 0usize);
    for s in 0..n_sections {
        let sec = &sections.data[s * section_size..(s + 1) * section_size];
        let u8f = |p: &str| sf(p).map(|o| usize::from(sec[o]));
        let u32f = |p: &str| sf(p).map(|o| u32_at(sec, o));
        let (n_packed, n_prims, n_runs) = (u8f("numPackedVertices")?, u8f("numPrimitives")?, u8f("numDataRuns")?);
        let leaf = sf("leafIndex").map(|o| usize::from(u16::from_le_bytes([sec[o], sec[o + 1]])))?;
        if leaf != reached[s] {
            return Err(format!("section {s} leafIndex {leaf}, master leaf at {}", reached[s]));
        }
        // Vanilla shares identical data runs between sections, so only their range is checked.
        if u32f("firstPackedVertexIndex")? != first_vertex || u32f("firstPrimitiveIndex")? != first_primitive || u32f("firstDataRunIndex")? + n_runs > runs.count {
            return Err(format!(
                "section {s} ranges: vertex {} / {first_vertex}, primitive {} / {first_primitive}, runs {}+{n_runs} of {}",
                u32f("firstPackedVertexIndex")?,
                u32f("firstPrimitiveIndex")?,
                u32f("firstDataRunIndex")?,
                runs.count
            ));
        }
        let nodes = &tag.items[u32_at(sec, sf("nodes")?)];
        if n_prims == 0 || nodes.count != 2 * n_prims - 1 {
            return Err(format!("section {s}: {} nodes for {n_prims} primitives", nodes.count));
        }
        let mut seen = vec![false; n_prims];
        let mut stack = vec![0usize];
        while let Some(node) = stack.pop() {
            let byte = *nodes.data.get(node * 4 + 3).ok_or(format!("section {s} node {node} out of range"))?;
            if byte & 1 != 0 {
                stack.extend([node + 1, node + usize::from(byte & 0xFE)]);
            } else if std::mem::replace(seen.get_mut(usize::from(byte >> 1)).ok_or(format!("section {s} leaf names primitive {}", byte >> 1))?, true) {
                return Err(format!("section {s} primitive {} reached twice", byte >> 1));
            }
        }
        if seen.contains(&false) {
            return Err(format!("section {s} tree misses primitives"));
        }
        let codec_at = sf("codecParms")?;
        let codec = [0, 1, 2, 3, 4, 5].map(|i| f32_at(sec, codec_at + 4 * i));
        let first_shared = u32f("firstSharedVertexIndex")?;
        let page = u8f("page")?;
        let vertex = |local: usize| -> Result<[f32; 3], String> {
            if local < n_packed {
                let p = u32_at(&packed.data, (first_vertex + local) * 4);
                return Ok(decode_packed(p as u32, [codec[0], codec[1], codec[2]], [codec[3], codec[4], codec[5]]));
            }
            let slot = first_shared + local - n_packed;
            let index = shared_index.data.get(slot * 2..slot * 2 + 2).ok_or(format!("section {s} shared slot {slot} out of range"))?;
            let pool = page * 65536 + usize::from(u16::from_le_bytes([index[0], index[1]]));
            let raw = u64::from_le_bytes(shared.data.get(pool * 8..pool * 8 + 8).ok_or(format!("shared vertex {pool} out of range"))?.try_into().unwrap());
            let (x, y, z) = super::unpack_vertex_21_21_22(raw);
            let step = |axis: usize, q: u64, mask: u64| object_min[axis] + q as f32 * (object_max[axis] - object_min[axis]).max(0.0) / mask as f32;
            Ok([step(0, x, (1 << 21) - 1), step(1, y, (1 << 21) - 1), step(2, z, (1 << 22) - 1)])
        };
        for p in 0..n_prims {
            let prim = prims.data.get((first_primitive + p) * 4..(first_primitive + p) * 4 + 4).ok_or(format!("primitive {} out of range", first_primitive + p))?;
            let key = (s as u32) << 8 | (p as u32) << 1;
            // b == d: a custom primitive (vanilla 0xDEADDEAD flat-convex record), one key, no triangles.
            if prim[1] == prim[3] {
                customs += 1;
                max_key = max_key.max(key);
                decoded_prims.insert(key, Vec::new());
                continue;
            }
            let corners = if prim[2] == prim[3] { 3 } else { 4 };
            max_key = max_key.max(key | u32::from(corners == 4));
            triangles += corners - 2;
            let verts = prim[..corners].iter().map(|&i| vertex(usize::from(i))).collect::<Result<Vec<_>, _>>()?;
            for v in &verts {
                for axis in 0..3 {
                    out.min[axis] = out.min[axis].min(v[axis]);
                    out.max[axis] = out.max[axis].max(v[axis]);
                }
            }
            decoded_prims.insert(key, verts);
        }
        first_vertex += n_packed;
        first_primitive += n_prims;
    }
    if first_vertex != packed.count || first_primitive != prims.count {
        return Err(format!("sections cover {first_vertex}/{} vertices, {first_primitive}/{} primitives", packed.count, prims.count));
    }
    let u32d = |p: &str| at(p).map(|o| u32_at(d, o));
    let bits = u32::BITS - (max_key + 1).leading_zeros();
    // A few vanilla meshes store a key or so more than they hold.
    if u32d("meshTree.numPrimitiveKeys")? < triangles + customs || u32d("meshTree.maxKeyValue")? != max_key as usize || u32d("meshTree.bitsPerKey")? != bits as usize {
        return Err(format!(
            "key metadata mismatch: {triangles} triangles, max key {max_key}, {bits} bits; stored {} {} {}",
            u32d("meshTree.numPrimitiveKeys")?,
            u32d("meshTree.maxKeyValue")?,
            u32d("meshTree.bitsPerKey")?
        ));
    }
    let shape_ty = tag.items[shape].type_id;
    if usize::from(tag.items[shape].data[field(tag, shape_ty, "numShapeKeyBits").map_err(e)?]) != bits as usize {
        return Err("numShapeKeyBits differs from bitsPerKey".into());
    }
    if d[at("hasSimdTree")?] != 1 {
        return Err("hasSimdTree is not set".into());
    }

    // SIMD tree: node 0 empty, every node reached once from root 1, every primitive key once, lanes contain their
    // content.
    let node = |i: usize| simd.data.get(i * SIMD_NODE..(i + 1) * SIMD_NODE).ok_or(format!("simd node {i} out of range"));
    let lane = |n: &[u8], l: usize| ([0, 1, 2].map(|a| f32_at(n, a * 32 + l * 4)), [0, 1, 2].map(|a| f32_at(n, a * 32 + 16 + l * 4)), u32_at(n, 96 + l * 4) as u32);
    let empty = |n: &[u8], l: usize| u32_at(n, l * 4) as u32 == EMPTY_LO;
    let contains = |lo: [f32; 3], hi: [f32; 3], p: [f32; 3]| (0..3).all(|a| p[a] >= lo[a] - 1e-4 && p[a] <= hi[a] + 1e-4);
    let mut visited = vec![false; simd.count];
    let mut keys_seen = std::collections::HashSet::new();
    let mut stack = vec![(1usize, None::<([f32; 3], [f32; 3])>)];
    if simd.count < 2 || (0..4).any(|l| !empty(&simd.data[..SIMD_NODE], l)) {
        return Err("simd node 0 is not the empty node".into());
    }
    while let Some((i, parent)) = stack.pop() {
        if std::mem::replace(visited.get_mut(i).ok_or(format!("simd child {i} out of range"))?, true) {
            return Err(format!("simd node {i} reached twice"));
        }
        let n = node(i)?;
        let leaf = n[112] != 0;
        for l in 0..4 {
            let (lo, hi, value) = lane(n, l);
            if empty(n, l) {
                if value != if leaf { EMPTY_LEAF_LANE } else { 0 } {
                    return Err(format!("simd node {i} empty lane {l} holds {value}"));
                }
                continue;
            }
            if let Some((plo, phi)) = parent {
                if !contains(plo, phi, lo) || !contains(plo, phi, hi) {
                    return Err(format!("simd node {i} lane {l} leaves its parent lane"));
                }
            }
            if leaf {
                let verts = decoded_prims.get(&value).ok_or(format!("simd leaf {i} holds unknown key {value:#x}"))?;
                if !keys_seen.insert(value) || verts.iter().any(|v| !contains(lo, hi, *v)) {
                    return Err(format!("simd leaf {i} key {value:#x} repeated or outside its lane"));
                }
            } else {
                stack.push((value as usize, Some((lo, hi))));
            }
        }
    }
    if keys_seen.len() != decoded_prims.len() - customs || visited.iter().skip(1).any(|v| !v) {
        return Err(format!("simd tree covers {}/{} primitives, reaches {}/{} nodes", keys_seen.len(), decoded_prims.len(), visited.iter().filter(|v| **v).count() + 1, simd.count));
    }
    out.sections += n_sections;
    out.primitives += prims.count;
    out.triangles += triangles;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(n: usize) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        let mut verts = Vec::new();
        for y in 0..=n {
            for x in 0..=n {
                verts.push([x as f32 * 0.5, y as f32 * 0.5, ((x * 7 + y * 3) % 5) as f32 * 0.1]);
            }
        }
        let at = |x: usize, y: usize| (y * (n + 1) + x) as u32;
        let tris = (0..n).flat_map(|y| (0..n).flat_map(move |x| [[at(x, y), at(x + 1, y), at(x + 1, y + 1)], [at(x, y), at(x + 1, y + 1), at(x, y + 1)]])).collect();
        (verts, tris)
    }

    #[test]
    fn quantised_vertices_round_trip_within_one_step() {
        let (verts, tris) = grid(3);
        let blob = build_starfield_compressed_mesh(&verts, &tris, (0, 1, 0)).unwrap();
        let shapes = crate::collision::direct_starfield::decode_starfield_collision(&blob).unwrap();
        let crate::collision::MultiBodyShape::CompressedMesh { vertices, triangles } = &shapes[0] else { panic!("not a compressed mesh") };
        assert_eq!(triangles.len(), tris.len());
        // 1.5 m over 2047 steps in x/y, 0.4 m over 1023 in z: every decoded vertex is a source vertex within half a
        // step.
        for v in vertices {
            assert!(verts.iter().any(|s| (s[0] - v[0]).abs() < 4e-4 && (s[1] - v[1]).abs() < 4e-4 && (s[2] - v[2]).abs() < 2.5e-4), "{v:?}");
        }
    }

    #[test]
    fn trees_cover_every_primitive_across_sections() {
        for n in [1, 2, 3, 5, 9, 20] {
            let (verts, tris) = grid(n);
            let blob = build_starfield_compressed_mesh(&verts, &tris, (4, 2, 1)).unwrap();
            let summary = validate_starfield_compressed_mesh(&blob).unwrap();
            assert_eq!(summary.triangles, tris.len(), "grid {n}");
            assert_eq!(summary.sections, tris.len().div_ceil(128), "grid {n}");
            assert_eq!(summary.min, [0.0, 0.0, 0.0]);
            assert!((summary.max[0] - n as f32 * 0.5).abs() < 1e-5);
        }
    }
}
