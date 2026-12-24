use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use indexmap::IndexMap;
use nif_core_native::io::{BTO_NUM_PRIMITIVES_OVERRIDE_FIELD, BasicWriter, IoError};
use nif_core_native::model::{NifFile, NifValue, RawVertexLayout};

use crate::objects::geometry::LodGeometry;
use crate::objects::instance_layers::encode_scale;
use crate::objects::instanced::InstanceGroup;
use crate::objects::object_lod::{BtoShader, BtoShape, MultiBoundAabb, SegmentDesc};
use crate::settings::Fo76BtoNodeLayout;

#[derive(Default, Debug, Clone, Copy)]
pub struct BtoWriteReport {
    pub nif_build_secs: f64,
    pub serialize_secs: f64,
    pub file_write_secs: f64,
    pub bytes: u64,
}

/// Vertex | UVs | Normals | Tangents, 5 words: UV at 2, normal at 3, tangent at 4.
const VERTEX_DESC: u64 = 0x0001_B000_0043_0205;
/// As `VERTEX_DESC` plus Vertex_Colors, 6 words, colour at 5.
const VERTEX_DESC_COLOURED: u64 = 0x0003_B000_0543_0206;
const IDENTITY: [[f32; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Positional,
    Bytes,
}

fn fields<const N: usize>(entries: [(&str, NifValue); N]) -> IndexMap<String, NifValue> {
    entries.into_iter().map(|(key, value)| (key.to_string(), value)).collect()
}

fn float(value: f32) -> NifValue {
    NifValue::Float(f64::from(value))
}

fn node_fields(name: &str) -> IndexMap<String, NifValue> {
    fields([
        ("Name", NifValue::String(name.into())),
        ("Num Extra Data List", NifValue::UInt(0)),
        ("Extra Data List", NifValue::Array(Vec::new())),
        ("Controller", NifValue::Ref(-1)),
        ("Flags", NifValue::UInt(14)),
        ("Translation", NifValue::Vec3([0.0; 3])),
        ("Rotation", NifValue::Matrix33(IDENTITY)),
        ("Scale", NifValue::Float(1.0)),
        ("Collision Object", NifValue::Ref(-1)),
        ("Num Children", NifValue::UInt(0)),
        ("Children", NifValue::Array(Vec::new())),
    ])
}

fn set_children(nif: &mut NifFile, node: usize, children: Vec<NifValue>) {
    let block = &mut nif.blocks[node];
    block.set_field("Num Children", NifValue::UInt(children.len() as u64));
    block.set_field("Children", NifValue::Array(children));
}

pub fn new_bto_nif_with_root() -> (NifFile, usize) {
    let mut nif = NifFile::new("fo4");
    nif.blocks.clear();
    nif.header.num_blocks = 0;
    nif.header.block_type_names.clear();
    nif.header.block_type_index.clear();
    nif.header.block_sizes.clear();
    let root = nif.add_block("NiNode", Some(node_fields("obj")));
    (nif, root)
}

/// `Data\`-rooted texture path, as the engine resolves a texture set slot.
fn prefixed_texture(path: &str) -> String {
    let path = path.trim().replace('/', "\\");
    if path.is_empty() {
        return String::new();
    }
    let path = if path.len() >= 5 && path.as_bytes()[..5].eq_ignore_ascii_case(b"data\\") { &path[5..] } else { &path[..] };
    if path.len() >= 9 && path.as_bytes()[..9].eq_ignore_ascii_case(b"textures\\") {
        format!("Data\\{path}")
    } else {
        format!("Data\\Textures\\{path}")
    }
}

fn add_texture_set(nif: &mut NifFile, textures: &[String; 10]) -> usize {
    let textures = textures.iter().map(|t| NifValue::String(prefixed_texture(t))).collect();
    nif.add_block("BSShaderTextureSet", Some(fields([("Num Textures", NifValue::UInt(10)), ("Textures", NifValue::Array(textures))])))
}

fn clamp_mode_name(clamp: u32) -> &'static str {
    match clamp {
        0 => "CLAMP_S_CLAMP_T",
        1 => "CLAMP_S_WRAP_T",
        2 => "WRAP_S_CLAMP_T",
        _ => "WRAP_S_WRAP_T",
    }
}

fn uv(u: f32, v: f32) -> NifValue {
    NifValue::Struct(fields([("u", float(u)), ("v", float(v))]))
}

