use havok_native::api;
use havok_native::hkx::descriptors::DescriptorRegistry;
use havok_native::hkx::types::HkxValue;
use havok_native::hkx::{HkxFile, HkxObject, write_hkx};
use havok_native::test_support;

fn synthetic_object(name: &str, class_name: &str) -> HkxObject {
    HkxObject {
        name: Some(name.to_string()),
        offset: 0,
        signature: 0,
        class_name: class_name.to_string(),
        members: Vec::new(),
    }
}

fn synthetic_packfile(objects: Vec<HkxObject>) -> Vec<u8> {
    let hkx = HkxFile::from_tagxml(11, "hk_2014.1.0-r1", objects);
    let mut registry = DescriptorRegistry::for_contents_version("hk_2014.1.0-r1");
    write_hkx(&hkx, &mut registry)
}

#[test]
fn hkx_class_summary_flags_setup_only_cloth_packfile() {
    let bytes = synthetic_packfile(vec![synthetic_object("#0001", "hclClothSetupContainer")]);

    let summary = api::hkx_class_summary(&bytes).expect("class summary");

    assert_eq!(summary.contents_version, "hk_2014.1.0-r1");
    assert_eq!(summary.class_counts.get("hclClothSetupContainer"), Some(&1));
    assert!(summary.has_cloth_setup_data);
    assert!(!summary.has_cloth_data);
    assert!(summary.is_setup_only_cloth);
}

// FO76 stores multi-shape ragdoll bodies as a static `hknpCompoundShape` (isMutable=0) with an empty `instances` array; children and
// transforms are baked into the boundingVolumeData BVH. FO4's `hknpDynamicCompoundShape` reads `instances`, and left empty it crashes the CK
// on load and the game on physics settle, so each child's translation is recovered from the baked tree leaf AABBs.
// Opt-in: reads the AntiAirTurret skeleton.nif from FO76_EXTRACTED_DIR.
#[test]
fn fo76_static_ragdoll_compound_instances_are_repopulated() {
    let Some(nif) = test_support::game_file("FO76_EXTRACTED_DIR", "meshes/actors/antiairturret/characterassets/skeleton.nif") else {
        return;
    };
    let data = test_support::embedded_tag0(&nif, 0).expect("turret skeleton.nif carries its ragdoll");
    let bytes = api::havok_convert_bytes(&data, "fo4").expect("FO76→FO4 should succeed");
    let parsed = havok_native::hkx::read_packfile(&bytes).expect("output parseable");

    let compound = parsed
        .objects()
        .iter()
        .find(|o| o.class_name == "hknpDynamicCompoundShape")
        .expect("turret ragdoll should produce a dynamic compound");

    let instances = compound
        .members
        .iter()
        .find(|m| m.name == "instances")
        .expect("compound must have an instances member");
    let elements = instances
        .value
        .as_object_members()
        .and_then(|members| members.iter().find(|m| m.name == "elements"))
        .map(|m| &m.value)
        .expect("instances must contain an elements member");
    let HkxValue::Array(items) = elements else {
        panic!("instances.elements must be an array");
    };

    assert_eq!(
        items.len(),
        3,
        "degenerate empty compound must be repopulated with the 3 child instances"
    );

    // hkTransform is three rotation columns then the translation column.
    let mut txs: Vec<f32> = items
        .iter()
        .map(|item| {
            let members = item.as_object_members().expect("instance is a struct");
            let transform = members
                .iter()
                .find(|m| m.name == "transform")
                .expect("instance has a transform");
            let HkxValue::F32List(f) = &transform.value else {
                panic!("transform must be an F32List");
            };
            assert_eq!(f.len(), 16, "hkTransform is 16 floats");
            f[12]
        })
        .collect();
    txs.sort_by(|a, b| a.partial_cmp(b).unwrap());

    assert!(
        (txs[0] - (-1.714)).abs() < 0.05,
        "left side-panel translation X ~ -1.714, got {}",
        txs[0]
    );
    assert!(
        txs[1].abs() < 0.05,
        "capsule translation X ~ 0, got {}",
        txs[1]
    );
    assert!(
        (txs[2] - 1.714).abs() < 0.05,
        "right side-panel translation X ~ +1.714, got {}",
        txs[2]
    );

    // Every converted convex polytope must dispatch as CONVEX (1), not the FO76 COMPOSITE (2); left at 2, FO4 walks phantom
    // child shape-keys and crashes in hknpBSShapeCodec::decodeImpl during cell settle.
    for poly in parsed
        .objects()
        .iter()
        .filter(|o| o.class_name == "hknpConvexPolytopeShape")
    {
        let dispatch = poly
            .members
            .iter()
            .find(|m| m.name == "dispatchType")
            .map(|m| &m.value);
        assert!(
            matches!(
                dispatch,
                Some(HkxValue::I8(1))
                    | Some(HkxValue::U8(1))
                    | Some(HkxValue::I16(1))
                    | Some(HkxValue::U16(1))
                    | Some(HkxValue::I32(1))
                    | Some(HkxValue::U32(1))
            ),
            "convex polytope must have dispatchType=1 (CONVEX), got {dispatch:?}"
        );
    }
}

