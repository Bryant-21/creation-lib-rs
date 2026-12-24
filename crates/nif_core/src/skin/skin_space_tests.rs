use super::*;

fn fields<const N: usize>(entries: [(&str, NifValue); N]) -> IndexMap<String, NifValue> {
    entries
        .into_iter()
        .map(|(key, value)| (key.into(), value))
        .collect()
}

fn transform(translation: [f32; 3], rotation: [[f32; 3]; 3], scale: f32) -> NifValue {
    NifValue::Struct(fields([
        ("Translation", NifValue::Vec3(translation)),
        ("Rotation", NifValue::Matrix33(rotation)),
        ("Scale", NifValue::Float(scale.into())),
    ]))
}

pub(super) fn source_fixture(global_to_skin: NifValue) -> (NifFile, usize) {
    let mut nif = NifFile::new("fnv");
    let identity = SkinTransform::identity().rotation;
    let root = nif.add_block(
        "NiNode",
        Some(fields([
            ("Name", NifValue::String("Root".into())),
            ("Num Children", NifValue::UInt(1)),
            ("Children", NifValue::Array(vec![NifValue::Ref(1)])),
        ])),
    );
    let child = nif.add_block(
        "NiNode",
        Some(fields([("Name", NifValue::String("Child".into()))])),
    );
    let positions = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
    let data = nif.add_block(
        "NiTriShapeData",
        Some(fields([
            ("Num Vertices", NifValue::UInt(3)),
            (
                "Vertices",
                NifValue::Array(positions.into_iter().map(NifValue::Vec3).collect()),
            ),
            (
                "Normals",
                NifValue::Array(vec![NifValue::Vec3([1.0, 0.0, 0.0]); 3]),
            ),
            (
                "Triangles",
                NifValue::Array(vec![triangle_value([0, 1, 2])]),
            ),
        ])),
    );
    let bones = [(root, vec![0]), (child, vec![1, 2])];
    let bone_data = bones
        .iter()
        .map(|(_, vertices)| {
            NifValue::Struct(fields([
                ("Skin Transform", transform([0.0; 3], identity, 1.0)),
                (
                    "Bounding Sphere",
                    NifValue::Struct(fields([
                        ("Center", NifValue::Vec3([0.0; 3])),
                        ("Radius", NifValue::Float(2.0)),
                    ])),
                ),
                (
                    "Vertex Weights",
                    NifValue::Array(
                        vertices
                            .iter()
                            .map(|vertex| {
                                NifValue::Struct(fields([
                                    ("Index", NifValue::UInt(*vertex)),
                                    ("Weight", NifValue::Float(1.0)),
                                ]))
                            })
                            .collect(),
                    ),
                ),
            ]))
        })
        .collect();
    let skin_data = nif.add_block(
        "NiSkinData",
        Some(fields([
            ("Skin Transform", global_to_skin),
            ("Num Bones", NifValue::UInt(2)),
            ("Bone List", NifValue::Array(bone_data)),
        ])),
    );
    let partition = nif.add_block(
        "NiSkinPartition",
        Some(fields([
            ("Num Partitions", NifValue::UInt(1)),
            (
                "Partitions",
                NifValue::Array(vec![NifValue::Struct(fields([
                    (
                        "Vertex Map",
                        NifValue::Array((0..3).map(NifValue::UInt).collect()),
                    ),
                    (
                        "Bones",
                        NifValue::Array(vec![NifValue::UInt(0), NifValue::UInt(1)]),
                    ),
                    (
                        "Bone Indices",
                        NifValue::Array(
                            [0, 1, 1]
                                .into_iter()
                                .map(|bone| {
                                    NifValue::Array(vec![
                                        NifValue::UInt(bone),
                                        NifValue::UInt(0),
                                        NifValue::UInt(0),
                                        NifValue::UInt(0),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                    (
                        "Vertex Weights",
                        NifValue::Array(vec![
                            NifValue::Array(
                                [1.0, 0.0, 0.0, 0.0]
                                    .into_iter()
                                    .map(NifValue::Float)
                                    .collect()
                            );
                            3
                        ]),
                    ),
                    (
                        "Triangles",
                        NifValue::Array(vec![triangle_value([0, 1, 2])]),
                    ),
                ]))]),
            ),
        ])),
    );
    let skin = nif.add_block(
        "NiSkinInstance",
        Some(fields([
            ("Skeleton Root", NifValue::Ref(root as i32)),
            ("Data", NifValue::Ref(skin_data as i32)),
            ("Skin Partition", NifValue::Ref(partition as i32)),
            ("Num Bones", NifValue::UInt(2)),
            (
                "Bones",
                NifValue::Array(
                    bones
                        .iter()
                        .map(|(bone, _)| NifValue::Ref(*bone as i32))
                        .collect(),
                ),
            ),
        ])),
    );
    let shape = nif.add_block(
        "NiTriShape",
        Some(fields([
            ("Name", NifValue::String("Body".into())),
            ("Data", NifValue::Ref(data as i32)),
            ("Skin Instance", NifValue::Ref(skin as i32)),
        ])),
    );
    (nif, shape)
}

#[test]
fn preserved_rig_keeps_skin_space_under_translation_rotation_and_scale() {
    let identity = SkinTransform::identity().rotation;
    let turn = [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
    for source_game in ["fnv", "fo3", "skyrimse"] {
        for global_to_skin in [
            transform([0.0; 3], identity, 1.0),
            transform([10.0, -20.0, 5.0], identity, 1.0),
            transform([10.0, -20.0, 5.0], turn, 2.0),
        ] {
            let (mut nif, _) = source_fixture(global_to_skin);
            convert_legacy_skin_for_games_with_policy(
                &mut nif,
                None,
                source_game,
                "fo4",
                None,
                0.0,
                LegacySkinPolicy::PreserveSourceRig,
            )
            .unwrap();
            let shape = nif.blocks.iter().find(|block| {
                matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "Body")
            }).unwrap();
            let geometry = ShapeGeometry::from_shape(&nif, shape);
            let influences = packed_shape_influences(shape, geometry.positions.len());
            let posed = geometry
                .positions
                .iter()
                .zip(influences)
                .map(|(position, influence)| {
                    let mut point = [0.0; 3];
                    for (bone, weight) in influence.slots {
                        let moved = if bone == 0 {
                            *position
                        } else {
                            [3.0 - position[1], 2.0 + position[0], position[2]]
                        };
                        for axis in 0..3 {
                            point[axis] += weight * moved[axis];
                        }
                    }
                    point
                })
                .collect::<Vec<_>>();
            assert_eq!(
                posed,
                [[0.0, 0.0, 0.0], [3.0, 3.0, 0.0], [2.0, 2.0, 0.0]],
                "{source_game}"
            );
            assert_eq!(geometry.normals, vec![[1.0, 0.0, 0.0]; 3]);
        }
    }
}

fn packed_shape_influences(shape: &NifBlock, count: usize) -> Vec<VertexInfluences> {
    let NifValue::Array(vertices) = shape.get_field("Vertex Data").unwrap() else {
        panic!("vertex data")
    };
    assert_eq!(vertices.len(), count);
    vertices
        .iter()
        .map(|vertex| {
            let NifValue::Struct(fields) = vertex else {
                panic!("vertex")
            };
            let indices = numeric_array(fields.get("Bone Indices"));
            let weights = float_array(fields.get("Bone Weights"));
            VertexInfluences {
                slots: indices
                    .into_iter()
                    .zip(weights)
                    .filter_map(|(bone, weight)| (weight > 0.0).then_some((bone as usize, weight)))
                    .collect(),
            }
        })
        .collect()
}

fn embedded_translation_maps() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../conversion/src/embedded/translation_maps")
}

fn shape_world_positions(nif: &NifFile, shape: &NifBlock) -> Vec<[f32; 3]> {
    let world = nif.world_transform(shape.block_id);
    ShapeGeometry::from_shape(nif, shape)
        .positions
        .into_iter()
        .map(|position| world.apply(position.map(f64::from)).map(|value| value as f32))
        .collect()
}

fn body_shape(nif: &NifFile) -> &NifBlock {
    nif.blocks.iter().find(|block| {
        matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "Body")
    }).unwrap()
}

#[test]
fn unmapped_skin_keeps_its_own_rig() {
    let identity = SkinTransform::identity().rotation;
    let convert = |policy| {
        let (mut nif, _) = source_fixture(transform([10.0, -20.0, 5.0], identity, 1.0));
        let result = convert_legacy_skin_for_games_with_policy(
            &mut nif,
            Some(&embedded_translation_maps()),
            "fnv",
            "fo4",
            None,
            0.0,
            policy,
        )
        .unwrap();
        (nif, result)
    };
    let (translated, result) = convert(LegacySkinPolicy::TranslateSkeleton);
    let (kept, _) = convert(LegacySkinPolicy::PreserveSourceRig);
    assert_eq!((result.shapes_skinned, result.shapes_translated), (1, 0));
    let skin = value_ref(body_shape(&translated).get_field("Skin")).unwrap();
    let bones: Vec<_> = ref_array(translated.blocks[skin as usize].get_field("Bones"))
        .into_iter()
        .map(|bone| translated.blocks[bone as usize].get_field("Name").cloned())
        .collect();
    assert_eq!(bones, [Some(NifValue::String("Root".into())), Some(NifValue::String("Child".into()))]);
    assert_eq!(body_shape(&translated).get_field("Vertex Data"), body_shape(&kept).get_field("Vertex Data"));
}

#[test]
fn unkeepable_unmapped_skin_bakes_bone_pose_and_ignores_shape_node_offset() {
    let identity = SkinTransform::identity().rotation;
    // Exports park a skinned shape under an offset node and cancel the offset in the skin transform.
    let (mut nif, shape) = source_fixture(transform([100.0, 0.0, 0.0], identity, 1.0));
    nif.blocks[shape].set_field("Translation", NifValue::Vec3([-100.0, 0.0, 0.0]));
    // A palette that declares more bones than it holds cannot be kept as it is.
    let skin = value_ref(nif.blocks[shape].get_field("Skin Instance")).unwrap() as usize;
    nif.blocks[skin].set_field("Num Bones", NifValue::UInt(3));
    let child = nif.blocks.iter().position(|block| {
        matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "Child")
    }).unwrap();
    nif.blocks[child].set_field("Translation", NifValue::Vec3([5.0, 0.0, 0.0]));
    convert_legacy_skin_for_games_with_policy(
        &mut nif,
        Some(&embedded_translation_maps()),
        "fnv",
        "fo4",
        None,
        0.0,
        LegacySkinPolicy::TranslateSkeleton,
    )
    .unwrap();
    let shape = nif.blocks.iter().find(|block| {
        matches!(block.get_field("Name"), Some(NifValue::String(name)) if name == "Body")
    }).unwrap();
    assert_eq!(value_ref(shape.get_field("Skin")), Some(-1));
    let world = shape_world_positions(&nif, shape);
    assert_eq!(world, [[0.0, 0.0, 0.0], [6.0, 0.0, 0.0], [5.0, 1.0, 0.0]]);
}

/// The Tesla power armor's pauldron: its only bone is merged onto the collarbone node an earlier shape already named.
#[test]
fn a_lone_bone_merged_onto_another_node_binds_against_that_node() {
    let identity = SkinTransform::identity().rotation;
    let (mut nif, shape) = source_fixture(transform([0.0; 3], identity, 1.0));
    let named = |nif: &NifFile, name: &str| nif.blocks.iter().position(|b| matches!(b.get_field("Name"), Some(NifValue::String(n)) if n == name)).unwrap();
    let pauldron = named(&nif, "Root");
    nif.blocks[pauldron].set_field("Name", NifValue::String("Bip01 LPauldron".into()));
    nif.blocks[pauldron].set_field("Translation", NifValue::Vec3([-14.0, 9.0, 103.0]));
    nif.blocks[pauldron].set_field("Children", NifValue::Array(Vec::new()));
    let collarbone = named(&nif, "Child");
    nif.blocks[collarbone].set_field("Name", NifValue::String("LArm_Collarbone".into()));
    nif.blocks[collarbone].set_field("Translation", NifValue::Vec3([-3.0, -1.0, 105.0]));
    let skin = value_ref(nif.blocks[shape].get_field("Skin Instance")).unwrap() as usize;
    let data = value_ref(nif.blocks[skin].get_field("Data")).unwrap() as usize;
    nif.blocks[skin].set_field("Num Bones", NifValue::UInt(1));
    nif.blocks[skin].set_field("Bones", NifValue::Array(vec![NifValue::Ref(pauldron as i32)]));
    let weights = (0..3).map(|vertex| NifValue::Struct(fields([("Index", NifValue::UInt(vertex)), ("Weight", NifValue::Float(1.0))]))).collect();
    let bone = NifValue::Struct(fields([("Skin Transform", transform([14.0, -9.0, -103.0], identity, 1.0)), ("Vertex Weights", NifValue::Array(weights))]));
    nif.blocks[data].set_field("Num Bones", NifValue::UInt(1));
    nif.blocks[data].set_field("Bone List", NifValue::Array(vec![bone]));
    let positions = |nif: &NifFile| ShapeGeometry::from_shape(nif, body_shape(nif)).positions;
    let before = positions(&nif);

    convert_legacy_skin_for_games_with_policy(&mut nif, Some(&embedded_translation_maps()), "fnv", "fo4", None, 0.0, LegacySkinPolicy::TranslateSkeleton).unwrap();
    crate::skeleton_repose::move_skin_space_to_model_space(&mut nif, true);

    let skin = value_ref(body_shape(&nif).get_field("Skin")).unwrap() as usize;
    assert_eq!(ref_array(nif.blocks[skin].get_field("Bones")), [collarbone as i32]);
    assert_eq!(positions(&nif), before, "the pauldron stays where it was modelled");
}