/// Appends the texture set (unless `texture_sets` already holds this array), shader, alpha and, for a sub-index
/// shape, the enable-parent extra data, then the shape itself. Returns the shape's block.
fn add_shape(
    nif: &mut NifFile,
    shape: &BtoShape,
    texture_sets: Option<&mut HashMap<[String; 10], usize>>,
    encoding: Encoding,
    sub_index: bool,
) -> usize {
    let BtoShader::Lighting { texture_set, flags1, flags2, clamp, backlight, grayscale_scale, specular_strength, smoothness } =
        &shape.shader;
    let texture_set_id = match texture_sets {
        Some(known) => *known.entry(texture_set.clone()).or_insert_with(|| add_texture_set(nif, texture_set)),
        None => add_texture_set(nif, texture_set),
    };
    let wetness = ["Spec Scale", "Spec Power", "Min Var", "Env Map Scale", "Fresnel Power", "Metalness"]
        .into_iter()
        .map(|key| (key.to_string(), NifValue::Float(-1.0)))
        .collect();
    // Shader Type goes in as the number 0: a name would satisfy the `Shader Type == 1` conditions and add 6 bytes.
    let shader = nif.add_block(
        "BSLightingShaderProperty",
        Some(fields([
            ("Shader Type", NifValue::UInt(0)),
            ("Name", NifValue::String(String::new())),
            ("Num Extra Data List", NifValue::UInt(0)),
            ("Extra Data List", NifValue::Array(Vec::new())),
            ("Controller", NifValue::Ref(-1)),
            ("Shader Flags 1:FO4", NifValue::UInt(u64::from(*flags1))),
            ("Shader Flags 2:FO4", NifValue::UInt(u64::from(*flags2))),
            ("UV Offset", uv(0.0, 0.0)),
            ("UV Scale", uv(1.0, 1.0)),
            ("Texture Set", NifValue::Ref(texture_set_id as i32)),
            ("Emissive Color", NifValue::Color3([0.0; 3])),
            ("Emissive Multiple", NifValue::Float(1.0)),
            ("Root Material", NifValue::String(String::new())),
            ("Texture Clamp Mode", NifValue::String(clamp_mode_name(*clamp).into())),
            ("Alpha", NifValue::Float(1.0)),
            ("Refraction Strength", NifValue::Float(0.0)),
            ("Smoothness", float(*smoothness)),
            ("Specular Color", NifValue::Color3([1.0; 3])),
            ("Specular Strength", float(*specular_strength)),
            ("Subsurface Rolloff", NifValue::Float(0.0)),
            ("Rimlight Power", float(f32::MAX)),
            ("Backlight Power", float(backlight.unwrap_or(0.0))),
            ("Grayscale to Palette Scale", float(grayscale_scale.unwrap_or(1.0))),
            ("Fresnel Power", NifValue::Float(5.0)),
            ("Wetness", NifValue::Struct(wetness)),
        ])),
    );
    let alpha = shape.alpha.as_ref().map(|alpha| {
        nif.add_block(
            "NiAlphaProperty",
            Some(fields([("Flags", NifValue::UInt(u64::from(alpha.flags))), ("Threshold", NifValue::UInt(u64::from(alpha.threshold)))])),
        )
    });
    let extra = (sub_index && shape.enable_parent != 0).then(|| {
        nif.add_block(
            "NiIntegerExtraData",
            Some(fields([
                ("Name", NifValue::String("ToggleRefID".into())),
                ("Integer Data", NifValue::UInt(u64::from(shape.enable_parent))),
            ])),
        )
    });

    let g = &shape.geometry;
    let desc = if g.vertex_colors.is_empty() { VERTEX_DESC } else { VERTEX_DESC_COLOURED };
    let triangles = g.triangles.len() as u64;
    let mut block = fields([
        ("Name", NifValue::String(if shape.name_index_at { "obj-at" } else { "obj" }.into())),
        ("Num Extra Data List", NifValue::UInt(u64::from(extra.is_some()))),
        ("Extra Data List", NifValue::Array(extra.map(|e| NifValue::Ref(e as i32)).into_iter().collect())),
        ("Controller", NifValue::Ref(-1)),
        ("Flags", NifValue::UInt(14)),
        ("Translation", NifValue::Vec3(shape.translation)),
        ("Rotation", NifValue::Matrix33(IDENTITY)),
        ("Scale", float(shape.scale)),
        ("Collision Object", NifValue::Ref(-1)),
        ("Bounding Sphere", NifValue::Struct(fields([("Center", NifValue::Vec3(shape.center)), ("Radius", float(shape.radius))]))),
        ("Skin", NifValue::Ref(-1)),
        ("Shader Property", NifValue::Ref(shader as i32)),
        ("Alpha Property", NifValue::Ref(alpha.map_or(-1, |a| a as i32))),
        ("Vertex Desc", NifValue::UInt(desc)),
        ("Num Triangles", NifValue::UInt(triangles)),
        ("Num Vertices", NifValue::UInt(g.vertices.len() as u64)),
        ("Data Size", NifValue::UInt(0)),
    ]);
    match encoding {
        Encoding::Positional => {
            block.insert("Vertex Data".into(), NifValue::Array(positional_vertices(g)));
            let triangles = g.triangles.iter().map(|t| NifValue::Array(t.map(|i| NifValue::UInt(u64::from(i))).to_vec())).collect();
            block.insert("Triangles".into(), NifValue::Array(triangles));
        }
        Encoding::Bytes => {
            block.insert("Vertex Data".into(), NifValue::Bytes(vertex_bytes(g)));
            block.insert("Triangles".into(), NifValue::Bytes(g.triangles.iter().flatten().flat_map(|&i| (i as u16).to_le_bytes()).collect()));
        }
    }
    if sub_index {
        let slots = expand_segments(&shape.segments, shape.segment_count);
        let segments = slots
            .iter()
            .map(|s| {
                NifValue::Struct(fields([
                    ("Start Index", NifValue::UInt(u64::from(s.start_triangle) * 3)),
                    ("Num Primitives", NifValue::UInt(u64::from(s.num_triangles))),
                    ("Parent Array Index", NifValue::UInt(0xFFFF_FFFF)),
                    ("Num Sub Segments", NifValue::UInt(0)),
                    ("Sub Segment", NifValue::Array(Vec::new())),
                ]))
            })
            .collect();
        // The engine reads Num Primitives as twice the triangle count.
        block.insert(BTO_NUM_PRIMITIVES_OVERRIDE_FIELD.into(), NifValue::UInt(2 * triangles));
        block.insert("Num Segments".into(), NifValue::UInt(slots.len() as u64));
        block.insert("Total Segments".into(), NifValue::UInt(slots.len() as u64));
        block.insert("Segment".into(), NifValue::Array(segments));
    }
    let id = nif.add_block(if sub_index { "BSSubIndexTriShape" } else { "BSTriShape" }, Some(block));
    if encoding == Encoding::Bytes {
        nif.blocks[id].raw_vertex_layout = Some(RawVertexLayout { sse: false, attributes: desc >> 44 });
    }
    id
}