/// FO76-only classes that must not survive into the FO4 output (only classes with no FO4 classxml entry are listed).
const FO76_ONLY_CLASSES: &[&str] = &["hknpRefMassDistribution", "hknpMassDistribution"];

fn assert_fo4_packfile_invariants(bytes: &[u8], fixture: &str) {
    assert_eq!(&bytes[..8], b"\x57\xE0\xE0\x57\x10\xC0\xC0\x10", "{fixture}: packfile magic");
    let parsed = havok_native::hkx::read_packfile(bytes).unwrap_or_else(|err| {
        panic!("{fixture}: converted output must parse as FO4 packfile: {err}");
    });
    assert_eq!(
        parsed.class_version(),
        11,
        "{fixture}: FO4 packfile version must be 11 (got {})",
        parsed.class_version()
    );
    assert_eq!(
        parsed.contents_version(),
        "hk_2014.1.0-r1",
        "{fixture}: contents_version must be hk_2014.1.0-r1 (got {:?})",
        parsed.contents_version()
    );
    assert!(
        !parsed.objects().is_empty(),
        "{fixture}: converted output must have at least one object"
    );
    assert!(
        parsed
            .objects()
            .iter()
            .any(|o| o.class_name == "hkRootLevelContainer"),
        "{fixture}: converted output must contain hkRootLevelContainer"
    );
    for obj in parsed.objects() {
        assert!(
            !FO76_ONLY_CLASSES.contains(&obj.class_name.as_str()),
            "{fixture}: FO76-only class '{}' survived into FO4 output",
            obj.class_name
        );
    }
}

/// The synthetic character, plus FO76's own creature characters when FO76_EXTRACTED_DIR is set.
#[test]
fn fo76_to_fo4_convert_produces_well_formed_fo4_packfiles() {
    let converted = api::havok_convert_bytes(&test_support::fo76_character_tag0(), "fo4")
        .unwrap_or_else(|err| panic!("synthetic character: FO76→FO4 conversion failed: {err}"));
    assert_fo4_packfile_invariants(&converted, "synthetic character");
    for path in [
        "meshes/actors/snallygaster/characters/snallygastercharacter.hkx",
        "meshes/actors/deathclaw/characters/deathclaw.hkx",
        "meshes/actors/floater/characters/floatercharacter .hkx",
    ] {
        let Some(source) = test_support::game_file("FO76_EXTRACTED_DIR", path) else { continue };
        let converted = api::havok_convert_bytes(&source, "fo4")
            .unwrap_or_else(|err| panic!("{path}: FO76→FO4 conversion failed: {err}"));
        assert_fo4_packfile_invariants(&converted, path);
    }
}

