use indexmap::IndexMap;
use nif_core_native::model::{NifFile, NifValue};
use nif_core_native::skin::bone_remap::{
    BoneEntry, SkeletonMap, VertexInfluences, redistribute_unmapped,
};
use nif_core_native::skin::pack::{
    pack_skinned_vertex_data, recompute_tangents_lengyel, vertex_desc_skinned,
};
use nif_core_native::skin::source::{
    LegacyPartition, LegacySkinKind, SkinTransform, fold_partitions_to_global, parse_skin_chain,
};
use nif_core_native::skin::weight_transfer::{MorphTransferConfig, transfer_morph_weights};
use nif_core_native::skin::{convert_legacy_skin, first_person::extract_arm_subset};
use std::path::PathBuf;

fn translation_maps_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../conversion/src/embedded/translation_maps")
}

#[test]
fn unmapped_weights_redistribute_or_drop_to_root() {
    let bones = vec![
        BoneEntry {
            name: "Bip01 Pelvis".into(),
            parent: -1,
        },
        BoneEntry {
            name: "Bip01 BogusBone".into(),
            parent: 0,
        },
    ];
    let mut influences = vec![VertexInfluences {
        slots: vec![(0, 0.6), (1, 0.4)],
    }];

    let dir = translation_maps_dir();
    let map = SkeletonMap::load(&dir, "fnv", "fo4").expect("load map");
    let report = redistribute_unmapped(&mut influences, &bones, &map);

    assert_eq!(influences[0].slots.len(), 1);
    assert_eq!(influences[0].slots[0].0, 0);
    assert!((influences[0].slots[0].1 - 1.0).abs() < 1e-5);
    assert_eq!(report.dropped_unmapped, vec!["Bip01 BogusBone"]);
    assert_eq!(report.weights_redistributed, 1);

    let bones = vec![
        BoneEntry {
            name: "BogusRoot".into(),
            parent: -1,
        },
        BoneEntry {
            name: "BogusChild".into(),
            parent: 0,
        },
    ];
    let mut influences = vec![VertexInfluences {
        slots: vec![(0, 0.5), (1, 0.5)],
    }];

    let dir = translation_maps_dir();
    let map = SkeletonMap::load(&dir, "fnv", "fo4").expect("load map");
    let report = redistribute_unmapped(&mut influences, &bones, &map);

    assert!(influences[0].slots.is_empty());
    assert_eq!(report.dropped_unmapped.len(), 2);
}

fn make_minimal_skinned_nif() -> (NifFile, usize) {
    let mut nif = NifFile::new("fnv");

    let mut pelvis = IndexMap::new();
    pelvis.insert("Name".into(), NifValue::String("Bip01 Pelvis".into()));
    let pelvis_id = nif.add_block("NiNode", Some(pelvis));

    let mut spine = IndexMap::new();
    spine.insert("Name".into(), NifValue::String("Bip01 Spine".into()));
    let spine_id = nif.add_block("NiNode", Some(spine));
    let pelvis = nif.blocks.get_mut(pelvis_id).expect("pelvis node");
    pelvis.set_field("Num Children", NifValue::UInt(1));
    pelvis.set_field(
        "Children",
        NifValue::Array(vec![NifValue::Ref(spine_id as i32)]),
    );

    let mut skin_data = IndexMap::new();
    skin_data.insert("Num Bones".into(), NifValue::UInt(2));
    skin_data.insert("Has Vertex Weights".into(), NifValue::Bool(true));
    let skin_data_id = nif.add_block("NiSkinData", Some(skin_data));

    let mut skin_partition = IndexMap::new();
    skin_partition.insert("Num Partitions".into(), NifValue::UInt(0));
    skin_partition.insert("Partitions".into(), NifValue::Array(Vec::new()));
    let skin_partition_id = nif.add_block("NiSkinPartition", Some(skin_partition));

    let mut skin_instance = IndexMap::new();
    skin_instance.insert("Data".into(), NifValue::Ref(skin_data_id as i32));
    skin_instance.insert(
        "Skin Partition".into(),
        NifValue::Ref(skin_partition_id as i32),
    );
    skin_instance.insert("Skeleton Root".into(), NifValue::Ref(0));
    skin_instance.insert("Num Bones".into(), NifValue::UInt(2));
    skin_instance.insert(
        "Bones".into(),
        NifValue::Array(vec![
            NifValue::Ref(pelvis_id as i32),
            NifValue::Ref(spine_id as i32),
        ]),
    );
    let skin_instance_id = nif.add_block("NiSkinInstance", Some(skin_instance));

    let mut shape = IndexMap::new();
    shape.insert("Name".into(), NifValue::String("UpperBody".into()));
    shape.insert(
        "Skin Instance".into(),
        NifValue::Ref(skin_instance_id as i32),
    );
    let shape_id = nif.add_block("NiTriShape", Some(shape));

    (nif, shape_id)
}

