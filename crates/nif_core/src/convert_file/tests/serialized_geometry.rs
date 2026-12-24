//! The FO76 loader leaves each shape's vertices and triangles as their file bytes (`NifBlock::raw_vertex_layout`)
//! and each NiTransformData block whole. These tests hold that path to the one it replaced, where everything was
//! decoded at load (`DECODE_GEOMETRY_AT_LOAD`): same NIF bytes, same report.
use super::*;
use crate::model::{DECODE_GEOMETRY_AT_LOAD, RawVertexLayout};

const STATIC_COLORED: u64 = 0x3B; // position, UV, normal, tangent, colour: 24 bytes
const STATIC_PLAIN: u64 = 0x1B; // no colour: 20 bytes
const SKINNED: u64 = 0x7B; // with weights and bone indices: 36 bytes

fn vertex_desc(attributes: u64) -> NifValue {
    let stride = RawVertexLayout { sse: false, attributes }.stride() as u64;
    NifValue::UInt(attributes << 44 | stride / 4)
}

fn vertex(position: [f32; 3], u: f64, attributes: u64) -> NifValue {
    let mut fields = IndexMap::from([
        ("Vertex".to_string(), NifValue::Vec3(position)),
        ("Bitangent X".to_string(), NifValue::Float(0.5)),
        ("UV".to_string(), NifValue::Array(vec![NifValue::Float(u), NifValue::Float(0.25)])),
        ("Normal".to_string(), NifValue::Vec3([0.0, 0.0, 1.0])),
        ("Bitangent Y".to_string(), NifValue::Float(-0.5)),
        ("Tangent".to_string(), NifValue::Vec3([1.0, 0.0, 0.0])),
        ("Bitangent Z".to_string(), NifValue::Float(0.0)),
    ]);
    if attributes & 0x20 != 0 {
        fields.insert("Vertex Colors".to_string(), NifValue::Color4([1.0, 0.5, 0.25, 1.0]));
    }
    if attributes & 0x40 != 0 {
        fields.insert(
            "Bone Weights".to_string(),
            NifValue::Array([0.75, 0.25, 0.0, 0.0].into_iter().map(NifValue::Float).collect()),
        );
        fields.insert("Bone Indices".to_string(), NifValue::Array([0, 1, 0, 0].into_iter().map(NifValue::UInt).collect()));
    }
    NifValue::Struct(fields)
}

fn add_shape(nif: &mut NifFile, name: &str, attributes: u64, vertices: Vec<NifValue>, triangles: &[[u64; 3]]) -> usize {
    // A skinned shape is a BSSubIndexTriShape: its "Num Primitives" is written from the triangle count.
    let shape = nif.add_block(if attributes & 0x40 != 0 { "BSSubIndexTriShape" } else { "BSTriShape" }, None);
    let block = &mut nif.blocks[shape];
    block.set_field("Name", NifValue::String(name.to_string()));
    block.set_field("Vertex Desc", vertex_desc(attributes));
    block.set_field("Num Vertices", NifValue::UInt(vertices.len() as u64));
    block.set_field("Num Triangles", NifValue::UInt(triangles.len() as u64));
    block.set_field("Vertex Data", NifValue::Array(vertices));
    block.set_field("Triangles", NifValue::Array(triangles.iter().map(|t| test_triangle(t[0], t[1], t[2])).collect()));
    let children = match nif.blocks[0].get_field("Children") {
        Some(NifValue::Array(children)) => children.iter().cloned().chain([NifValue::Ref(shape as i32)]).collect::<Vec<_>>(),
        _ => vec![NifValue::Ref(shape as i32)],
    };
    nif.blocks[0].set_field("Num Children", NifValue::UInt(children.len() as u64));
    nif.blocks[0].set_field("Children", NifValue::Array(children));
    shape
}