/// FO76 characters reach their foot IK and mirrored-skeleton infos only through `propertySheets`.
#[test]
fn fo76_to_fo4_character_rewires_driver_pointers() {
    let converted = api::havok_convert_bytes(&test_support::fo76_character_tag0(), "fo4")
        .expect("FO76→FO4 character conversion must succeed");
    let parsed = havok_native::hkx::read_packfile(&converted).expect("output parseable");
    let character = parsed
        .objects()
        .iter()
        .find(|object| object.class_name == "hkbCharacterData")
        .expect("hkbCharacterData present");

    for (member_name, target_class) in [
        ("footIkDriverInfo", "hkbFootIkDriverInfo"),
        ("mirroredSkeletonInfo", "hkbMirroredSkeletonInfo"),
    ] {
        let member = character
            .members
            .iter()
            .find(|member| member.name == member_name)
            .unwrap_or_else(|| panic!("{member_name} member present"));
        let HkxValue::Pointer(Some(target_index)) = member.value else {
            panic!(
                "{member_name} should point at {target_class}, got {:?}",
                member.value
            );
        };
        assert_eq!(
            parsed.objects()[target_index].class_name,
            target_class,
            "{member_name} should target {target_class}"
        );
    }
}

#[test]
fn tag0_var0_object_materializes_hkarray_scalar_varn_member() {
    use havok_native::hkx::tagfile::{
        TagField, TagType, TagTypeRegistry, Tagfile, TagfileItem, TagfileSection,
    };
    use havok_native::hkx::types::HkxValue;

    let mut data = Vec::new();
    // Synthetic TAG0 hkArray header:
    // u32 VARN item index, u32 element count, u64 reserved.
    data.extend_from_slice(&2_u32.to_le_bytes());
    data.extend_from_slice(&3_u32.to_le_bytes());
    data.extend_from_slice(&0_u64.to_le_bytes());
    for value in [7_i32, 8, 9] {
        data.extend_from_slice(&value.to_le_bytes());
    }

    let tagfile = Tagfile::from_synthetic_parts(
        "20150100",
        "hk_2015.1.0-r1",
        vec![TagfileSection {
            tag: "DATA".into(),
            offset: 0,
            size: data.len(),
            content_offset: 0,
            content_size: data.len(),
            scope: 1,
        }],
        TagTypeRegistry {
            types: vec![
                TagType {
                    id: 0,
                    name: "hkRootLevelContainer".into(),
                    parent_id: 0,
                    kind: 0,
                    subtype_id: 0,
                    size: 0,
                    align: 0,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![],
                },
                TagType {
                    id: 1,
                    name: "int".into(),
                    parent_id: 0,
                    kind: 4,
                    subtype_id: 0,
                    size: 4,
                    align: 4,
                    version: 0,
                    format_value: 0,
                    signed: true,
                    fields: vec![],
                },
                TagType {
                    id: 2,
                    name: "hkArray".into(),
                    parent_id: 0,
                    kind: 8,
                    subtype_id: 1,
                    size: 16,
                    align: 8,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![],
                },
                TagType {
                    id: 3,
                    name: "TestObject".into(),
                    parent_id: 0,
                    kind: 6,
                    subtype_id: 0,
                    size: 16,
                    align: 8,
                    version: 17,
                    format_value: 0,
                    signed: false,
                    fields: vec![TagField {
                        name: "values".into(),
                        type_id: 2,
                        offset: 0,
                        flags: 0,
                    }],
                },
            ],
        },
        vec![
            TagfileItem {
                kind: 0,
                flags: 0,
                type_id: 0,
                offset: 0,
                count: 0,
            },
            TagfileItem {
                kind: 1,
                flags: 0,
                type_id: 3,
                offset: 0,
                count: 1,
            },
            TagfileItem {
                kind: 2,
                flags: 0,
                type_id: 1,
                offset: 16,
                count: 3,
            },
        ],
        data,
    );

    let hkx = tagfile.materialize_hkx().unwrap();

    assert_eq!(hkx.objects()[0].members[0].name, "values");
    assert_eq!(
        hkx.objects()[0].members[0].value,
        HkxValue::Array(vec![HkxValue::I32(7), HkxValue::I32(8), HkxValue::I32(9)])
    );
}