fn make_convertible_legacy_skin_nif() -> (NifFile, usize) {
    let (mut nif, shape_id) = make_minimal_skinned_nif();
    let vertex_data = vec![
        vertex_entry([0.0, 0.0, 0.0]),
        vertex_entry([1.0, 0.0, 0.0]),
        vertex_entry([0.0, 1.0, 0.0]),
    ];
    let triangles = vec![triangle_value([0, 1, 2])];
    if let Some(shape) = nif.blocks.get_mut(shape_id) {
        shape.set_field("Vertex Data", NifValue::Array(vertex_data));
        shape.set_field("Triangles", NifValue::Array(triangles));
        shape.set_field("Num Vertices", NifValue::UInt(3));
        shape.set_field("Num Triangles", NifValue::UInt(1));
    }

    let instance_id = match nif
        .get_block(shape_id)
        .and_then(|shape| shape.get_field("Skin Instance"))
    {
        Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
        other => panic!("unexpected skin instance ref: {other:?}"),
    };
    let partition_id = match nif
        .get_block(instance_id)
        .and_then(|instance| instance.get_field("Skin Partition"))
    {
        Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
        other => panic!("unexpected partition ref: {other:?}"),
    };
    let partition = NifValue::Struct(fields([
        ("Body Part", NifValue::UInt(0)),
        (
            "Vertex Map",
            NifValue::Array(vec![
                NifValue::UInt(0),
                NifValue::UInt(1),
                NifValue::UInt(2),
            ]),
        ),
        (
            "Bone Indices",
            NifValue::Array(vec![
                NifValue::Array(vec![
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                ]),
                NifValue::Array(vec![
                    NifValue::UInt(1),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                ]),
                NifValue::Array(vec![
                    NifValue::UInt(1),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                ]),
            ]),
        ),
        (
            "Vertex Weights",
            NifValue::Array(vec![
                NifValue::Array(vec![
                    NifValue::Float(1.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                ]),
                NifValue::Array(vec![
                    NifValue::Float(1.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                ]),
                NifValue::Array(vec![
                    NifValue::Float(1.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                ]),
            ]),
        ),
        (
            "Bones",
            NifValue::Array(vec![NifValue::UInt(0), NifValue::UInt(1)]),
        ),
        (
            "Triangles",
            NifValue::Array(vec![triangle_value([0, 1, 2])]),
        ),
    ]));
    let partition_block = nif.blocks.get_mut(partition_id).expect("partition block");
    partition_block.set_field("Num Partitions", NifValue::UInt(1));
    partition_block.set_field("Partitions", NifValue::Array(vec![partition]));

    (nif, shape_id)
}

fn add_convertible_shape_sharing_skin_bones(nif: &mut NifFile, shape_id: usize) -> usize {
    let instance_id = skin_instance_id(nif, shape_id);
    let bones = nif
        .get_block(instance_id)
        .and_then(|instance| instance.get_field("Bones"))
        .cloned()
        .expect("bones");
    let mut skin_data = IndexMap::new();
    skin_data.insert("Num Bones".into(), NifValue::UInt(2));
    skin_data.insert("Has Vertex Weights".into(), NifValue::Bool(true));
    let skin_data_id = nif.add_block("NiSkinData", Some(skin_data));

    let partition = NifValue::Struct(fields([
        ("Body Part", NifValue::UInt(0)),
        (
            "Vertex Map",
            NifValue::Array(vec![
                NifValue::UInt(0),
                NifValue::UInt(1),
                NifValue::UInt(2),
            ]),
        ),
        (
            "Bone Indices",
            NifValue::Array(vec![
                NifValue::Array(vec![
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                ]),
                NifValue::Array(vec![
                    NifValue::UInt(1),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                ]),
                NifValue::Array(vec![
                    NifValue::UInt(1),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                ]),
            ]),
        ),
        (
            "Vertex Weights",
            NifValue::Array(vec![
                NifValue::Array(vec![
                    NifValue::Float(1.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                ]),
                NifValue::Array(vec![
                    NifValue::Float(1.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                ]),
                NifValue::Array(vec![
                    NifValue::Float(1.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                ]),
            ]),
        ),
        (
            "Bones",
            NifValue::Array(vec![NifValue::UInt(0), NifValue::UInt(1)]),
        ),
        (
            "Triangles",
            NifValue::Array(vec![triangle_value([0, 1, 2])]),
        ),
    ]));
    let skin_partition_id = nif.add_block(
        "NiSkinPartition",
        Some(fields([
            ("Num Partitions", NifValue::UInt(1)),
            ("Partitions", NifValue::Array(vec![partition])),
        ])),
    );

    let skin_instance_id = nif.add_block(
        "NiSkinInstance",
        Some(fields([
            ("Data", NifValue::Ref(skin_data_id as i32)),
            ("Skin Partition", NifValue::Ref(skin_partition_id as i32)),
            ("Skeleton Root", NifValue::Ref(0)),
            ("Num Bones", NifValue::UInt(2)),
            ("Bones", bones),
        ])),
    );
    nif.add_block(
        "NiTriShape",
        Some(fields([
            ("Name", NifValue::String("LowerBody".into())),
            ("Skin Instance", NifValue::Ref(skin_instance_id as i32)),
            (
                "Vertex Data",
                NifValue::Array(vec![
                    vertex_entry([0.0, 0.0, 1.0]),
                    vertex_entry([1.0, 0.0, 1.0]),
                    vertex_entry([0.0, 1.0, 1.0]),
                ]),
            ),
            (
                "Triangles",
                NifValue::Array(vec![triangle_value([0, 1, 2])]),
            ),
            ("Num Vertices", NifValue::UInt(3)),
            ("Num Triangles", NifValue::UInt(1)),
        ])),
    )
}

fn skin_instance_id(nif: &NifFile, shape_id: usize) -> usize {
    match nif
        .get_block(shape_id)
        .and_then(|shape| shape.get_field("Skin Instance"))
    {
        Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
        other => panic!("unexpected skin instance ref: {other:?}"),
    }
}

fn skin_data_id(nif: &NifFile, shape_id: usize) -> usize {
    let instance_id = skin_instance_id(nif, shape_id);
    match nif
        .get_block(instance_id)
        .and_then(|instance| instance.get_field("Data"))
    {
        Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
        other => panic!("unexpected skin data ref: {other:?}"),
    }
}

fn skin_partition_id(nif: &NifFile, shape_id: usize) -> usize {
    let instance_id = skin_instance_id(nif, shape_id);
    match nif
        .get_block(instance_id)
        .and_then(|instance| instance.get_field("Skin Partition"))
    {
        Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
        other => panic!("unexpected partition ref: {other:?}"),
    }
}

fn skin_transform_value(translation: [f32; 3]) -> NifValue {
    skin_transform_value_with_rotation(
        translation,
        [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
    )
}

fn skin_transform_value_with_rotation(translation: [f32; 3], rotation: [[f32; 3]; 3]) -> NifValue {
    NifValue::Struct(fields([
        ("Translation", NifValue::Vec3(translation)),
        (
            "Rotation",
            NifValue::Struct(fields([
                ("m11", NifValue::Float(rotation[0][0] as f64)),
                ("m21", NifValue::Float(rotation[0][1] as f64)),
                ("m31", NifValue::Float(rotation[0][2] as f64)),
                ("m12", NifValue::Float(rotation[1][0] as f64)),
                ("m22", NifValue::Float(rotation[1][1] as f64)),
                ("m32", NifValue::Float(rotation[1][2] as f64)),
                ("m13", NifValue::Float(rotation[2][0] as f64)),
                ("m23", NifValue::Float(rotation[2][1] as f64)),
                ("m33", NifValue::Float(rotation[2][2] as f64)),
            ])),
        ),
        ("Scale", NifValue::Float(1.0)),
    ]))
}

fn bone_data_value(translation: [f32; 3], weights: Vec<NifValue>) -> NifValue {
    NifValue::Struct(fields([
        ("Skin Transform", skin_transform_value(translation)),
        ("Vertex Weights", NifValue::Array(weights)),
    ]))
}

fn bone_weight_value(vertex_index: u32, weight: f32) -> NifValue {
    NifValue::Struct(fields([
        ("Index", NifValue::UInt(vertex_index as u64)),
        ("Weight", NifValue::Float(weight as f64)),
    ]))
}

#[test]
fn parse_skin_chain_captures_bones_weights_and_dismember() {
    let (nif, shape_id) = make_minimal_skinned_nif();

    let parsed = parse_skin_chain(&nif, shape_id)
        .expect("parse succeeds")
        .expect("skin chain exists");
    let expected_instance = match nif
        .get_block(shape_id)
        .and_then(|shape| shape.get_field("Skin Instance"))
    {
        Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
        other => panic!("unexpected skin instance ref: {other:?}"),
    };
    let expected_data = match nif
        .get_block(expected_instance)
        .and_then(|instance| instance.get_field("Data"))
    {
        Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
        other => panic!("unexpected skin data ref: {other:?}"),
    };
    let expected_partition = match nif
        .get_block(expected_instance)
        .and_then(|instance| instance.get_field("Skin Partition"))
    {
        Some(NifValue::Ref(reference)) if *reference >= 0 => Some(*reference as usize),
        other => panic!("unexpected skin partition ref: {other:?}"),
    };

    assert_eq!(parsed.kind, LegacySkinKind::NonArmor);
    assert_eq!(parsed.instance_block_id, expected_instance);
    assert_eq!(parsed.skin_data_block_id, expected_data);
    assert_eq!(parsed.skin_partition_block_id, expected_partition);
    assert_eq!(parsed.bones.len(), 2);
    assert_eq!(parsed.bones[0].name, "Bip01 Pelvis");
    assert_eq!(parsed.bones[1].name, "Bip01 Spine");
    assert_eq!(parsed.bones[0].parent, -1);
    assert_eq!(parsed.bones[1].parent, 0);
    assert_eq!(parsed.skin_transform, SkinTransform::identity());

    let (mut nif, shape_id) = make_minimal_skinned_nif();
    let skin_data_id = skin_data_id(&nif, shape_id);
    let skin_data = nif.blocks.get_mut(skin_data_id).expect("skin data");
    skin_data.set_field("Skin Transform", skin_transform_value([2.0, 0.0, 0.0]));
    skin_data.set_field(
        "Bone List",
        NifValue::Array(vec![
            bone_data_value(
                [1.0, 0.0, 0.0],
                vec![bone_weight_value(0, 0.25), bone_weight_value(1, 1.0)],
            ),
            bone_data_value([0.0, 3.0, 0.0], vec![bone_weight_value(0, 0.75)]),
        ]),
    );

    let parsed = parse_skin_chain(&nif, shape_id)
        .expect("parse succeeds")
        .expect("skin chain exists");

    assert_eq!(parsed.skin_transform.translation, [2.0, 0.0, 0.0]);
    assert_eq!(parsed.bone_transforms[0].translation, [1.0, 0.0, 0.0]);
    assert_eq!(parsed.bone_transforms[1].translation, [0.0, 3.0, 0.0]);
    assert_eq!(parsed.data_influences[0].slots, vec![(0, 0.25), (1, 0.75)]);
    assert_eq!(parsed.data_influences[1].slots, vec![(0, 1.0)]);

    let (mut nif, shape_id) = make_minimal_skinned_nif();
    let instance_id = match nif
        .get_block(shape_id)
        .and_then(|shape| shape.get_field("Skin Instance"))
    {
        Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
        other => panic!("unexpected skin instance ref: {other:?}"),
    };
    let instance = nif.blocks.get_mut(instance_id).expect("instance exists");
    instance.type_name = "BSDismemberSkinInstance".to_string();

    let parsed = parse_skin_chain(&nif, shape_id)
        .expect("parse succeeds")
        .expect("skin chain exists");

    assert_eq!(parsed.kind, LegacySkinKind::Armor);
}

#[test]
fn fold_partitions_merge_and_clamp_influences() {
    let parts = vec![
        LegacyPartition {
            body_part: 0,
            vertex_map: vec![0, 1, 2],
            influences: vec![vec![(0, 1.0)], vec![(0, 0.5), (1, 0.5)], vec![(0, 1.0)]],
            bones: vec![10, 11],
            triangles: Vec::new(),
        },
        LegacyPartition {
            body_part: 0,
            vertex_map: vec![2, 3, 4],
            influences: vec![vec![(0, 1.0)], vec![(1, 1.0)], vec![(0, 0.7), (1, 0.3)]],
            bones: vec![11, 12],
            triangles: Vec::new(),
        },
    ];

    let folded = fold_partitions_to_global(&parts, 5);

    assert_eq!(folded.len(), 5);
    assert_eq!(folded[0].slots, vec![(10, 1.0)]);
    assert_eq!(folded[1].slots, vec![(10, 0.5), (11, 0.5)]);
    let vertex_two = &folded[2].slots;
    assert_eq!(vertex_two.len(), 2);
    let total: f32 = vertex_two.iter().map(|(_, weight)| *weight).sum();
    assert!((total - 1.0).abs() < 1e-5);
    assert!(
        vertex_two
            .iter()
            .any(|(bone, weight)| *bone == 10 && (*weight - 0.5).abs() < 1e-5)
    );
    assert!(
        vertex_two
            .iter()
            .any(|(bone, weight)| *bone == 11 && (*weight - 0.5).abs() < 1e-5)
    );

    let parts = vec![LegacyPartition {
        body_part: 0,
        vertex_map: vec![0],
        influences: vec![vec![(0, 0.05), (1, 0.10), (2, 0.20), (3, 0.30), (4, 0.35)]],
        bones: vec![100, 101, 102, 103, 104],
        triangles: Vec::new(),
    }];

    let folded = fold_partitions_to_global(&parts, 1);

    assert_eq!(folded[0].slots.len(), 4);
    let total: f32 = folded[0].slots.iter().map(|(_, weight)| *weight).sum();
    assert!((total - 1.0).abs() < 1e-5);
    assert!(folded[0].slots.iter().all(|(bone, _)| *bone != 100));
}

#[test]
fn skinned_vertex_layout_and_packing() {
    // Values taken from vanilla FO4 skinned meshes, which are uniform across
    // meshes/armor: flags 0x5b at 32 bytes/vertex, 0x7b at 36 with colors at 20.
    for (has_colors, want_flags, want_stride, want_color_offset, want_skin_offset) in
        [(false, 0x5b, 32, 0, 20), (true, 0x7b, 36, 20, 24)]
    {
        let desc = vertex_desc_skinned(has_colors);
        assert_eq!((desc & 0xF) as u32 * 4, want_stride, "stride");
        assert_eq!(((desc >> 44) & 0xFFFFF) as u32, want_flags, "flags");
        assert_eq!(((desc >> 8) & 0xF) as u32 * 4, 8, "uv offset");
        assert_eq!(((desc >> 16) & 0xF) as u32 * 4, 12, "normal offset");
        assert_eq!(((desc >> 20) & 0xF) as u32 * 4, 16, "tangent offset");
        assert_eq!(
            ((desc >> 24) & 0xF) as u32 * 4,
            want_color_offset,
            "color offset"
        );
        assert_eq!(
            ((desc >> 28) & 0xF) as u32 * 4,
            want_skin_offset,
            "skin offset"
        );
    }

    {
        let positions = vec![[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0]];
        let normals = vec![[0.0, 0.0, 1.0], [0.0, 0.0, 1.0]];
        let tangents = vec![[1.0, 0.0, 0.0], [1.0, 0.0, 0.0]];
        let bitangents = vec![[0.0, 1.0, 0.0], [0.0, 1.0, 0.0]];
        let uvs = vec![[0.0_f32, 0.0], [1.0, 0.0]];
        let influences = vec![
            VertexInfluences {
                slots: vec![(0, 1.0)],
            },
            VertexInfluences {
                slots: vec![(0, 0.5), (1, 0.5)],
            },
        ];

        let entries = pack_skinned_vertex_data(
            &positions,
            &normals,
            &tangents,
            &bitangents,
            &uvs,
            None,
            &influences,
        );

        assert_eq!(entries.len(), 2);
        for entry in &entries {
            let NifValue::Struct(fields) = entry else {
                panic!("not a struct");
            };
            let bi = fields.get("Bone Indices").expect("Bone Indices");
            let bw = fields.get("Bone Weights").expect("Bone Weights");
            assert!(matches!(bi, NifValue::Array(a) if a.len() == 4));
            assert!(matches!(bw, NifValue::Array(a) if a.len() == 4));
        }
    }
}

#[test]
fn tangents_for_simple_xy_quad_align_with_uv_axes() {
    let positions = vec![
        [0.0_f32, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 0.0],
    ];
    let normals = vec![[0.0_f32, 0.0, 1.0]; 4];
    let uvs = vec![[0.0_f32, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let triangles = vec![[0u32, 1, 2], [0, 2, 3]];

    let (tangents, bitangents) = recompute_tangents_lengyel(&positions, &normals, &uvs, &triangles);
    assert_eq!(tangents.len(), 4);
    for tangent in &tangents {
        assert!(tangent[0] > 0.9, "expected +X tangent, got {:?}", tangent);
    }
    for bitangent in &bitangents {
        assert!(
            bitangent[1] > 0.9,
            "expected +Y bitangent, got {:?}",
            bitangent
        );
    }
}

#[test]
fn convert_legacy_skin_promotes_shapes_and_keeps_rig_structure() {
    let (mut nif, _) = make_convertible_legacy_skin_nif();
    let dir = translation_maps_dir();

    let report = convert_legacy_skin(&mut nif, &dir, None, 0.5).expect("convert skin");

    assert_eq!(report.shapes_skinned, 1);
    assert_eq!(report.vertices_repacked, 3);
    assert!(
        nif.blocks
            .iter()
            .any(|block| block.type_name == "BSSubIndexTriShape")
    );
    assert!(
        nif.blocks
            .iter()
            .any(|block| block.type_name == "BSSkin::Instance")
    );
    assert!(nif.blocks.iter().all(|block| !matches!(
        block.type_name.as_str(),
        "NiSkinInstance" | "NiSkinData" | "NiSkinPartition"
    )));

    let (mut nif, shape_id) = make_convertible_legacy_skin_nif();
    let instance_id = skin_instance_id(&nif, shape_id);
    let source_root = match nif
        .get_block(instance_id)
        .and_then(|instance| instance.get_field("Bones"))
    {
        Some(NifValue::Array(bones)) => match bones.first() {
            Some(NifValue::Ref(reference)) if *reference >= 0 => *reference,
            other => panic!("unexpected root bone ref: {other:?}"),
        },
        other => panic!("unexpected bones array: {other:?}"),
    };
    assert_ne!(source_root, 0);
    nif.blocks[instance_id].set_field("Skeleton Root", NifValue::Ref(source_root));

    let dir = translation_maps_dir();
    convert_legacy_skin(&mut nif, &dir, None, 0.5).expect("convert skin");

    let shape = nif
        .blocks
        .iter()
        .find(|block| block.type_name == "BSSubIndexTriShape")
        .expect("converted shape");
    let skin_id = match shape.get_field("Skin") {
        Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
        other => panic!("unexpected converted skin ref: {other:?}"),
    };
    let skeleton_root = match nif
        .get_block(skin_id)
        .and_then(|skin| skin.get_field("Skeleton Root"))
    {
        Some(NifValue::Ref(reference)) if *reference >= 0 => *reference,
        other => panic!("unexpected converted skeleton root: {other:?}"),
    };

    assert_ne!(skeleton_root, 0);
    let root = nif.get_block(skeleton_root as usize).expect("root block");
    assert_eq!(root.type_name, "NiNode");

    let (mut nif, first_shape_id) = make_convertible_legacy_skin_nif();
    add_convertible_shape_sharing_skin_bones(&mut nif, first_shape_id);
    let dir = translation_maps_dir();

    let report = convert_legacy_skin(&mut nif, &dir, None, 0.5).expect("convert skin");

    assert_eq!(report.shapes_skinned, 2);
    let converted_shapes = nif
        .blocks
        .iter()
        .filter(|block| block.type_name == "BSSubIndexTriShape")
        .collect::<Vec<_>>();
    assert_eq!(converted_shapes.len(), 2);
    assert!(converted_shapes.iter().all(|shape| {
        matches!(shape.get_field("Skin"), Some(NifValue::Ref(reference)) if *reference >= 0)
    }));

    let (mut nif, shape_id) = make_minimal_skinned_nif();
    let instance_id = skin_instance_id(&nif, shape_id);
    nif.blocks[instance_id].type_name = "BSDismemberSkinInstance".to_string();

    if let Some(shape) = nif.blocks.get_mut(shape_id) {
        shape.set_field(
            "Vertex Data",
            NifValue::Array(vec![
                vertex_entry([0.0, 0.0, 0.0]),
                vertex_entry([1.0, 0.0, 0.0]),
                vertex_entry([0.0, 1.0, 0.0]),
                vertex_entry([1.0, 1.0, 0.0]),
            ]),
        );
        shape.set_field(
            "Triangles",
            NifValue::Array(vec![triangle_value([0, 1, 2]), triangle_value([1, 3, 2])]),
        );
        shape.set_field("Num Vertices", NifValue::UInt(4));
        shape.set_field("Num Triangles", NifValue::UInt(2));
    }

    let partition = |body_part: u16, vertex_map: Vec<u32>| {
        let bone_rows = (0..vertex_map.len())
            .map(|_| {
                NifValue::Array(vec![
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                    NifValue::UInt(0),
                ])
            })
            .collect::<Vec<_>>();
        let weight_rows = (0..vertex_map.len())
            .map(|_| {
                NifValue::Array(vec![
                    NifValue::Float(1.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                    NifValue::Float(0.0),
                ])
            })
            .collect::<Vec<_>>();
        NifValue::Struct(fields([
            ("Body Part", NifValue::UInt(body_part as u64)),
            (
                "Vertex Map",
                NifValue::Array(
                    vertex_map
                        .into_iter()
                        .map(|index| NifValue::UInt(index as u64))
                        .collect(),
                ),
            ),
            ("Bone Indices", NifValue::Array(bone_rows)),
            ("Vertex Weights", NifValue::Array(weight_rows)),
            ("Bones", NifValue::Array(vec![NifValue::UInt(0)])),
            (
                "Triangles",
                NifValue::Array(vec![triangle_value([0, 1, 2])]),
            ),
        ]))
    };

    let partition_id = skin_partition_id(&nif, shape_id);
    let partition_block = nif.blocks.get_mut(partition_id).expect("partition block");
    partition_block.set_field("Num Partitions", NifValue::UInt(2));
    partition_block.set_field(
        "Partitions",
        NifValue::Array(vec![
            partition(0, vec![0, 1, 2]),
            partition(2, vec![1, 3, 2]),
        ]),
    );

    let dir = translation_maps_dir();
    let report = convert_legacy_skin(&mut nif, &dir, None, 0.5).expect("convert skin");

    assert_eq!(report.shapes_skinned, 1);
    let shape = nif
        .blocks
        .iter()
        .find(|block| block.type_name == "BSSubIndexTriShape")
        .expect("converted shape");
    assert_eq!(
        shape.get_field("Num Segments").map(NifValue::as_i64),
        Some(2)
    );
    let segments = match shape.get_field("Segment") {
        Some(NifValue::Array(segments)) => segments,
        other => panic!("expected segment array, got {other:?}"),
    };
    let user_indices = segments
        .iter()
        .filter_map(|value| match value {
            NifValue::Struct(fields) => fields.get("User Index").map(NifValue::as_i64),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(user_indices, vec![32, 34]);
    assert_fo4_segment_invariant(shape);

    // FO4 has no BSDismemberSkinInstance RTTI entry; an armor-kind source must still land on BSSkin::Instance, with
    // dismemberment carried by the segments asserted above. The Skyrim block type fails the whole NIF load in game.
    assert!(
        nif.blocks
            .iter()
            .all(|block| block.type_name != "BSDismemberSkinInstance"),
        "armor skin left a BSDismemberSkinInstance in FO4 output"
    );
    assert!(
        nif.blocks
            .iter()
            .any(|block| block.type_name == "BSSkin::Instance"),
        "armor skin did not emit a BSSkin::Instance"
    );
}

#[test]
fn convert_legacy_skin_weight_fallbacks() {
    let (mut nif, shape_id) = make_convertible_legacy_skin_nif();
    let instance_id = skin_instance_id(&nif, shape_id);
    let bone_ids = match nif
        .get_block(instance_id)
        .and_then(|instance| instance.get_field("Bones"))
    {
        Some(NifValue::Array(bones)) => bones
            .iter()
            .filter_map(|value| match value {
                NifValue::Ref(reference) if *reference >= 0 => Some(*reference as usize),
                _ => None,
            })
            .collect::<Vec<_>>(),
        other => panic!("unexpected bones array: {other:?}"),
    };
    for (index, bone_id) in bone_ids.into_iter().enumerate() {
        nif.blocks[bone_id].set_field("Name", NifValue::String(format!("BogusBone{index}")));
    }

    let dir = translation_maps_dir();
    let report = convert_legacy_skin(&mut nif, &dir, None, 0.5).expect("convert skin");

    assert_eq!(report.shapes_skinned, 0);
    assert_eq!(report.vertices_repacked, 3);
    assert!(
        nif.blocks
            .iter()
            .all(|block| block.type_name != "BSSkin::Instance")
    );

    let shape = nif
        .blocks
        .iter()
        .find(|block| block.type_name == "BSSubIndexTriShape")
        .expect("converted static shape");
    assert!(matches!(shape.get_field("Skin"), Some(NifValue::Ref(-1))));
    assert!(matches!(
        shape.get_field("Skin Instance"),
        Some(NifValue::Ref(-1))
    ));
    let vertex_desc = shape
        .get_field("Vertex Desc")
        .map(NifValue::as_i64)
        .expect("vertex desc");
    assert_eq!((vertex_desc >> 44) & 0x0040, 0);
    assert_eq!(vertex_desc & 0xF, 5);

    let vertices = match shape.get_field("Vertex Data") {
        Some(NifValue::Array(vertices)) => vertices,
        other => panic!("unexpected vertex data: {other:?}"),
    };
    let first = match vertices.first() {
        Some(NifValue::Struct(fields)) => fields,
        other => panic!("unexpected vertex: {other:?}"),
    };
    assert!(!first.contains_key("Bone Indices"));
    assert!(!first.contains_key("Bone Weights"));
    assert_fo4_segment_invariant(shape);

    let (mut nif, shape_id) = make_convertible_legacy_skin_nif();
    let instance_id = skin_instance_id(&nif, shape_id);
    let child_bone_id = match nif
        .get_block(instance_id)
        .and_then(|instance| instance.get_field("Bones"))
    {
        Some(NifValue::Array(bones)) => match bones.get(1) {
            Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
            other => panic!("unexpected child bone ref: {other:?}"),
        },
        other => panic!("unexpected bones array: {other:?}"),
    };
    nif.blocks[child_bone_id].set_field("Name", NifValue::String("Bip01 BogusBone".to_string()));

    let dir = translation_maps_dir();
    let report = convert_legacy_skin(&mut nif, &dir, None, 0.5).expect("convert skin");

    assert_eq!(report.shapes_skinned, 1);
    assert_eq!(report.bones_dropped_unmapped, 1);
    assert_eq!(report.weights_redistributed, 2);

    {
        let (mut nif, shape_id) = make_minimal_skinned_nif();
        if let Some(shape) = nif.blocks.get_mut(shape_id) {
            shape.set_field(
                "Vertex Data",
                NifValue::Array(vec![
                    vertex_entry([0.0, 0.0, 0.0]),
                    vertex_entry([1.0, 0.0, 0.0]),
                    vertex_entry([0.0, 1.0, 0.0]),
                ]),
            );
            shape.set_field(
                "Triangles",
                NifValue::Array(vec![triangle_value([0, 1, 2])]),
            );
            shape.set_field("Num Vertices", NifValue::UInt(3));
            shape.set_field("Num Triangles", NifValue::UInt(1));
        }
        let skin_data_id = skin_data_id(&nif, shape_id);
        let skin_data = nif.blocks.get_mut(skin_data_id).expect("skin data");
        skin_data.set_field("Skin Transform", skin_transform_value([10.0, 0.0, 0.0]));
        let second_rotation = [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
        skin_data.set_field(
            "Bone List",
            NifValue::Array(vec![
                bone_data_value([0.0, 0.0, 0.0], vec![bone_weight_value(0, 1.0)]),
                NifValue::Struct(fields([
                    (
                        "Skin Transform",
                        skin_transform_value_with_rotation([0.0, 5.0, 0.0], second_rotation),
                    ),
                    (
                        "Vertex Weights",
                        NifValue::Array(vec![bone_weight_value(1, 1.0), bone_weight_value(2, 1.0)]),
                    ),
                ])),
            ]),
        );

        let dir = translation_maps_dir();
        let report = convert_legacy_skin(&mut nif, &dir, None, 0.5).expect("convert skin");

        assert_eq!(report.shapes_skinned, 1);
        let shape = nif
            .blocks
            .iter()
            .find(|block| block.type_name == "BSSubIndexTriShape")
            .expect("converted shape");
        let vertices = match shape.get_field("Vertex Data") {
            Some(NifValue::Array(vertices)) => vertices,
            other => panic!("expected vertex data, got {other:?}"),
        };
        let second_vertex = match &vertices[1] {
            NifValue::Struct(fields) => fields,
            other => panic!("expected vertex struct, got {other:?}"),
        };
        assert_eq!(
            second_vertex.get("Vertex").and_then(|value| match value {
                NifValue::Vec3(position) => Some(*position),
                _ => None,
            }),
            Some([-9.0, 0.0, 0.0])
        );
        assert!(matches!(
            second_vertex.get("Bone Indices"),
            Some(NifValue::Array(indices)) if indices.first().map(NifValue::as_i64) == Some(1)
        ));

        let skin_id = match shape.get_field("Skin") {
            Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
            other => panic!("expected skin ref, got {other:?}"),
        };
        let bone_data_id = match nif
            .get_block(skin_id)
            .and_then(|skin| skin.get_field("Data"))
        {
            Some(NifValue::Ref(reference)) if *reference >= 0 => *reference as usize,
            other => panic!("expected bone data ref, got {other:?}"),
        };
        let bone_list = match nif
            .get_block(bone_data_id)
            .and_then(|bone_data| bone_data.get_field("Bone List"))
        {
            Some(NifValue::Array(bone_list)) => bone_list,
            other => panic!("expected bone list, got {other:?}"),
        };
        let second_bone = match &bone_list[1] {
            NifValue::Struct(fields) => fields,
            other => panic!("expected bone data struct, got {other:?}"),
        };
        assert_eq!(
            second_bone
                .get("Translation")
                .and_then(|value| match value {
                    NifValue::Vec3(translation) => Some(*translation),
                    _ => None,
                }),
            Some([0.0, 15.0, 0.0])
        );
        assert_eq!(
            second_bone.get("Rotation"),
            Some(&NifValue::Matrix33(second_rotation))
        );

        // Skinning ignores the shape transform, so bind * v must survive conversion.
        let source_binds = [
            SkinTransform::identity(),
            SkinTransform {
                translation: [0.0, 5.0, 0.0],
                rotation: second_rotation,
                scale: 1.0,
            },
        ];
        let source_positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        for (vertex, source_position) in vertices.iter().zip(source_positions) {
            let NifValue::Struct(vertex) = vertex else {
                panic!("vertex struct")
            };
            let Some(NifValue::Vec3(position)) = vertex.get("Vertex") else {
                panic!("vertex position")
            };
            let bone = match vertex.get("Bone Indices") {
                Some(NifValue::Array(indices)) => indices[0].as_i64() as usize,
                other => panic!("bone indices: {other:?}"),
            };
            let NifValue::Struct(bind) = &bone_list[bone] else {
                panic!("bone data struct")
            };
            let target_bind = SkinTransform {
                translation: match bind.get("Translation") {
                    Some(NifValue::Vec3(translation)) => *translation,
                    other => panic!("bind translation: {other:?}"),
                },
                rotation: match bind.get("Rotation") {
                    Some(NifValue::Matrix33(rotation)) => *rotation,
                    other => panic!("bind rotation: {other:?}"),
                },
                scale: 1.0,
            };
            let expected = source_binds[bone].transform_point(source_position);
            let actual = target_bind.transform_point(*position);
            for axis in 0..3 {
                assert!(
                    (expected[axis] - actual[axis]).abs() < 1e-4,
                    "bone {bone}: {expected:?} != {actual:?}"
                );
            }
        }
    }
}

/// FO4 reads `Total Segments` as `Num Segments + sum(Num Sub Segments)`; an inflated total desyncs the engine inside the
/// shape block and the next block's string index is read from mesh bytes.
fn assert_fo4_segment_invariant(shape: &nif_core_native::model::NifBlock) {
    let segments = match shape.get_field("Segment") {
        Some(NifValue::Array(segments)) => segments,
        other => panic!("expected segment array, got {other:?}"),
    };
    let sub_segments: i64 = segments
        .iter()
        .map(|value| match value {
            NifValue::Struct(fields) => fields
                .get("Num Sub Segments")
                .map(NifValue::as_i64)
                .unwrap_or(0),
            _ => 0,
        })
        .sum();
    let num = shape
        .get_field("Num Segments")
        .map(NifValue::as_i64)
        .expect("num segments");
    let total = shape
        .get_field("Total Segments")
        .map(NifValue::as_i64)
        .expect("total segments");
    assert_eq!(num, segments.len() as i64);
    assert_eq!(total, num + sub_segments);
    if num == total {
        assert!(shape.get_field("Segment Data").is_none());
    }
}

#[test]
fn convert_legacy_skin_is_atomic_on_later_parse_error() {
    let (mut nif, shape_id) = make_convertible_legacy_skin_nif();
    let invalid_instance_id = nif.add_block(
        "NiSkinInstance",
        Some(fields([
            ("Skin Partition", NifValue::Ref(-1)),
            ("Skeleton Root", NifValue::Ref(0)),
            ("Num Bones", NifValue::UInt(0)),
            ("Bones", NifValue::Array(Vec::new())),
        ])),
    );
    nif.add_block(
        "NiTriShape",
        Some(fields([(
            "Skin Instance",
            NifValue::Ref(invalid_instance_id as i32),
        )])),
    );
    let original_block_count = nif.blocks.len();

    let dir = translation_maps_dir();
    let result = convert_legacy_skin(&mut nif, &dir, None, 0.5);

    assert!(result.is_err());
    assert_eq!(nif.blocks.len(), original_block_count);
    assert_eq!(nif.get_block(shape_id).unwrap().type_name, "NiTriShape");
    assert!(
        nif.blocks
            .iter()
            .all(|block| block.type_name != "BSSkin::Instance")
    );
}

#[test]
fn extract_arm_subset_requires_arm_weights() {
    let positions = vec![
        [0.0_f32, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [1.0, 1.0, 0.0],
    ];
    let influences = vec![
        VertexInfluences {
            slots: vec![(1, 1.0)],
        },
        VertexInfluences {
            slots: vec![(1, 1.0)],
        },
        VertexInfluences {
            slots: vec![(1, 1.0)],
        },
        VertexInfluences {
            slots: vec![(0, 1.0)],
        },
    ];
    let triangles = vec![[0, 1, 2], [1, 2, 3]];
    let bone_names = vec!["Pelvis".to_string(), "LArm_ForeArm1".to_string()];

    let extract =
        extract_arm_subset(&positions, &influences, &triangles, &bone_names).expect("arm subset");

    assert_eq!(extract.kept_triangles.len(), 2);
    assert_eq!(extract.kept_positions.len(), 4);
    assert_eq!(extract.arm_bones_used, vec![1]);

    let positions = vec![[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
    let influences = vec![
        VertexInfluences {
            slots: vec![(0, 1.0)],
        },
        VertexInfluences {
            slots: vec![(0, 1.0)],
        },
        VertexInfluences {
            slots: vec![(0, 1.0)],
        },
    ];
    let triangles = vec![[0, 1, 2]];
    let bone_names = vec!["Pelvis".to_string(), "Spine1".to_string()];

    assert!(extract_arm_subset(&positions, &influences, &triangles, &bone_names).is_none());
}

#[test]
fn transfer_morph_weights_caps_influences() {
    let target_positions = vec![[0.0_f32, 0.0, 0.0]];
    let mut target_influences = vec![VertexInfluences {
        slots: vec![(0, 1.0)],
    }];
    let mut target_bones = vec!["Pelvis".to_string()];
    let ref_positions = vec![[0.0_f32, 0.0, 0.0]];
    let ref_influences = vec![VertexInfluences {
        slots: vec![(0, 0.5), (1, 0.5)],
    }];
    let ref_bones = vec!["Pelvis".to_string(), "BodyMorph".to_string()];

    let stats = transfer_morph_weights(
        &target_positions,
        &mut target_influences,
        &mut target_bones,
        &ref_positions,
        &ref_influences,
        &ref_bones,
        &MorphTransferConfig {
            morph_weight_cap: 0.25,
            k_neighbors: 1,
        },
    );

    assert_eq!(stats.vertices_morph_weighted, 1);
    assert_eq!(stats.morph_bones_added, vec!["BodyMorph"]);
    assert_eq!(target_bones, vec!["Pelvis", "BodyMorph"]);
    let morph_weight = target_influences[0]
        .slots
        .iter()
        .find_map(|(bone, weight)| (*bone == 1).then_some(*weight))
        .expect("morph weight");
    assert!(morph_weight <= 0.2501, "{morph_weight}");

    let target_positions = vec![[0.0_f32, 0.0, 0.0]];
    let mut target_influences = vec![VertexInfluences {
        slots: vec![(0, 0.25), (1, 0.25), (2, 0.25), (3, 0.25)],
    }];
    let mut target_bones = vec![
        "Pelvis".to_string(),
        "Spine1".to_string(),
        "Spine2".to_string(),
        "Arm".to_string(),
    ];
    let ref_positions = vec![[0.0_f32, 0.0, 0.0]];
    let ref_influences = vec![VertexInfluences {
        slots: vec![(4, 1.0)],
    }];
    let ref_bones = vec![
        "Pelvis".to_string(),
        "Spine1".to_string(),
        "Spine2".to_string(),
        "Arm".to_string(),
        "BodyMorph".to_string(),
    ];

    transfer_morph_weights(
        &target_positions,
        &mut target_influences,
        &mut target_bones,
        &ref_positions,
        &ref_influences,
        &ref_bones,
        &MorphTransferConfig {
            morph_weight_cap: 0.25,
            k_neighbors: 1,
        },
    );

    let morph_weight = target_influences[0]
        .slots
        .iter()
        .find_map(|(bone, weight)| (*bone == 4).then_some(*weight))
        .expect("morph weight");
    let total: f32 = target_influences[0]
        .slots
        .iter()
        .map(|(_, weight)| *weight)
        .sum();
    assert!(morph_weight <= 0.2501, "{morph_weight}");
    assert!((total - 1.0).abs() < 1e-5, "{total}");
}

fn vertex_entry(position: [f32; 3]) -> NifValue {
    NifValue::Struct(fields([
        ("Vertex", NifValue::Vec3(position)),
        ("Bitangent X", NifValue::Float(0.0)),
        ("UV", tex_coord([0.0, 0.0])),
        ("Normal", NifValue::Vec3([0.0, 0.0, 1.0])),
        ("Bitangent Y", NifValue::Float(1.0)),
        ("Tangent", NifValue::Vec3([1.0, 0.0, 0.0])),
        ("Bitangent Z", NifValue::Float(0.0)),
    ]))
}

fn triangle_value(triangle: [u32; 3]) -> NifValue {
    NifValue::Struct(fields([
        ("v1", NifValue::UInt(triangle[0] as u64)),
        ("v2", NifValue::UInt(triangle[1] as u64)),
        ("v3", NifValue::UInt(triangle[2] as u64)),
    ]))
}

fn tex_coord(uv: [f32; 2]) -> NifValue {
    NifValue::Struct(fields([
        ("u", NifValue::Float(uv[0] as f64)),
        ("v", NifValue::Float(uv[1] as f64)),
    ]))
}

fn fields<const N: usize>(entries: [(&str, NifValue); N]) -> IndexMap<String, NifValue> {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}