/// Shapes that take every branch of the exact-vertex deduplication: duplicates in a static and a skinned shape,
/// none at all, a zero that differs only in sign, one vertex, an index past the vertices, and two shapes on one skin.
fn fo76_shapes_nif() -> NifFile {
    let mut nif = NifFile::new("fo76");
    let [a, b, c] = [[1.0, 2.0, 3.0], [4.0, 5.0, 6.0], [7.0, 8.0, 9.0]];
    let colored = |position, u| vertex(position, u, STATIC_COLORED);
    add_shape(
        &mut nif,
        "Duplicates",
        STATIC_COLORED,
        vec![colored(a, 0.0), colored(b, 0.0), colored(a, 0.0), colored(c, 0.0), colored(b, 0.0), colored(a, 1.0), colored(a, 0.0)],
        &[[0, 1, 2], [3, 4, 5], [6, 2, 9], [5, 5, 5]],
    );
    add_shape(&mut nif, "Distinct", STATIC_PLAIN, vec![vertex(a, 0.0, STATIC_PLAIN), vertex(b, 0.0, STATIC_PLAIN), vertex(c, 0.0, STATIC_PLAIN)], &[[0, 1, 2]]);
    add_shape(&mut nif, "SignedZero", STATIC_PLAIN, vec![vertex([0.0, 0.0, 1.0], 0.0, STATIC_PLAIN), vertex([-0.0, 0.0, 1.0], 0.0, STATIC_PLAIN), vertex([0.0, 0.0, 1.0], 0.0, STATIC_PLAIN)], &[[0, 1, 2]]);
    add_shape(&mut nif, "Single", STATIC_COLORED, vec![colored(a, 0.0)], &[]);
    let skinned = |position| vertex(position, 0.0, SKINNED);
    let own_skin = nif.add_block("BSSkin::Instance", None);
    let own = add_shape(&mut nif, "OwnSkin", SKINNED, vec![skinned(a), skinned(a), skinned(b), skinned(c), skinned(c)], &[[0, 2, 3], [1, 2, 4]]);
    nif.blocks[own].set_field("Skin", NifValue::Ref(own_skin as i32));
    let shared_skin = nif.add_block("BSSkin::Instance", None);
    for name in ["SharedSkinA", "SharedSkinB"] {
        let shape = add_shape(&mut nif, name, SKINNED, vec![skinned(a), skinned(a), skinned(b)], &[[0, 1, 2]]);
        nif.blocks[shape].set_field("Skin", NifValue::Ref(shared_skin as i32));
    }
    nif
}

/// `src` converted FO76 -> FO4 into `dst`, with geometry decoded at load or left serialized:
/// the bytes written (if any) and everything the report says.
fn converted(src: &Path, dst: &Path, decode_at_load: bool, options: &ConvertFileOptions) -> (Option<Vec<u8>>, String) {
    let _ = std::fs::remove_file(dst);
    DECODE_GEOMETRY_AT_LOAD.set(decode_at_load);
    let result = convert_nif_file(src, dst, "fo76", "fo4", None, options);
    DECODE_GEOMETRY_AT_LOAD.set(false);
    let report = match result {
        Ok(report) => format!(
            "supported={} changes={:?} warnings={:?} errors={:?} dependencies={:?}",
            report.supported,
            report.changes,
            report.warnings,
            report.errors,
            report.final_dependencies.map(|dependencies| dependencies.materials)
        ),
        Err(error) => format!("failed: {error}"),
    };
    (source_vfs::read(dst).ok(), report)
}