#[test]
fn tag0_var0_object_materializes_nested_kind7_object_member() {
    use havok_native::hkx::HkxMember;
    use havok_native::hkx::tagfile::{
        TagField, TagType, TagTypeRegistry, Tagfile, TagfileItem, TagfileSection,
    };
    use havok_native::hkx::types::HkxValue;

    let mut data = Vec::new();
    data.extend_from_slice(&42_i32.to_le_bytes());
    data.extend_from_slice(&[0; 12]);
    for value in [1.0_f32, 2.0, 3.0, 4.0] {
        data.extend_from_slice(&value.to_le_bytes());
    }

    let tagfile = Tagfile::from_synthetic_parts(
        "20150100",
        "hk_2015.1.0-r1",
        vec![TagfileSection {
            tag: "DATA".into(),
            offset: 0,
            size: data.len(),
            content_offset: 0,
            content_size: data.len(),
            scope: 1,
        }],
        TagTypeRegistry {
            types: vec![
                TagType {
                    id: 0,
                    name: "hkRootLevelContainer".into(),
                    parent_id: 0,
                    kind: 0,
                    subtype_id: 0,
                    size: 0,
                    align: 0,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![],
                },
                TagType {
                    id: 1,
                    name: "int".into(),
                    parent_id: 0,
                    kind: 4,
                    subtype_id: 0,
                    size: 4,
                    align: 4,
                    version: 0,
                    format_value: 0,
                    signed: true,
                    fields: vec![],
                },
                TagType {
                    id: 2,
                    name: "hkVector4".into(),
                    parent_id: 0,
                    kind: 0,
                    subtype_id: 0,
                    size: 16,
                    align: 16,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![],
                },
                TagType {
                    id: 3,
                    name: "NestedSetup".into(),
                    parent_id: 0,
                    kind: 7,
                    subtype_id: 0,
                    size: 32,
                    align: 16,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![
                        TagField {
                            name: "priority".into(),
                            type_id: 1,
                            offset: 0,
                            flags: 0,
                        },
                        TagField {
                            name: "axis".into(),
                            type_id: 2,
                            offset: 16,
                            flags: 0,
                        },
                    ],
                },
                TagType {
                    id: 4,
                    name: "ParentObject".into(),
                    parent_id: 0,
                    kind: 6,
                    subtype_id: 0,
                    size: 32,
                    align: 16,
                    version: 3,
                    format_value: 0,
                    signed: false,
                    fields: vec![TagField {
                        name: "setup".into(),
                        type_id: 3,
                        offset: 0,
                        flags: 0,
                    }],
                },
            ],
        },
        vec![
            TagfileItem {
                kind: 0,
                flags: 0,
                type_id: 0,
                offset: 0,
                count: 0,
            },
            TagfileItem {
                kind: 1,
                flags: 0,
                type_id: 4,
                offset: 0,
                count: 1,
            },
        ],
        data,
    );

    let hkx = tagfile.materialize_hkx().unwrap();

    assert_eq!(hkx.objects()[0].members[0].name, "setup");
    assert_eq!(
        hkx.objects()[0].members[0].value,
        HkxValue::Object(vec![
            HkxMember {
                name: "priority".into(),
                value: HkxValue::I32(42),
            },
            HkxMember {
                name: "axis".into(),
                value: HkxValue::F32List(vec![1.0, 2.0, 3.0, 4.0]),
            },
        ])
    );
}