/// Per vertex: position, bitangent x, uv, normal, bitangent y, tangent, bitangent z, [colour].
fn positional_vertices(g: &LodGeometry) -> Vec<NifValue> {
    (0..g.vertices.len())
        .map(|i| {
            let a = attributes(g, i);
            let mut vertex = vec![
                NifValue::Vec3(g.vertices[i]),
                float(a.bitangent[0]),
                NifValue::Array(vec![float(a.uv[0]), float(a.uv[1])]),
                NifValue::Vec3(a.normal),
                float(a.bitangent[1]),
                NifValue::Vec3(a.tangent),
                float(a.bitangent[2]),
            ];
            if let Some(colour) = a.colour {
                vertex.push(NifValue::Color4(colour));
            }
            NifValue::Array(vertex)
        })
        .collect()
}

struct VertexAttributes {
    uv: [f32; 2],
    normal: [f32; 3],
    tangent: [f32; 3],
    bitangent: [f32; 3],
    colour: Option<[f32; 4]>,
}

fn attributes(g: &LodGeometry, i: usize) -> VertexAttributes {
    VertexAttributes {
        uv: g.uvcoords.get(i).copied().unwrap_or([0.0, 0.0]),
        normal: g.normals.get(i).copied().unwrap_or([0.0, 0.0, 1.0]),
        tangent: g.tangents.get(i).copied().unwrap_or([1.0, 0.0, 0.0]),
        bitangent: g.bitangents.get(i).copied().unwrap_or([0.0, 1.0, 0.0]),
        colour: (!g.vertex_colors.is_empty()).then(|| g.vertex_colors.get(i).copied().unwrap_or([1.0; 4])),
    }
}

