//! Hand-built Fallout 3 / New Vegas era meshes (NIF 20.2.0.7, user version 11, stream 34) for tests in this
//! and downstream crates. Everything is generated from numbers in this file, so tests need no game install.

use std::path::Path;

use indexmap::IndexMap;

use crate::model::{NifFile, NifValue};

pub const CRATE_DIFFUSE: &str = "textures\\clutter\\testcrate\\TestCrate01.dds";
pub const CRATE_NORMAL: &str = "textures\\clutter\\testcrate\\TestCrate01_n.dds";
pub const GRASS_TEXTURE: &str = "textures\\landscape\\grass\\TestGrassComp01.dds";

// The box's half extents in render units; its convex hull is the same box in Havok units (one seventh).
const CRATE_HALF_X: f32 = 72.0;
const CRATE_HALF_Y: f32 = 80.0;
const CRATE_HEIGHT: f32 = 166.0;
const HAVOK_SCALE: f32 = 7.0;

pub fn crate_nif() -> NifFile {
    let mut nif = legacy_file();
    let bsx = nif.add_block("BSXFlags", Some(fields([("Name", string("BSX")), ("Integer Data", NifValue::UInt(2))])));
    let upb = nif.add_block("NiStringExtraData", Some(fields([("Name", string("UPB")), ("String Data", string("Unyielding = 0\r\n"))])));

    let corners = [-1.0_f32, 1.0];
    let hull: Vec<NifValue> = corners
        .iter()
        .flat_map(|&x| corners.iter().flat_map(move |&y| [0.0_f32, 1.0].map(move |z| (x, y, z))))
        .map(|(x, y, z)| xyzw(x * CRATE_HALF_X / HAVOK_SCALE, y * CRATE_HALF_Y / HAVOK_SCALE, z * CRATE_HEIGHT / HAVOK_SCALE, 0.0))
        .collect();
    let planes = [
        (-1.0, 0.0, 0.0, -CRATE_HALF_X),
        (0.0, -1.0, 0.0, -CRATE_HALF_Y),
        (0.0, 0.0, -1.0, 0.0),
        (0.0, 0.0, 1.0, -CRATE_HEIGHT),
        (0.0, 1.0, 0.0, -CRATE_HALF_Y),
        (1.0, 0.0, 0.0, -CRATE_HALF_X),
    ]
    .map(|(x, y, z, distance)| xyzw(x, y, z, distance / HAVOK_SCALE));
    let shape = nif.add_block(
        "bhkConvexVerticesShape",
        Some(fields([
            ("Material", NifValue::Struct(fields([("Material:FO", NifValue::UInt(5))]))),
            ("Radius", NifValue::Float(0.1)),
            ("Num Vertices", NifValue::UInt(hull.len() as u64)),
            ("Vertices", NifValue::Array(hull)),
            ("Num Normals", NifValue::UInt(planes.len() as u64)),
            ("Normals", NifValue::Array(planes.to_vec())),
        ])),
    );
    let body = nif.add_block("bhkRigidBody", Some(fields([("Shape", NifValue::Ref(shape as i32))])));
    set_in_struct(&mut nif.blocks[body], "Rigid Body Info", &[
        ("Mass", NifValue::Float(0.0)),
        ("Motion System", NifValue::UInt(7)),
        ("Quality Type", NifValue::UInt(1)),
        ("Collision Response", NifValue::UInt(1)),
    ]);
    let collision = nif.add_block(
        "bhkCollisionObject",
        Some(fields([("Target", NifValue::Ref(0)), ("Flags", NifValue::UInt(1)), ("Body", NifValue::Ref(body as i32))])),
    );

    let (vertices, strip) = crate_box();
    let data = strips_data(&vertices, &[strip], 4097);
    let material = nif.add_block(
        "NiMaterialProperty",
        Some(fields([
            ("Specular Color", rgb(0.0, 0.0, 0.0)),
            ("Emissive Color", rgb(0.0, 0.0, 0.0)),
            ("Glossiness", NifValue::Float(50.0)),
            ("Alpha", NifValue::Float(1.0)),
            ("Emissive Mult", NifValue::Float(1.0)),
        ])),
    );
    let textures = nif.add_block(
        "BSShaderTextureSet",
        Some(fields([
            ("Num Textures", NifValue::UInt(6)),
            ("Textures", NifValue::Array([CRATE_DIFFUSE, CRATE_NORMAL, "", "", "", ""].map(string).to_vec())),
        ])),
    );
    let shader = nif.add_block(
        "BSShaderPPLightingProperty",
        Some(fields([
            ("Flags", NifValue::UInt(1)),
            ("Shader Type", NifValue::UInt(1)),
            ("Shader Flags", NifValue::UInt(SHADER_FLAGS_SPECULAR_REMAPPABLE_ZTEST)),
            ("Shader Flags 2", NifValue::UInt(SHADER_FLAGS_2_ZWRITE)),
            ("Environment Map Scale", NifValue::Float(1.0)),
            ("Texture Clamp Mode", NifValue::UInt(3)),
            ("Texture Set", NifValue::Ref(textures as i32)),
            ("Parallax Max Passes", NifValue::Float(4.0)),
            ("Parallax Scale", NifValue::Float(1.0)),
        ])),
    );
    let data = nif.add_block("NiTriStripsData", Some(data));
    let shape = nif.add_block(
        "NiTriStrips",
        Some(fields([
            ("Name", string("TestCrate01:0")),
            ("Flags", NifValue::UInt(524302)),
            ("Num Properties", NifValue::UInt(2)),
            ("Properties", NifValue::Array(vec![NifValue::Ref(material as i32), NifValue::Ref(shader as i32)])),
            ("Data", NifValue::Ref(data as i32)),
        ])),
    );

    let root = &mut nif.blocks[0];
    root.set_field("Name", string("TestCrate01"));
    root.set_field("Flags", NifValue::UInt(524302));
    root.set_field("Num Extra Data List", NifValue::UInt(2));
    root.set_field("Extra Data List", NifValue::Array(vec![NifValue::Ref(bsx as i32), NifValue::Ref(upb as i32)]));
    root.set_field("Collision Object", NifValue::Ref(collision as i32));
    root.set_field("Num Children", NifValue::UInt(1));
    root.set_field("Children", NifValue::Array(vec![NifValue::Ref(shape as i32)]));
    nif
}