#[test]
fn tag0_pointer_rejects_out_of_range_item_index() {
    use havok_native::hkx::tagfile::{
        TagField, TagType, TagTypeRegistry, Tagfile, TagfileItem, TagfileSection,
    };

    let data = 2_u32.to_le_bytes().to_vec();
    let tagfile = Tagfile::from_synthetic_parts(
        "20150100",
        "hk_2015.1.0-r1",
        vec![TagfileSection {
            tag: "DATA".into(),
            offset: 0,
            size: data.len(),
            content_offset: 0,
            content_size: data.len(),
            scope: 1,
        }],
        TagTypeRegistry {
            types: vec![
                TagType {
                    id: 0,
                    name: "hkRootLevelContainer".into(),
                    parent_id: 0,
                    kind: 0,
                    subtype_id: 0,
                    size: 0,
                    align: 0,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![],
                },
                TagType {
                    id: 1,
                    name: "hkRefPtr".into(),
                    parent_id: 0,
                    kind: 6,
                    subtype_id: 0,
                    size: 4,
                    align: 4,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![],
                },
                TagType {
                    id: 2,
                    name: "TestObject".into(),
                    parent_id: 0,
                    kind: 6,
                    subtype_id: 0,
                    size: 4,
                    align: 4,
                    version: 17,
                    format_value: 0,
                    signed: false,
                    fields: vec![TagField {
                        name: "target".into(),
                        type_id: 1,
                        offset: 0,
                        flags: 0,
                    }],
                },
            ],
        },
        vec![
            TagfileItem {
                kind: 0,
                flags: 0,
                type_id: 0,
                offset: 0,
                count: 0,
            },
            TagfileItem {
                kind: 1,
                flags: 0,
                type_id: 2,
                offset: 0,
                count: 1,
            },
        ],
        data,
    );

    let error = tagfile.materialize_hkx().unwrap_err();
    let message = error.to_string();

    assert!(message.contains("TAG0 pointer item index 2 is not in ITEM table"));
    assert!(message.contains("member target"));
}

#[test]
fn tag0_nested_object_materialization_detects_recursive_type_cycle() {
    use havok_native::hkx::tagfile::{
        TagField, TagType, TagTypeRegistry, Tagfile, TagfileItem, TagfileSection,
    };

    let tagfile = Tagfile::from_synthetic_parts(
        "20150100",
        "hk_2015.1.0-r1",
        vec![TagfileSection {
            tag: "DATA".into(),
            offset: 0,
            size: 4,
            content_offset: 0,
            content_size: 4,
            scope: 1,
        }],
        TagTypeRegistry {
            types: vec![
                TagType {
                    id: 0,
                    name: "hkRootLevelContainer".into(),
                    parent_id: 0,
                    kind: 0,
                    subtype_id: 0,
                    size: 0,
                    align: 0,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![],
                },
                TagType {
                    id: 1,
                    name: "RecursiveSetup".into(),
                    parent_id: 0,
                    kind: 7,
                    subtype_id: 0,
                    size: 4,
                    align: 4,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![TagField {
                        name: "next".into(),
                        type_id: 1,
                        offset: 0,
                        flags: 0,
                    }],
                },
                TagType {
                    id: 2,
                    name: "ParentObject".into(),
                    parent_id: 0,
                    kind: 6,
                    subtype_id: 0,
                    size: 4,
                    align: 4,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![TagField {
                        name: "setup".into(),
                        type_id: 1,
                        offset: 0,
                        flags: 0,
                    }],
                },
            ],
        },
        vec![
            TagfileItem {
                kind: 0,
                flags: 0,
                type_id: 0,
                offset: 0,
                count: 0,
            },
            TagfileItem {
                kind: 1,
                flags: 0,
                type_id: 2,
                offset: 0,
                count: 1,
            },
        ],
        vec![0; 4],
    );

    let error = tagfile.materialize_hkx().unwrap_err();

    assert_eq!(
        error.to_string(),
        "invalid input: TAG0 field materialization failed for class ParentObject, member setup, type id 1 (RecursiveSetup) kind 7: invalid input: TAG0 nested member path setup.next: invalid input: TAG0 recursive nested object type cycle: RecursiveSetup -> RecursiveSetup"
    );
}