/// The `BSVertexData` bytes the positional form serialises to, without the per-vertex value trees.
fn vertex_bytes(g: &LodGeometry) -> Vec<u8> {
    let stride = if g.vertex_colors.is_empty() { 20 } else { 24 };
    let mut w = BasicWriter::new(Vec::with_capacity(stride * g.vertices.len()));
    for (i, &position) in g.vertices.iter().enumerate() {
        write_vertex(&mut w, position, &attributes(g, i)).expect("writing to memory cannot fail");
    }
    w.writer
}

fn write_vertex(w: &mut BasicWriter<Vec<u8>>, position: [f32; 3], a: &VertexAttributes) -> Result<(), IoError> {
    for value in [position[0], position[1], position[2], a.bitangent[0], a.uv[0], a.uv[1]] {
        w.write_hfloat(&float(value))?;
    }
    let directions = [a.normal[0], a.normal[1], a.normal[2], a.bitangent[1], a.tangent[0], a.tangent[1], a.tangent[2], a.bitangent[2]];
    for value in directions {
        w.write_normbyte(f64::from(value))?;
    }
    for c in a.colour.into_iter().flatten() {
        w.write_byte((c.clamp(0.0, 1.0) * 255.0).round() as u8)?;
    }
    Ok(())
}

/// `segment_count²` slots, each segment at its id; trailing empty slots dropped.
fn expand_segments(segments: &[SegmentDesc], segment_count: i32) -> Vec<SegmentDesc> {
    let count = segment_count.wrapping_mul(segment_count).max(0) as usize;
    let mut slots = vec![SegmentDesc { id: 0, start_triangle: 0, num_triangles: 0 }; count];
    for segment in segments {
        if let Some(slot) = usize::try_from(segment.id).ok().and_then(|id| slots.get_mut(id)) {
            *slot = segment.clone();
        }
    }
    while slots.last().is_some_and(|s| s.num_triangles == 0) {
        slots.pop();
    }
    slots
}

fn add_bound(nif: &mut NifFile, node: usize, multibound: &MultiBoundAabb) {
    let aabb = nif.add_block(
        "BSMultiBoundAABB",
        Some(fields([("Position", NifValue::Vec3(multibound.position)), ("Extent", NifValue::Vec3(multibound.extent))])),
    );
    let bound = nif.add_block("BSMultiBound", Some(fields([("Data", NifValue::Ref(aabb as i32))])));
    nif.blocks[node].set_field("Multi Bound", NifValue::Ref(bound as i32));
}

fn add_multibound_node(nif: &mut NifFile) -> usize {
    let mut node = node_fields("");
    node.insert("Culling Mode".into(), NifValue::String("CULL_ALLPASS".into()));
    nif.add_block("BSMultiBoundNode", Some(node))
}

/// One shape under its own BSMultiBoundNode; returns the node.
fn add_shape_subtree(
    nif: &mut NifFile,
    shape: &BtoShape,
    texture_sets: Option<&mut HashMap<[String; 10], usize>>,
    encoding: Encoding,
) -> usize {
    let node = add_multibound_node(nif);
    let shape_id = add_shape(nif, shape, texture_sets, encoding, true);
    add_bound(nif, node, &shape.multibound);
    set_children(nif, node, vec![NifValue::Ref(shape_id as i32)]);
    node
}

fn build_nif(shapes: &[BtoShape], layout: Fo76BtoNodeLayout, encoding: Encoding) -> NifFile {
    let (mut nif, root) = new_bto_nif_with_root();
    let mut texture_sets = HashMap::new();
    let children = match layout {
        Fo76BtoNodeLayout::Fo4PerShape => shapes
            .iter()
            .map(|shape| NifValue::Ref(add_shape_subtree(&mut nif, shape, Some(&mut texture_sets), encoding) as i32))
            .collect(),
        Fo76BtoNodeLayout::Fo76Grouped => {
            let node = add_multibound_node(&mut nif);
            let shape_ids =
                shapes.iter().map(|shape| NifValue::Ref(add_shape(&mut nif, shape, Some(&mut texture_sets), encoding, true) as i32)).collect();
            add_bound(&mut nif, node, &combined_multibound(shapes));
            set_children(&mut nif, node, shape_ids);
            vec![NifValue::Ref(node as i32)]
        }
    };
    set_children(&mut nif, root, children);
    nif.rebuild_header();
    nif.header.footer_roots = vec![0];
    nif
}