/// The blades' UVs reach u = -0.051 and v = -0.013, outside their atlas cell.
pub fn tall_grass_nif() -> NifFile {
    let mut nif = legacy_file();
    let (vertices, strip) = grass_blades();
    let data = nif.add_block("NiTriStripsData", Some(strips_data(&vertices, &[strip], 4353)));
    let stencil = nif.add_block(
        "NiStencilProperty",
        Some(fields([("Flags", NifValue::UInt(19840)), ("Stencil Mask", NifValue::UInt(u32::MAX.into()))])),
    );
    let shader = nif.add_block(
        "TallGrassShaderProperty",
        Some(fields([
            ("Flags", NifValue::UInt(1)),
            ("Shader Type", NifValue::UInt(0)),
            ("Shader Flags", NifValue::UInt(SHADER_FLAGS_ALPHA_ZTEST)),
            ("Shader Flags 2", NifValue::UInt(SHADER_FLAGS_2_ZWRITE)),
            ("Environment Map Scale", NifValue::Float(1.0)),
            ("File Name", string(GRASS_TEXTURE)),
        ])),
    );
    let alpha = nif.add_block("NiAlphaProperty", Some(fields([("Flags", NifValue::UInt(4844)), ("Threshold", NifValue::UInt(92))])));
    let shape = nif.add_block(
        "NiTriStrips",
        Some(fields([
            ("Name", string("TestGrass02:0")),
            ("Flags", NifValue::UInt(524302)),
            ("Num Properties", NifValue::UInt(3)),
            ("Properties", NifValue::Array([alpha, shader, stencil].map(|id| NifValue::Ref(id as i32)).to_vec())),
            ("Data", NifValue::Ref(data as i32)),
        ])),
    );
    let root = &mut nif.blocks[0];
    root.set_field("Name", string("TestGrass02"));
    root.set_field("Flags", NifValue::UInt(524302));
    root.set_field("Num Children", NifValue::UInt(1));
    root.set_field("Children", NifValue::Array(vec![NifValue::Ref(shape as i32)]));
    nif
}

/// A blank New Vegas file whose root carries every field this layout stores (`NifFile::new` only seeds the
/// FO4-era ones, and the writer skips what a block lacks).
fn legacy_file() -> NifFile {
    let mut nif = NifFile::new("fnv");
    let spare = nif.add_block("BSFadeNode", None);
    let defaults = nif.blocks.remove(spare);
    nif.header.block_type_index.pop();
    nif.header.block_sizes.pop();
    nif.header.num_blocks = nif.blocks.len() as u32;
    for (name, value) in defaults.fields {
        nif.blocks[0].fields.entry(name).or_insert(value);
    }
    nif
}

pub fn write_crate(path: &Path) {
    write(crate_nif(), path);
}

pub fn write_tall_grass(path: &Path) {
    write(tall_grass_nif(), path);
}