#[test]
fn serialized_geometry_deduplicates_to_the_decoded_values() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("shapes.nif");
    std::fs::write(&src, fo76_shapes_nif().to_bytes().unwrap()).unwrap();
    let load = |decode_at_load| {
        DECODE_GEOMETRY_AT_LOAD.set(decode_at_load);
        let nif = NifFile::load_for_header_retarget(&src, "fo4").unwrap();
        DECODE_GEOMETRY_AT_LOAD.set(false);
        nif
    };
    let (mut decoded, mut serialized) = (load(true), load(false));
    assert!(decoded.blocks.iter().all(|block| block.raw_vertex_layout.is_none()));
    assert_eq!(serialized.blocks.iter().filter(|block| block.raw_vertex_data().is_some()).count(), 7);
    let serialized_blocks: u64 = serialized
        .blocks
        .iter()
        .zip(&serialized.header.block_sizes)
        .filter(|(block, _)| block.raw_vertex_layout.is_some())
        .map(|(_, size)| u64::from(*size))
        .sum();
    assert!(serialized_blocks > 0);
    assert_eq!(NifFile::serialized_block_bytes(&src), serialized_blocks);

    let (mut decoded_report, mut serialized_report) = (ConvertFileReport::default(), ConvertFileReport::default());
    deduplicate_fo76_exact_vertices(&mut decoded, &mut decoded_report);
    deduplicate_fo76_exact_vertices(&mut serialized, &mut serialized_report);
    assert_eq!(serialized_report.changes, decoded_report.changes);
    assert_eq!(serialized_report.warnings, decoded_report.warnings);
    assert!(decoded_report.changes[0].contains("collapsed 6 full-payload duplicate(s) across 3 shape(s)"), "{:?}", decoded_report.changes);
    assert!(decoded_report.warnings[0].contains("skipped 2 shape(s) sharing a skin"), "{:?}", decoded_report.warnings);

    assert_eq!(serialized.blocks.iter().filter(|block| block.raw_vertex_data().is_some()).count(), 7);
    serialized.inflate_geometry();
    for (serialized, decoded) in serialized.blocks.iter().zip(&decoded.blocks) {
        assert_eq!(serialized.fields, decoded.fields, "{}", serialized.type_name);
    }
}

#[test]
fn serialized_geometry_converts_to_the_same_fo4_nif() {
    let dir = tempfile::tempdir().unwrap();
    let (src, dst) = (dir.path().join("shapes.nif"), dir.path().join("out.nif"));
    std::fs::write(&src, fo76_shapes_nif().to_bytes().unwrap()).unwrap();
    let options = ConvertFileOptions::default();
    let (decoded_bytes, decoded_report) = converted(&src, &dst, true, &options);
    let (serialized_bytes, serialized_report) = converted(&src, &dst, false, &options);
    assert!(decoded_report.contains("Exact vertex deduplication: collapsed 6"), "{decoded_report}");
    assert_eq!(serialized_report, decoded_report);
    assert!(decoded_bytes.is_some(), "{decoded_report}");
    assert!(serialized_bytes == decoded_bytes, "the FO4 NIF differs");
}

/// NiTransformData blocks as file bytes, one per key layout. Every float is a word a lossy round
/// trip would change: zeros, a denormal, infinities, signalling and quiet NaNs with payloads.
fn transform_data_blocks() -> Vec<Vec<u8>> {
    enum Word {
        Count(u32),
        Floats(usize),
    }
    use Word::{Count, Floats};
    let mut floats = [
        0x0000_0000u32, 0x8000_0000, 0x3F80_0000, 0x0000_0001, 0x7F80_0000, 0xFF80_0000, 0x7F80_0001, 0x7FC0_0000,
        0xFFC1_2345, 0x7F7F_FFFF, 0xC2F6_E979,
    ]
    .into_iter()
    .cycle();
    let layouts: [&[Word]; 5] = [
        // 3 linear quaternion keys, 2 quadratic translations, 2 TBC scales.
        &[Count(3), Count(1), Floats(3 * 5), Count(2), Count(2), Floats(2 * 10), Count(2), Count(3), Floats(2 * 5)],
        // 2 TBC quaternion keys, no translations, 1 linear scale.
        &[Count(2), Count(3), Floats(2 * 8), Count(0), Count(1), Count(1), Floats(2)],
        // XYZ rotations (linear, none, quadratic), 1 linear translation, no scales.
        &[Count(1), Count(4), Count(2), Count(1), Floats(4), Count(0), Count(1), Count(2), Floats(4), Count(1), Count(1), Floats(4), Count(0)],
        // No keys.
        &[Count(0), Count(0), Count(0)],
        // No keys, then four bytes the schema does not read.
        &[Count(0), Count(0), Count(0), Count(0xDEAD_BEEF)],
    ];
    layouts
        .iter()
        .map(|layout| {
            let mut raw = Vec::new();
            for word in *layout {
                match word {
                    Count(count) => raw.extend(count.to_le_bytes()),
                    Floats(n) => (0..*n).for_each(|_| raw.extend(floats.next().unwrap().to_le_bytes())),
                }
            }
            raw
        })
        .collect()
}