fn combined_multibound(shapes: &[BtoShape]) -> MultiBoundAabb {
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for shape in shapes {
        let MultiBoundAabb { position, extent } = &shape.multibound;
        for i in 0..3 {
            lo[i] = lo[i].min(position[i] - extent[i]);
            hi[i] = hi[i].max(position[i] + extent[i]);
        }
    }
    if !lo[0].is_finite() || !hi[0].is_finite() {
        return MultiBoundAabb { position: [0.0; 3], extent: [0.0; 3] };
    }
    MultiBoundAabb {
        position: std::array::from_fn(|i| (lo[i] + hi[i]) * 0.5),
        extent: std::array::from_fn(|i| (hi[i] - lo[i]) * 0.5),
    }
}

pub fn build_bto_nif(shapes: &[BtoShape]) -> anyhow::Result<NifFile> {
    Ok(build_nif(shapes, Fo76BtoNodeLayout::Fo4PerShape, Encoding::Positional))
}

pub fn write_bto(path: &std::path::Path, shapes: &[BtoShape]) -> anyhow::Result<()> {
    write_bto_layout(path, shapes, Fo76BtoNodeLayout::Fo4PerShape).map(|_| ())
}

pub(crate) fn write_bto_layout(path: &Path, shapes: &[BtoShape], layout: Fo76BtoNodeLayout) -> anyhow::Result<BtoWriteReport> {
    let started = Instant::now();
    let mut nif = build_nif(shapes, layout, Encoding::Bytes);
    let built = Instant::now();
    let bytes = nif.to_bytes().map_err(|e| anyhow::anyhow!("nif save failed: {e}"))?;
    drop(nif);
    let serialized = Instant::now();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, &bytes).map_err(|e| anyhow::anyhow!("nif save failed: failed to write {}: {e}", path.display()))?;
    let written = Instant::now();
    Ok(BtoWriteReport {
        nif_build_secs: (built - started).as_secs_f64(),
        serialize_secs: (serialized - built).as_secs_f64(),
        file_write_secs: (written - serialized).as_secs_f64(),
        bytes: bytes.len() as u64,
    })
}

pub fn add_instance_trishape(nif: &mut NifFile, shape: &BtoShape) -> usize {
    add_shape(nif, shape, None, Encoding::Positional, false)
}

pub fn write_bto_with_instances(nif: &mut NifFile, groups: &[InstanceGroup], encode_layers: bool) {
    for group in groups {
        let shape = add_instance_trishape(nif, &group.shape);
        let data = if encode_layers {
            let mut instances = group.instances.clone();
            for instance in &mut instances {
                instance.scale = encode_scale(instance.scale, group.layer);
            }
            crate::output::instance_block::add_to_nif(nif, group.object, &instances, &group.ids)
        } else {
            crate::output::instance_block::add_to_nif(nif, group.object, &group.instances, &group.ids)
        };
        nif.header.footer_roots.extend([shape as i32, data as i32]);
    }
    let Some(first) = groups.first() else { return };
    let Some(&root) = nif.header.footer_roots.first() else { return };
    let Some(bounds) = instance_bounds_shape(groups, first) else { return };
    let node = add_shape_subtree(nif, &bounds, None, Encoding::Positional);
    let root = &mut nif.blocks[root as usize];
    let mut children = match root.get_field("Children") {
        Some(NifValue::Array(children)) => children.clone(),
        _ => Vec::new(),
    };
    children.push(NifValue::Ref(node as i32));
    root.set_field("Num Children", NifValue::UInt(children.len() as u64));
    root.set_field("Children", NifValue::Array(children));
}

