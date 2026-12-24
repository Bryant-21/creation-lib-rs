use indexmap::IndexMap;
use nif_core_native::io::BTO_NUM_PRIMITIVES_OVERRIDE_FIELD;
use nif_core_native::model::{NifFile, NifValue};

use crate::descriptors::BBox;

pub struct WaterSegment {
    pub id: u32,
    pub first_triangle: u32,
    pub triangles: u32,
}

pub struct WaterMesh {
    pub verts: Vec<[f32; 3]>,
    pub tris: Vec<[u16; 3]>,
    pub segments: Vec<WaterSegment>,
    pub bbox: BBox,
}

const IDENTITY: [[f32; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
const TERRAIN_DESC_HALF: u64 = 0x0000_3000_0000_0203;
const TERRAIN_DESC_FULL: u64 = 0x0040_3000_0000_0404;
const WATER_DESC_HALF: u64 = 0x0000_1000_0000_0202;
const WATER_DESC_FULL: u64 = 0x0000_1400_0000_0404;
/// Recentred z beyond ±65504 no longer fits a half float.
const FULL_PRECISION_EXTENT: f32 = 131008.0;
const LEVEL_4_SEGMENT_SLOTS: usize = 16;

type Fields = Vec<(&'static str, NifValue)>;

fn float(v: f32) -> NifValue {
    NifValue::Float(f64::from(v))
}

fn uint(v: u64) -> NifValue {
    NifValue::UInt(v)
}

fn tex_coord(u: f32, v: f32) -> NifValue {
    NifValue::Struct(IndexMap::from([("u".to_string(), float(u)), ("v".to_string(), float(v))]))
}

fn add(nif: &mut NifFile, type_name: &str, fields: Fields) -> i32 {
    nif.add_block(type_name, Some(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect())) as i32
}

fn av_object(name: &str, translation: [f32; 3], scale: f32) -> Fields {
    vec![
        ("Name", NifValue::String(name.to_string())),
        ("Num Extra Data List", uint(0)),
        ("Extra Data List", NifValue::Array(Vec::new())),
        ("Controller", NifValue::Ref(-1)),
        ("Flags", uint(14)),
        ("Translation", NifValue::Vec3(translation)),
        ("Rotation", NifValue::Matrix33(IDENTITY)),
        ("Scale", float(scale)),
        ("Collision Object", NifValue::Ref(-1)),
    ]
}

fn multi_bound_node(nif: &mut NifFile, name: &str, children: &[i32], multi_bound: i32, culling: u64) -> i32 {
    let mut fields = av_object(name, [0.0; 3], 1.0);
    fields.extend([
        ("Num Children", uint(children.len() as u64)),
        ("Children", NifValue::Array(children.iter().map(|&c| NifValue::Ref(c)).collect())),
        ("Multi Bound", NifValue::Ref(multi_bound)),
        ("Culling Mode", uint(culling)),
    ]);
    add(nif, "BSMultiBoundNode", fields)
}

fn multi_bound(nif: &mut NifFile, position: [f32; 3], extent: [f32; 3]) {
    let data = nif.blocks.len() as i32 + 1;
    add(nif, "BSMultiBound", vec![("Data", NifValue::Ref(data))]);
    add(nif, "BSMultiBoundAABB", vec![("Position", NifValue::Vec3(position)), ("Extent", NifValue::Vec3(extent))]);
}

/// A shape recentred on its bbox's mid z, positioned by `t + σ·zc`; full precision only when the
/// recentred z would overflow a half float.
#[allow(clippy::too_many_arguments)]
fn shape(
    nif: &mut NifFile,
    type_name: &str,
    name: &str,
    bbox: &BBox,
    scale: f32,
    z_translation: f32,
    shader: i32,
    descs: (u64, u64),
    verts: &[[f32; 3]],
    uvs: Option<&[[f32; 2]]>,
    tris: &[[u16; 3]],
    extra: Fields,
) -> i32 {
    let zc = (bbox.min[2] + bbox.max[2]) / 2.0;
    let zext = bbox.max[2] - bbox.min[2];
    let desc = if zext > FULL_PRECISION_EXTENT { descs.1 } else { descs.0 };
    let center = [(bbox.min[0] + bbox.max[0]) / 2.0, (bbox.min[1] + bbox.max[1]) / 2.0, 0.0];
    let sphere = IndexMap::from([("Center".to_string(), NifValue::Vec3(center)), ("Radius".to_string(), float(bbox.radius()))]);
    let vertex_data = verts
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mut vertex = vec![NifValue::Vec3([v[0], v[1], v[2] - zc]), uint(0)];
            if let Some(uvs) = uvs {
                vertex.push(NifValue::Array(vec![float(uvs[i][0]), float(uvs[i][1])]));
            }
            NifValue::Array(vertex)
        })
        .collect();
    let triangles = tris.iter().map(|t| NifValue::Array(t.iter().map(|&i| uint(u64::from(i))).collect())).collect();
    let mut fields = av_object(name, [0.0, 0.0, z_translation + scale * zc], scale);
    fields.extend([
        ("Bounding Sphere", NifValue::Struct(sphere)),
        ("Skin", NifValue::Ref(-1)),
        ("Shader Property", NifValue::Ref(shader)),
        ("Alpha Property", NifValue::Ref(-1)),
        ("Vertex Desc", uint(desc)),
        ("Num Triangles", uint(tris.len() as u64)),
        // Above 65535 vertices the count wraps, as the u16 indices do.
        ("Num Vertices", uint(u64::from(verts.len() as u16))),
        ("Data Size", uint(0)),
        ("Vertex Data", NifValue::Array(vertex_data)),
        ("Triangles", NifValue::Array(triangles)),
    ]);
    fields.extend(extra);
    add(nif, type_name, fields)
}

fn lighting_shader(nif: &mut NifFile, texture_set: i32) -> i32 {
    let wetness = ["Spec Scale", "Spec Power", "Min Var", "Env Map Scale", "Fresnel Power", "Metalness"]
        .map(|k| (k.to_string(), float(-1.0)));
    add(
        nif,
        "BSLightingShaderProperty",
        vec![
            ("Shader Type", uint(18)),
            ("Name", NifValue::String(String::new())),
            ("Num Extra Data List", uint(0)),
            ("Extra Data List", NifValue::Array(Vec::new())),
            ("Controller", NifValue::Ref(-1)),
            ("Shader Flags 1:FO4", uint(0x8040_1000)),
            ("Shader Flags 2:FO4", uint(3)),
            ("UV Offset", tex_coord(0.0, 0.0)),
            ("UV Scale", tex_coord(1.0, 1.0)),
            ("Texture Set", NifValue::Ref(texture_set)),
            ("Emissive Color", NifValue::Color3([0.0; 3])),
            ("Emissive Multiple", float(1.0)),
            ("Root Material", NifValue::Null),
            ("Texture Clamp Mode", uint(0)),
            ("Alpha", float(1.0)),
            ("Refraction Strength", float(0.0)),
            ("Smoothness", float(0.0)),
            ("Specular Color", NifValue::Color3([1.0; 3])),
            ("Specular Strength", float(1.0)),
            ("Subsurface Rolloff", float(0.0)),
            ("Rimlight Power", float(f32::MAX)),
            ("Backlight Power", float(0.0)),
            ("Grayscale to Palette Scale", float(1.0)),
            ("Fresnel Power", float(5.0)),
            ("Wetness", NifValue::Struct(IndexMap::from(wetness))),
        ],
    )
}

fn effect_shader(nif: &mut NifFile) -> i32 {
    let empty = || NifValue::String(String::new());
    add(
        nif,
        "BSEffectShaderProperty",
        vec![
            ("Name", empty()),
            ("Num Extra Data List", uint(0)),
            ("Extra Data List", NifValue::Array(Vec::new())),
            ("Controller", NifValue::Ref(-1)),
            ("Shader Flags 1:FO4", uint(0x8000_0000)),
            ("Shader Flags 2:FO4", uint(1)),
            ("UV Offset", tex_coord(0.0, 0.0)),
            ("UV Scale", tex_coord(1.0, 1.0)),
            ("Source Texture", empty()),
            ("Texture Clamp Mode", uint(3)),
            ("Lighting Influence", uint(0)),
            ("Env Map Min LOD", uint(0)),
            ("Unused Byte", uint(0)),
            ("Falloff Start Angle", float(0.0)),
            ("Falloff Stop Angle", float(0.0)),
            ("Falloff Start Opacity", float(0.0)),
            ("Falloff Stop Opacity", float(0.0)),
            ("Base Color", NifValue::Color4([1.0; 4])),
            ("Base Color Scale", float(1.0)),
            ("Soft Falloff Depth", float(100.0)),
            ("Greyscale Texture", empty()),
            ("Env Map Texture", empty()),
            ("Normal Texture", empty()),
            ("Env Mask Texture", empty()),
            ("Environment Map Scale", float(1.0)),
        ],
    )
}

/// The level-4 water shape's segment fields: one slot per cell id, trailing empty slots dropped.
fn water_segments(water: &WaterMesh) -> Fields {
    let mut slots = vec![(0u32, 0u32); LEVEL_4_SEGMENT_SLOTS];
    for segment in &water.segments {
        slots[segment.id as usize] = (segment.first_triangle, segment.triangles);
    }
    while slots.last().is_some_and(|&(_, count)| count == 0) {
        slots.pop();
    }
    let segment = |&(first, count): &(u32, u32)| {
        NifValue::Struct(IndexMap::from([
            ("Start Index".to_string(), uint(3 * u64::from(first))),
            ("Num Primitives".to_string(), uint(u64::from(count))),
            ("Parent Array Index".to_string(), uint(0xFFFF_FFFF)),
            ("Num Sub Segments".to_string(), uint(0)),
            ("Sub Segment".to_string(), NifValue::Array(Vec::new())),
        ]))
    };
    vec![
        (BTO_NUM_PRIMITIVES_OVERRIDE_FIELD, uint(2 * water.tris.len() as u64)),
        ("Num Segments", uint(slots.len() as u64)),
        ("Total Segments", uint(slots.len() as u64)),
        ("Segment", NifValue::Array(slots.iter().map(segment).collect())),
    ]
}

#[allow(clippy::too_many_arguments)]
fn build(
    verts: &[[f32; 3]],
    uvs: &[[f32; 2]],
    tris: &[[u16; 3]],
    diffuse: &str,
    msn: &str,
    bounds: &BBox,
    scale: f32,
    z_translation: f32,
    water: Option<&WaterMesh>,
) -> NifFile {
    let mut nif = NifFile::new("fo4");
    nif.blocks.clear();
    let (children, root_bound) = if water.is_some() { (vec![1, 4], 9) } else { (vec![1], 4) };
    multi_bound_node(&mut nif, "chunk", &children, root_bound, 1);
    let descs = (TERRAIN_DESC_HALF, TERRAIN_DESC_FULL);
    shape(&mut nif, "BSTriShape", "Land", bounds, scale, z_translation, 2, descs, verts, Some(uvs), tris, Vec::new());
    lighting_shader(&mut nif, 3);
    let textures = [diffuse, msn].map(|t| NifValue::String(format!("Data\\{t}")));
    add(&mut nif, "BSShaderTextureSet", vec![("Num Textures", uint(2)), ("Textures", NifValue::Array(textures.into()))]);
    if let Some(water) = water {
        multi_bound_node(&mut nif, "WATER", &[5], 7, 0);
        let (type_name, extra) =
            if scale == 4.0 { ("BSSubIndexTriShape", water_segments(water)) } else { ("BSTriShape", Vec::new()) };
        let descs = (WATER_DESC_HALF, WATER_DESC_FULL);
        shape(&mut nif, type_name, "", &water.bbox, scale, z_translation, 6, descs, &water.verts, None, &water.tris, extra);
        effect_shader(&mut nif);
        let (c, e) = (water.bbox.center(true), water.bbox.extent(true));
        multi_bound(&mut nif, c.map(|v| v * scale), e.map(|v| v * scale));
    }
    let (c, e) = (bounds.center(true), bounds.extent(true));
    multi_bound(&mut nif, [c[0] * scale, c[1] * scale, z_translation + c[2] * scale], e.map(|v| v * scale));
    nif.rebuild_header();
    nif
}

#[allow(clippy::too_many_arguments)]
pub fn build_btr_nif(
    verts: &[[f32; 3]],
    uvs: &[[f32; 2]],
    tris: &[[u16; 3]],
    diffuse: &str,
    msn: &str,
    bounds: &BBox,
    scale: f32,
    z_translation: f32,
) -> anyhow::Result<NifFile> {
    Ok(build(verts, uvs, tris, diffuse, msn, bounds, scale, z_translation, None))
}

#[allow(clippy::too_many_arguments)]
pub fn build_btr_nif_with_water(
    verts: &[[f32; 3]],
    uvs: &[[f32; 2]],
    tris: &[[u16; 3]],
    diffuse: &str,
    msn: &str,
    bounds: &BBox,
    scale: f32,
    z_translation: f32,
    water: &WaterMesh,
) -> anyhow::Result<NifFile> {
    Ok(build(verts, uvs, tris, diffuse, msn, bounds, scale, z_translation, Some(water)))
}

pub fn write_btr(
    path: &std::path::Path,
    verts: &[[f32; 3]],
    uvs: &[[f32; 2]],
    tris: &[[u16; 3]],
    diffuse: &str,
    msn: &str,
    bounds: &BBox,
) -> anyhow::Result<()> {
    let mut nif = build_btr_nif(verts, uvs, tris, diffuse, msn, bounds, 1.0, 0.0)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    nif.save(Some(path.to_path_buf())).map_err(|e| anyhow::anyhow!("nif save failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERTS: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [4096.0, 0.0, 0.0], [0.0, 4096.0, 0.0]];
    const UVS: [[f32; 2]; 3] = [[0.0, 1.0], [1.0, 1.0], [0.0, 0.0]];
    const TRIS: [[u16; 3]; 1] = [[0, 1, 2]];

    fn bounds(verts: &[[f32; 3]]) -> BBox {
        let mut bbox = BBox::empty();
        verts.iter().for_each(|&v| bbox.grow_vertex(v));
        bbox
    }

    fn triangle(scale: f32, water: Option<&WaterMesh>) -> NifFile {
        let bbox = bounds(&VERTS);
        match water {
            Some(water) => build_btr_nif_with_water(&VERTS, &UVS, &TRIS, "d.dds", "n.dds", &bbox, scale, 0.0, water),
            None => build_btr_nif(&VERTS, &UVS, &TRIS, "d.dds", "n.dds", &bbox, scale, 0.0),
        }
        .unwrap()
    }

    fn read_back(nif: &mut NifFile) -> NifFile {
        NifFile::from_bytes(&nif.to_bytes().unwrap(), None).unwrap()
    }

    /// 2×2 cells of water at z = 10, 128 apart, welded to 3×3 posts.
    fn water() -> WaterMesh {
        let verts = (0..9).map(|i| [(i % 3) as f32 * 128.0, (i / 3) as f32 * 128.0, 10.0]).collect();
        let mut tris = Vec::new();
        let mut segments = Vec::new();
        for (id, (j, k)) in [(0u16, 0u16), (0, 1), (1, 0), (1, 1)].into_iter().enumerate() {
            let sw = j + 3 * k;
            segments.push(WaterSegment { id: id as u32, first_triangle: tris.len() as u32, triangles: 2 });
            tris.extend([[sw, sw + 1, sw + 3], [sw + 1, sw + 4, sw + 3]]);
        }
        WaterMesh { bbox: bounds(&[[0.0, 0.0, 10.0], [256.0, 256.0, 10.0]]), verts, tris, segments }
    }

    fn field<'a>(nif: &'a NifFile, block: usize, name: &str) -> Option<&'a NifValue> {
        nif.blocks[block].get_field(name)
    }

    #[test]
    fn six_block_layout() {
        let mut nif = triangle(1.0, None);
        let bytes = nif.to_bytes().unwrap();
        assert!(bytes.len() > 100);
        let nif = NifFile::from_bytes(&bytes, None).unwrap();
        let types: Vec<&str> = nif.blocks.iter().map(|b| b.type_name.as_str()).collect();
        assert_eq!(
            types,
            ["BSMultiBoundNode", "BSTriShape", "BSLightingShaderProperty", "BSShaderTextureSet", "BSMultiBound", "BSMultiBoundAABB"]
        );
        assert_eq!(field(&nif, 0, "Children"), Some(&NifValue::Array(vec![NifValue::Ref(1)])));
        assert_eq!(field(&nif, 0, "Multi Bound"), Some(&NifValue::Ref(4)));
        assert_eq!(nif.header.bs_version, 130);
        assert_eq!(nif.header.strings, ["chunk", "Land", ""]);
        assert_eq!(nif.header.max_string_length, 5);
    }

    #[test]
    fn lighting_shader_is_140_bytes() {
        let nif = read_back(&mut triangle(16.0, None));
        assert_eq!(nif.header.block_sizes[2], 140);
        assert!(nif.blocks[2].remainder.is_empty());
        assert_eq!(field(&nif, 2, "Shader Type").map(NifValue::as_i64), Some(18));
        assert!(field(&nif, 2, "Use Screen Space Reflections").is_none());
        assert!(field(&nif, 2, "Wetness Control: Use SSR").is_none());
        assert_eq!(field(&nif, 2, "Root Material"), Some(&NifValue::Null));
        let textures = field(&nif, 3, "Textures");
        assert_eq!(
            textures,
            Some(&NifValue::Array(vec![NifValue::String("Data\\d.dds".into()), NifValue::String("Data\\n.dds".into())]))
        );
    }

    #[test]
    fn water_blocks_at_coarse_levels() {
        let nif = read_back(&mut triangle(32.0, Some(&water())));
        assert_eq!(nif.blocks.len(), 11);
        assert_eq!(nif.header.strings, ["chunk", "Land", "", "WATER"]);
        assert_eq!(nif.header.block_type_index, [0, 1, 2, 3, 0, 1, 4, 5, 6, 5, 6]);
        assert_eq!(nif.header.block_sizes[6], 104);
        assert!(nif.blocks[6].remainder.is_empty());
        assert!(field(&nif, 6, "Material").is_none());
        assert_eq!(nif.blocks[5].type_name, "BSTriShape");
        let data_size = field(&nif, 5, "Data Size").map(NifValue::as_usize);
        assert_eq!(data_size, Some(9 * 8 + 8 * 6));
        assert_eq!(nif.header.block_sizes[5] as usize - 120, 118);
        assert!(field(&nif, 5, "Segment").is_none());
        assert!(nif.blocks[5].remainder.is_empty());
        let Some(NifValue::Struct(translation)) = field(&nif, 5, "Translation") else { panic!() };
        assert_eq!(translation["z"], NifValue::Float(320.0));
    }

    #[test]
    fn level_4_water_is_segmented() {
        let nif = read_back(&mut triangle(4.0, Some(&water())));
        assert_eq!(nif.header.block_type_index, [0, 1, 2, 3, 0, 4, 5, 6, 7, 6, 7]);
        assert_eq!(nif.blocks[5].type_name, "BSSubIndexTriShape");
        assert_eq!(field(&nif, 5, "Num Primitives").map(NifValue::as_i64), Some(16));
        assert_eq!(field(&nif, 5, "Num Segments").map(NifValue::as_i64), Some(4));
        assert_eq!(field(&nif, 5, "Total Segments").map(NifValue::as_i64), Some(4));
        let Some(NifValue::Array(segments)) = field(&nif, 5, "Segment") else { panic!("no segments") };
        for (i, segment) in segments.iter().enumerate() {
            let NifValue::Struct(segment) = segment else { panic!("segment {i}") };
            assert_eq!(segment.get("Start Index").map(NifValue::as_i64), Some(6 * i as i64));
            assert_eq!(segment.get("Num Primitives").map(NifValue::as_i64), Some(2));
        }
    }

    #[test]
    fn empty_and_trailing_segment_slots() {
        let mut water = water();
        water.segments[1].id = 5;
        water.segments.truncate(2);
        water.tris.truncate(4);
        let NifValue::Array(segments) = &water_segments(&water)[3].1 else { panic!() };
        assert_eq!(segments.len(), 6);
    }

    #[test]
    fn positional_and_struct_triangles_write_the_same_bytes() {
        for scale in [4.0, 8.0, 16.0, 32.0] {
            for water in [None, Some(water())] {
                let bbox = bounds(&VERTS);
                let mut nif = match &water {
                    Some(w) => build_btr_nif_with_water(&VERTS, &UVS, &TRIS, "d", "n", &bbox, scale, -17.5, w).unwrap(),
                    None => build_btr_nif(&VERTS, &UVS, &TRIS, "d", "n", &bbox, scale, -17.5).unwrap(),
                };
                let positional = nif.to_bytes().unwrap();
                for block in &mut nif.blocks {
                    if let Some(NifValue::Array(tris)) = block.fields.get_mut("Triangles") {
                        for tri in tris.iter_mut() {
                            let NifValue::Array(v) = tri.clone() else { panic!() };
                            *tri = NifValue::Struct(["v1", "v2", "v3"].map(String::from).into_iter().zip(v).collect());
                        }
                    }
                }
                assert_eq!(nif.to_bytes().unwrap(), positional);
            }
        }
    }

    #[test]
    fn huge_z_extents_switch_to_full_precision() {
        for (top, desc) in [(200000.0, None), (200.0, Some(52776558133763u64))] {
            let verts = [[0.0, 0.0, 0.0], [4096.0, 0.0, 100.0], [0.0, 4096.0, top]];
            let mut nif = build_btr_nif(&verts, &UVS, &TRIS, "d", "n", &bounds(&verts), 4.0, 0.0).unwrap();
            let nif = read_back(&mut nif);
            let written = field(&nif, 1, "Vertex Desc").map(|v| v.as_i64() as u64).unwrap();
            match desc {
                Some(desc) => assert_eq!(written, desc),
                None => assert!((written >> 44) & 0x400 != 0 && written & 0xF == 4),
            }
        }
    }
}