#[test]
fn tag0_nested_object_materialization_rejects_long_acyclic_type_chain() {
    use havok_native::hkx::tagfile::{
        TagField, TagType, TagTypeRegistry, Tagfile, TagfileItem, TagfileSection,
    };

    let mut types = vec![TagType {
        id: 0,
        name: "hkRootLevelContainer".into(),
        parent_id: 0,
        kind: 0,
        subtype_id: 0,
        size: 0,
        align: 0,
        version: 0,
        format_value: 0,
        signed: false,
        fields: vec![],
    }];
    for id in 1..80 {
        types.push(TagType {
            id,
            name: format!("Nested{id}"),
            parent_id: 0,
            kind: 7,
            subtype_id: 0,
            size: 4,
            align: 4,
            version: 0,
            format_value: 0,
            signed: false,
            fields: vec![TagField {
                name: "next".into(),
                type_id: id + 1,
                offset: 0,
                flags: 0,
            }],
        });
    }
    types.push(TagType {
        id: 80,
        name: "int".into(),
        parent_id: 0,
        kind: 4,
        subtype_id: 0,
        size: 4,
        align: 4,
        version: 0,
        format_value: 0,
        signed: true,
        fields: vec![],
    });
    types.push(TagType {
        id: 81,
        name: "ParentObject".into(),
        parent_id: 0,
        kind: 6,
        subtype_id: 0,
        size: 4,
        align: 4,
        version: 0,
        format_value: 0,
        signed: false,
        fields: vec![TagField {
            name: "setup".into(),
            type_id: 1,
            offset: 0,
            flags: 0,
        }],
    });

    let tagfile = Tagfile::from_synthetic_parts(
        "20150100",
        "hk_2015.1.0-r1",
        vec![TagfileSection {
            tag: "DATA".into(),
            offset: 0,
            size: 4,
            content_offset: 0,
            content_size: 4,
            scope: 1,
        }],
        TagTypeRegistry { types },
        vec![
            TagfileItem {
                kind: 0,
                flags: 0,
                type_id: 0,
                offset: 0,
                count: 0,
            },
            TagfileItem {
                kind: 1,
                flags: 0,
                type_id: 81,
                offset: 0,
                count: 1,
            },
        ],
        7_i32.to_le_bytes().to_vec(),
    );

    let error = tagfile.materialize_hkx().unwrap_err();
    let message = error.to_string();

    assert!(
        message.contains("TAG0 nested object materialization depth limit exceeded"),
        "unexpected error: {message}"
    );
    assert!(
        message.contains("setup.next.next"),
        "unexpected error: {message}"
    );
}

#[test]
fn tag0_var0_object_returns_error_for_huge_string_field_offset() {
    use havok_native::hkx::tagfile::{
        TagField, TagType, TagTypeRegistry, Tagfile, TagfileItem, TagfileSection,
    };

    let data = b"hello\0".to_vec();
    let tagfile = Tagfile::from_synthetic_parts(
        "20150100",
        "hk_2015.1.0-r1",
        vec![TagfileSection {
            tag: "DATA".into(),
            offset: 0,
            size: data.len(),
            content_offset: 0,
            content_size: data.len(),
            scope: 1,
        }],
        TagTypeRegistry {
            types: vec![
                TagType {
                    id: 0,
                    name: "hkRootLevelContainer".into(),
                    parent_id: 0,
                    kind: 0,
                    subtype_id: 0,
                    size: 0,
                    align: 0,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![],
                },
                TagType {
                    id: 1,
                    name: "hkStringPtr".into(),
                    parent_id: 0,
                    kind: 3,
                    subtype_id: 0,
                    size: 8,
                    align: 8,
                    version: 0,
                    format_value: 0,
                    signed: false,
                    fields: vec![],
                },
                TagType {
                    id: 2,
                    name: "TestObject".into(),
                    parent_id: 0,
                    kind: 6,
                    subtype_id: 0,
                    size: 8,
                    align: 8,
                    version: 17,
                    format_value: 0,
                    signed: false,
                    fields: vec![TagField {
                        name: "label".into(),
                        type_id: 1,
                        offset: 0,
                        flags: 0,
                    }],
                },
            ],
        },
        vec![
            TagfileItem {
                kind: 0,
                flags: 0,
                type_id: 0,
                offset: 0,
                count: 0,
            },
            TagfileItem {
                kind: 1,
                flags: 0,
                type_id: 2,
                offset: usize::MAX,
                count: 1,
            },
        ],
        data,
    );

    let error = tagfile.materialize_hkx().unwrap_err();
    // Without PTCH the kind=3 field falls through to the scratch-int path,
    // which still must refuse to read past DATA at offset usize::MAX.
    assert_eq!(
        error.to_string(),
        "invalid input: TAG0 field materialization failed for class TestObject, member label, type id 1 (hkStringPtr) kind 3: invalid input: TAG0 string-as-int field at offset 18446744073709551615 is outside DATA"
    );
}