/// A shape that draws nothing and spans every instance, so previs keeps the tile's scene root wherever an
/// instance can be seen.
fn instance_bounds_shape(groups: &[InstanceGroup], first: &InstanceGroup) -> Option<BtoShape> {
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for group in groups {
        for instance in &group.instances {
            let (c, r) = instance.world_sphere(group.shape.center, group.shape.radius);
            if !(c.iter().all(|v| v.is_finite()) && r.is_finite()) {
                continue;
            }
            for i in 0..3 {
                lo[i] = lo[i].min(c[i] - r);
                hi[i] = hi[i].max(c[i] + r);
            }
        }
    }
    if !lo.iter().chain(&hi).all(|v| v.is_finite()) {
        return None;
    }
    let center: [f32; 3] = std::array::from_fn(|i| (lo[i] + hi[i]) * 0.5);
    let extent: [f32; 3] = std::array::from_fn(|i| (hi[i] - lo[i]) * 0.5);
    let radius = (extent[0] * extent[0] + extent[1] * extent[1] + extent[2] * extent[2]).sqrt();
    let mut geometry = LodGeometry::new();
    geometry.vertices = vec![center; 3];
    geometry.uvcoords = vec![[0.0, 0.0]; 3];
    geometry.normals = vec![[0.0, 0.0, 1.0]; 3];
    geometry.tangents = vec![[1.0, 0.0, 0.0]; 3];
    geometry.bitangents = vec![[0.0, 1.0, 0.0]; 3];
    geometry.triangles = vec![[0, 1, 2]];
    let BtoShader::Lighting { texture_set, flags1, flags2, .. } = &first.shape.shader;
    Some(BtoShape {
        geometry,
        segments: Vec::new(),
        segment_count: 0,
        translation: [0.0; 3],
        scale: 1.0,
        center,
        radius,
        multibound: MultiBoundAabb { position: center, extent },
        name_index_at: false,
        shader: BtoShader::Lighting {
            texture_set: texture_set.clone(),
            flags1: *flags1,
            flags2: *flags2,
            clamp: 0,
            backlight: None,
            grayscale_scale: None,
            specular_strength: 1.0,
            smoothness: 1.0,
        },
        alpha: None,
        enable_parent: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::instance_block::Instance;

    fn lighting(texture_set: [String; 10]) -> BtoShader {
        BtoShader::Lighting {
            texture_set,
            flags1: 0x8040_0001,
            flags2: 5,
            clamp: 0,
            backlight: None,
            grayscale_scale: None,
            specular_strength: 1.0,
            smoothness: 1.0,
        }
    }

    fn segmented_shape(colours: bool) -> BtoShape {
        let mut geometry = LodGeometry::new();
        geometry.vertices = (0..6).map(|i| [i as f32, (i % 2) as f32, 0.5]).collect();
        geometry.uvcoords = vec![[0.25, 0.75]; 6];
        geometry.normals = vec![[0.0, 0.0, 1.0]; 6];
        geometry.tangents = vec![[1.0, 0.0, 0.0]; 6];
        geometry.bitangents = vec![[0.0, 1.0, 0.0]; 6];
        if colours {
            geometry.vertex_colors = vec![[0.25, 0.5, 0.75, 1.0]; 6];
        }
        geometry.triangles = vec![[0, 1, 2], [1, 3, 2], [1, 4, 3], [4, 5, 3]];
        let mut textures: [String; 10] = Default::default();
        textures[0] = "setdressing/a_d.dds".into();
        BtoShape {
            geometry,
            segments: vec![
                SegmentDesc { id: 0, start_triangle: 0, num_triangles: 2 },
                SegmentDesc { id: 1, start_triangle: 2, num_triangles: 2 },
            ],
            segment_count: 2,
            translation: [8192.0, 4096.0, 0.0],
            scale: 4.0,
            center: [2.5, 0.5, 0.5],
            radius: 3.0,
            multibound: MultiBoundAabb { position: [8202.0, 4098.0, 2.0], extent: [10.0, 2.0, 1.0] },
            name_index_at: false,
            shader: lighting(textures),
            alpha: None,
            enable_parent: 0,
        }
    }

    fn odd_shape(sparse: bool) -> BtoShape {
        let mut shape = segmented_shape(true);
        let g = &mut shape.geometry;
        g.vertices[0] = [-0.0, 65504.0, 2f32.powi(-24)];
        g.vertices[1] = [f32::INFINITY, f32::NEG_INFINITY, f32::from_bits(0x7FC0_0001)];
        let count = if sparse { 1 } else { 6 };
        g.uvcoords = vec![[0.3333, -0.125]; count];
        g.normals = vec![[-1.0, 0.001, 1.0]; count];
        g.tangents = if sparse { Vec::new() } else { vec![[0.125, -0.5, 0.75]; 6] };
        g.bitangents = vec![[-0.0, 0.3333, -0.25]; count];
        g.vertex_colors = vec![[-0.1, 0.499, 1.1, 0.0]; count];
        shape.alpha = Some(crate::objects::object_lod::BtoAlpha { flags: 4845, threshold: 128 });
        shape.enable_parent = 0x1234;
        shape
    }

    fn encoded(shapes: &[BtoShape], layout: Fo76BtoNodeLayout, encoding: Encoding) -> Vec<u8> {
        build_nif(shapes, layout, encoding).to_bytes().unwrap()
    }

    fn block_sizes(bytes: &[u8]) -> Vec<(String, u32)> {
        let nif = NifFile::from_bytes(bytes, None).unwrap();
        nif.blocks.iter().map(|b| b.type_name.clone()).zip(nif.header.block_sizes.iter().copied()).collect()
    }

    #[test]
    fn texture_paths_are_data_rooted() {
        assert_eq!(prefixed_texture("setdressing/metalofficelamp01_d.dds"), r"Data\Textures\setdressing\metalofficelamp01_d.dds");
        assert_eq!(prefixed_texture(r"Data\SetDressing\MetalOfficeLamp01_n.dds"), r"Data\Textures\SetDressing\MetalOfficeLamp01_n.dds");
        assert_eq!(
            prefixed_texture(r"Textures\Terrain\APPALACHIA\Objects\APPALACHIA.Objects_s.dds"),
            r"Data\Textures\Terrain\APPALACHIA\Objects\APPALACHIA.Objects_s.dds"
        );
        assert_eq!(prefixed_texture("  "), "");
    }

    #[test]
    fn segments_expand_to_their_grid_slots() {
        let bytes = encoded(&[segmented_shape(false)], Fo76BtoNodeLayout::Fo4PerShape, Encoding::Positional);
        let nif = NifFile::from_bytes(&bytes, None).unwrap();
        let shape = nif.blocks.iter().find(|b| b.type_name == "BSSubIndexTriShape").unwrap();
        let starts: Vec<i64> = match shape.get_field("Segment") {
            Some(NifValue::Array(segments)) => segments
                .iter()
                .map(|s| match s {
                    NifValue::Struct(f) => f["Start Index"].as_i64(),
                    _ => panic!("{s:?}"),
                })
                .collect(),
            other => panic!("{other:?}"),
        };
        assert_eq!(starts, vec![0, 6]);
        assert_eq!(shape.get_field("Num Primitives").map(NifValue::as_i64), Some(8));
    }

    #[test]
    fn positional_and_byte_encodings_write_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        for colours in [false, true] {
            let shapes = [segmented_shape(colours), segmented_shape(colours)];
            for layout in [Fo76BtoNodeLayout::Fo4PerShape, Fo76BtoNodeLayout::Fo76Grouped] {
                let positional = encoded(&shapes, layout, Encoding::Positional);
                assert_eq!(positional, encoded(&shapes, layout, Encoding::Bytes), "colours {colours}");
                let path = dir.path().join("W/Objects/W.4.2.1.bto");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, vec![0xCD; 32768]).unwrap();
                let report = write_bto_layout(&path, &shapes, layout).unwrap();
                let written = source_vfs::read(&path).unwrap();
                assert_eq!(written, positional);
                assert_eq!(report.bytes, written.len() as u64);
                let mut again = NifFile::from_bytes(&written, None).unwrap();
                assert_eq!(again.to_bytes().unwrap(), written);
            }
        }
    }

    #[test]
    fn extreme_values_encode_the_same_both_ways() {
        for sparse in [false, true] {
            let shapes = [odd_shape(sparse)];
            for layout in [Fo76BtoNodeLayout::Fo4PerShape, Fo76BtoNodeLayout::Fo76Grouped] {
                let bytes = encoded(&shapes, layout, Encoding::Positional);
                assert_eq!(bytes, encoded(&shapes, layout, Encoding::Bytes));
                NifFile::from_bytes(&bytes, None).unwrap();
            }
        }
        let raw = vertex_bytes(&odd_shape(false).geometry);
        let half = |at: usize| u16::from_le_bytes([raw[at], raw[at + 1]]);
        assert_eq!([half(0), half(2), half(4)], [0x8000, 0x7BFF, 0x0001]);
        assert_eq!([half(24), half(26), half(28)], [0x7C00, 0xFC00, 0x7E00]);
        assert_eq!(&raw[12..15], &[0, 128, 255]);
        assert_eq!(&raw[20..24], &[0, 127, 255, 0]);
    }

    #[test]
    fn block_sizes_match_the_engine_layout() {
        let mut shape = odd_shape(false);
        shape.name_index_at = true;
        let sizes = block_sizes(&encoded(&[shape], Fo76BtoNodeLayout::Fo4PerShape, Encoding::Bytes));
        let names: Vec<&str> = sizes.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "NiNode",
                "BSMultiBoundNode",
                "BSShaderTextureSet",
                "BSLightingShaderProperty",
                "NiAlphaProperty",
                "NiIntegerExtraData",
                "BSSubIndexTriShape",
                "BSMultiBoundAABB",
                "BSMultiBound"
            ]
        );
        let texture_set = 4 + 9 * 4 + 4 + r"Data\Textures\setdressing\a_d.dds".len() as u32;
        let shape = 130 + 4 + 24 * 6 + 6 * 4 + 16 * 2;
        let expected = [80, 88, texture_set, 140, 15, 8, shape, 24, 4];
        assert_eq!(sizes.iter().map(|(_, s)| *s).collect::<Vec<_>>(), expected);
        let mut wrapping = odd_shape(false);
        let BtoShader::Lighting { clamp, .. } = &mut wrapping.shader;
        *clamp = 7;
        let nif = NifFile::from_bytes(&encoded(&[wrapping], Fo76BtoNodeLayout::Fo4PerShape, Encoding::Bytes), None).unwrap();
        assert_eq!(&nif.header.strings[..3], ["obj", "", "ToggleRefID"]);
        let field = |block: &str, name: &str| nif.blocks[nif.find_blocks(block)[0]].get_field(name).map(NifValue::as_i64);
        assert_eq!(field("BSMultiBoundNode", "Culling Mode"), Some(1));
        assert_eq!(field("BSLightingShaderProperty", "Texture Clamp Mode"), Some(3));
        assert_eq!(field("BSLightingShaderProperty", "Shader Type"), Some(0));
    }

    #[test]
    fn an_instance_shape_is_a_plain_trishape() {
        let (mut nif, root) = new_bto_nif_with_root();
        assert_eq!(root, 0);
        let mut shape = segmented_shape(false);
        shape.geometry.vertices.truncate(3);
        shape.geometry.triangles.truncate(1);
        let id = add_instance_trishape(&mut nif, &shape);
        nif.header.footer_roots.push(id as i32);
        let back = NifFile::from_bytes(&nif.to_bytes().unwrap(), None).unwrap();
        let block = &back.blocks[id];
        assert_eq!(block.type_name, "BSTriShape");
        assert_eq!(block.get_field("Num Vertices").map(NifValue::as_i64), Some(3));
        assert_eq!(block.get_field("Num Triangles").map(NifValue::as_i64), Some(1));
        let shader = block.get_field("Shader Property").unwrap().as_usize();
        assert_eq!(back.blocks[shader].type_name, "BSLightingShaderProperty");
        assert!(back.find_blocks("BSSubIndexTriShape").is_empty());
    }

    #[test]
    fn instance_pairs_become_stream_roots_with_a_bounds_shape_under_the_scene_root() {
        let mut shape = segmented_shape(false);
        shape.segments.clear();
        shape.segment_count = 0;
        let group = InstanceGroup {
            object: 7,
            model: "a.nif".into(),
            shape,
            layer: crate::objects::instance_layers::NO_LAYER,
            instances: vec![
                Instance { pos: [100.0, 0.0, 0.0], scale: 1.0, rot: [0.0, 0.0, 0.0, 1.0] },
                Instance { pos: [-100.0, 50.0, 0.0], scale: 2.0, rot: [0.0, 0.0, 0.0, 1.0] },
            ],
            ids: vec![1, 2],
        };
        let mut nif = new_bto_nif_with_root().0;
        write_bto_with_instances(&mut nif, std::slice::from_ref(&group), true);
        let back = NifFile::from_bytes(&nif.to_bytes().unwrap(), None).unwrap();
        let roots = &back.header.footer_roots;
        assert_eq!(roots.len(), 3);
        let root_children = match back.blocks[0].get_field("Children") {
            Some(NifValue::Array(c)) => c.iter().map(NifValue::as_usize).collect::<Vec<_>>(),
            other => panic!("{other:?}"),
        };
        assert_eq!(root_children.len(), 1);
        assert_eq!(back.blocks[root_children[0]].type_name, "BSMultiBoundNode");
        let bounds = back.find_blocks("BSSubIndexTriShape");
        assert_eq!(bounds.len(), 1);
        assert_eq!(back.blocks[bounds[0]].get_field("Num Primitives").map(NifValue::as_i64), Some(2));
        let aabb = &nif.blocks[nif.find_blocks("BSMultiBoundAABB")[0]];
        // Spheres: (102.5, 0.5, 0.5) r 3 and (-95, 51, 1) r 6.
        assert_eq!(aabb.get_field("Position"), Some(&NifValue::Vec3([2.25, 27.25, 1.0])));
        assert_eq!(aabb.get_field("Extent"), Some(&NifValue::Vec3([103.25, 29.75, 6.0])));
    }
}