fn write(mut nif: NifFile, path: &Path) {
    std::fs::create_dir_all(path.parent().expect("a file path")).expect("create the sample's folder");
    nif.save(Some(path.to_path_buf())).expect("write the sample NIF");
}

// BSShaderFlags bits the sample properties carry: Specular, Remappable_Textures, ZBuffer_Test, Alpha_Texture.
const SHADER_FLAGS_SPECULAR_REMAPPABLE_ZTEST: u64 = (1 << 0) | (1 << 25) | (1 << 31);
const SHADER_FLAGS_ALPHA_ZTEST: u64 = (1 << 8) | (1 << 31);
const SHADER_FLAGS_2_ZWRITE: u64 = 1;

type Vertex = ([f32; 3], [f32; 3], [f32; 2], [f32; 4]);

fn crate_box() -> (Vec<Vertex>, Vec<u64>) {
    let (hx, hy, h) = (CRATE_HALF_X, CRATE_HALF_Y, CRATE_HEIGHT);
    // Each face lists its corners as bottom-left, bottom-right, top-left, top-right seen from outside.
    let faces: [([f32; 3], [[f32; 3]; 4]); 6] = [
        ([0.0, -1.0, 0.0], [[-hx, -hy, 0.0], [hx, -hy, 0.0], [-hx, -hy, h], [hx, -hy, h]]),
        ([0.0, 1.0, 0.0], [[hx, hy, 0.0], [-hx, hy, 0.0], [hx, hy, h], [-hx, hy, h]]),
        ([-1.0, 0.0, 0.0], [[-hx, hy, 0.0], [-hx, -hy, 0.0], [-hx, hy, h], [-hx, -hy, h]]),
        ([1.0, 0.0, 0.0], [[hx, -hy, 0.0], [hx, hy, 0.0], [hx, -hy, h], [hx, hy, h]]),
        ([0.0, 0.0, 1.0], [[-hx, -hy, h], [hx, -hy, h], [-hx, hy, h], [hx, hy, h]]),
        ([0.0, 0.0, -1.0], [[-hx, hy, 0.0], [hx, hy, 0.0], [-hx, -hy, 0.0], [hx, -hy, 0.0]]),
    ];
    let uvs = [[0.0, 1.0], [0.5, 1.0], [0.0, 0.5], [0.5, 0.5]];
    let mut vertices = Vec::new();
    let mut points: Vec<u64> = Vec::new();
    for (normal, corners) in faces {
        let first = vertices.len() as u64;
        if first > 0 {
            // Joining two even-length strips takes the last point twice and the next first point twice.
            points.extend([first - 1, first]);
        }
        for (corner, uv) in corners.into_iter().zip(uvs) {
            vertices.push((corner, normal, uv, [1.0; 4]));
            points.push(vertices.len() as u64 - 1);
        }
    }
    (vertices, points)
}

fn grass_blades() -> (Vec<Vertex>, Vec<u64>) {
    let uvs = [[-0.050_947_63, 0.248_094_26], [0.314_686_06, 0.248_094_26], [0.131_869_24, -0.013_182_044]];
    let mut vertices = Vec::new();
    let mut points: Vec<u64> = Vec::new();
    for blade in 0..6 {
        let angle = blade as f32 * std::f32::consts::PI / 3.0;
        let (sin, cos) = angle.sin_cos();
        let rotate = |x: f32, z: f32| [x * cos, x * sin, z];
        let corners = [(rotate(-65.0, 0.0), [0.4862745, 0.4196079, 0.3568628, 0.0]), (rotate(65.0, 0.0), [0.4862745, 0.4196079, 0.3568628, 0.0]), (rotate(0.0, 90.0), [1.0, 1.0, 1.0, 0.5])];
        let first = vertices.len() as u64;
        if first > 0 {
            // Joining two odd-length strips takes the last point once and the next first point twice.
            points.extend([first - 1, first, first]);
        }
        for ((position, colour), uv) in corners.into_iter().zip(uvs) {
            vertices.push((position, [0.0, 0.0, 1.0], uv, colour));
            points.push(vertices.len() as u64 - 1);
        }
    }
    (vertices, points)
}