#[test]
fn serialized_transform_data_writes_and_converts_like_decoded_keys() {
    let dir = tempfile::tempdir().unwrap();
    let (src, dst) = (dir.path().join("keys.nif"), dir.path().join("out.nif"));
    let raw_blocks = transform_data_blocks();
    let mut source = NifFile::new("fo76");
    for raw in &raw_blocks {
        // Each on its own controller of the root, so the conversion keeps it.
        let data = source.blocks.len();
        source.blocks.push(NifBlock { remainder: raw.clone(), ..NifBlock::new(data, "NiTransformData") });
        let interpolator =
            source.add_block("NiTransformInterpolator", Some(IndexMap::from([("Data".to_string(), NifValue::Ref(data as i32))])));
        let next = source.blocks[0].get_field("Controller").cloned().unwrap_or(NifValue::Ref(-1));
        let controller = source.add_block(
            "NiTransformController",
            Some(IndexMap::from([
                ("Next Controller".to_string(), next),
                ("Target".to_string(), NifValue::Ref(0)),
                ("Interpolator".to_string(), NifValue::Ref(interpolator as i32)),
            ])),
        );
        source.blocks[0].set_field("Controller", NifValue::Ref(controller as i32));
    }
    source.rebuild_header();
    std::fs::write(&src, source.to_bytes().unwrap()).unwrap();

    let load = |decode_at_load| {
        DECODE_GEOMETRY_AT_LOAD.set(decode_at_load);
        let nif = NifFile::load_for_header_retarget(&src, "fo4").unwrap();
        DECODE_GEOMETRY_AT_LOAD.set(false);
        nif
    };
    let (mut decoded, mut serialized) = (load(true), load(false));
    let transform_data = |nif: &NifFile| nif.blocks.iter().filter(|block| block.type_name == "NiTransformData").cloned().collect::<Vec<_>>();
    assert!(transform_data(&decoded).iter().take(4).all(|block| !block.fields.is_empty() && block.remainder.is_empty()));
    assert!(transform_data(&serialized).iter().all(|block| block.fields.is_empty()));
    assert_eq!(NifFile::serialized_block_bytes(&src), raw_blocks.iter().map(|raw| raw.len() as u64).sum::<u64>());
    assert_eq!(transform_data(&serialized).into_iter().map(|block| block.remainder).collect::<Vec<_>>(), raw_blocks);

    assert!(serialized.to_bytes().unwrap() == decoded.to_bytes().unwrap(), "the written NIF differs");
    for (serialized, decoded) in serialized.blocks.iter_mut().zip(&decoded.blocks) {
        assert_eq!(serialized.inflate_transform_data(), serialized.type_name == "NiTransformData");
        assert_eq!(serialized.content_hash(), decoded.content_hash(), "{}", serialized.type_name);
        assert_eq!(format!("{:?}", serialized.fields), format!("{:?}", decoded.fields));
    }

    let options = ConvertFileOptions::default();
    let (decoded_bytes, decoded_report) = converted(&src, &dst, true, &options);
    let (serialized_bytes, serialized_report) = converted(&src, &dst, false, &options);
    assert_eq!(serialized_report, decoded_report);
    assert!(serialized_bytes == decoded_bytes, "the FO4 NIF differs");
    let written = decoded_bytes.expect(&decoded_report);
    assert!(written.windows(raw_blocks[0].len()).any(|window| window == raw_blocks[0]), "the keys did not reach the FO4 NIF");
}