fn strips_data(vertices: &[Vertex], strips: &[Vec<u64>], data_flags: u64) -> IndexMap<String, NifValue> {
    let positions: Vec<[f32; 3]> = vertices.iter().map(|v| v.0).collect();
    let (min, max) = positions.iter().fold(([f32::MAX; 3], [f32::MIN; 3]), |(min, max), p| {
        (std::array::from_fn(|i| min[i].min(p[i])), std::array::from_fn(|i| max[i].max(p[i])))
    });
    let center: [f32; 3] = std::array::from_fn(|i| (min[i] + max[i]) / 2.0);
    let radius = positions.iter().map(|p| (0..3).map(|i| (p[i] - center[i]).powi(2)).sum::<f32>().sqrt()).fold(0.0, f32::max);
    let tangent = |n: [f32; 3]| if n[2].abs() > 0.5 { [1.0, 0.0, 0.0] } else { [0.0, 0.0, 1.0] };
    let bitangent = |n: [f32; 3], t: [f32; 3]| [n[1] * t[2] - n[2] * t[1], n[2] * t[0] - n[0] * t[2], n[0] * t[1] - n[1] * t[0]];
    fields([
        ("Num Vertices", NifValue::UInt(vertices.len() as u64)),
        ("Has Vertices", NifValue::Bool(true)),
        ("Vertices", NifValue::Array(positions.iter().map(|p| xyz(p[0], p[1], p[2])).collect())),
        ("BS Data Flags", NifValue::UInt(data_flags)),
        ("Has Normals", NifValue::Bool(true)),
        ("Normals", NifValue::Array(vertices.iter().map(|v| xyz(v.1[0], v.1[1], v.1[2])).collect())),
        ("Tangents", NifValue::Array(vertices.iter().map(|v| { let t = tangent(v.1); xyz(t[0], t[1], t[2]) }).collect())),
        ("Bitangents", NifValue::Array(vertices.iter().map(|v| { let b = bitangent(v.1, tangent(v.1)); xyz(b[0], b[1], b[2]) }).collect())),
        ("Bounding Sphere", NifValue::Struct(fields([("Center", xyz(center[0], center[1], center[2])), ("Radius", NifValue::Float(radius.into()))]))),
        ("Has Vertex Colors", NifValue::Bool(true)),
        ("Vertex Colors", NifValue::Array(vertices.iter().map(|v| rgba(v.3)).collect())),
        ("UV Sets", NifValue::Array(vec![NifValue::Array(vertices.iter().map(|v| uv(v.2)).collect())])),
        ("Consistency Flags", NifValue::UInt(16384)),
        ("Additional Data", NifValue::Ref(-1)),
        ("Num Triangles", NifValue::UInt(strips.iter().map(|s| s.len() as u64 - 2).sum())),
        ("Num Strips", NifValue::UInt(strips.len() as u64)),
        ("Strip Lengths", NifValue::Array(strips.iter().map(|s| NifValue::UInt(s.len() as u64)).collect())),
        ("Has Points", NifValue::Bool(true)),
        ("Points", NifValue::Array(strips.iter().map(|s| NifValue::Array(s.iter().map(|&i| NifValue::UInt(i)).collect())).collect())),
    ])
}

fn set_in_struct(block: &mut crate::model::NifBlock, prefix: &str, entries: &[(&str, NifValue)]) {
    let key = block.fields.keys().find(|key| key.starts_with(prefix)).cloned().expect("the block has the struct");
    let Some(NifValue::Struct(inner)) = block.fields.get_mut(&key) else { panic!("{key} is not a struct") };
    for (name, value) in entries {
        inner.insert((*name).to_string(), value.clone());
    }
}

fn fields<const N: usize>(entries: [(&str, NifValue); N]) -> IndexMap<String, NifValue> {
    entries.into_iter().map(|(key, value)| (key.to_string(), value)).collect()
}

fn string(text: &str) -> NifValue {
    NifValue::String(text.to_string())
}

fn xyz(x: f32, y: f32, z: f32) -> NifValue {
    NifValue::Struct(fields([("x", NifValue::Float(x.into())), ("y", NifValue::Float(y.into())), ("z", NifValue::Float(z.into()))]))
}

fn xyzw(x: f32, y: f32, z: f32, w: f32) -> NifValue {
    NifValue::Struct(fields([("x", NifValue::Float(x.into())), ("y", NifValue::Float(y.into())), ("z", NifValue::Float(z.into())), ("w", NifValue::Float(w.into()))]))
}

fn rgb(r: f32, g: f32, b: f32) -> NifValue {
    NifValue::Struct(fields([("r", NifValue::Float(r.into())), ("g", NifValue::Float(g.into())), ("b", NifValue::Float(b.into()))]))
}

fn rgba(c: [f32; 4]) -> NifValue {
    NifValue::Struct(fields([("r", NifValue::Float(c[0].into())), ("g", NifValue::Float(c[1].into())), ("b", NifValue::Float(c[2].into())), ("a", NifValue::Float(c[3].into()))]))
}

fn uv(uv: [f32; 2]) -> NifValue {
    NifValue::Struct(fields([("u", NifValue::Float(uv[0].into())), ("v", NifValue::Float(uv[1].into()))]))
}
