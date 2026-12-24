use std::path::{Path, PathBuf};

use havok_native::test_support;

fn clean_temp(name: &str) -> PathBuf {
    let temp = std::env::temp_dir().join(format!("{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    temp
}

fn write_fixture(bytes: &[u8], destination: &Path) {
    std::fs::write(destination, bytes).unwrap_or_else(|error| {
        panic!("failed to write {}: {error}", destination.display());
    });
}

#[test]
fn convert_batch_runs_mixed_fixture_tree_with_deterministic_results() {
    let temp = clean_temp("havok_convert_batch");
    let src_root = temp.join("src");
    let dst_root = temp.join("dst");
    std::fs::create_dir_all(src_root.join("a")).unwrap();
    std::fs::create_dir_all(src_root.join("b")).unwrap();
    write_fixture(&test_support::fo4_skeleton_hkx(), &src_root.join("a/skeleton.hkx"));
    write_fixture(&test_support::fo4_character_hkx(), &src_root.join("b/character.hkx"));
    write_fixture(&test_support::fo76_character_tag0(), &src_root.join("b/fo76.hkx"));

    let result = havok_native::api::havok_convert_batch(&src_root, &dst_root, "fo4", true).unwrap();

    assert_eq!(result.converted, 3);
    assert_eq!(result.skipped, 0);
    assert_eq!(result.errors.len(), 0);
    havok_native::hkx::read_packfile(&std::fs::read(dst_root.join("a/skeleton.hkx")).unwrap())
        .unwrap();
    havok_native::hkx::read_packfile(&std::fs::read(dst_root.join("b/character.hkx")).unwrap())
        .unwrap();
    havok_native::hkx::read_packfile(&std::fs::read(dst_root.join("b/fo76.hkx")).unwrap()).unwrap();
}

#[test]
fn ps4_conversion_uses_64g_layout_and_preserves_the_model() {
    let source_bytes = test_support::fo4_skeleton_hkx();
    let source = havok_native::hkx::read_packfile(&source_bytes).unwrap();

    let converted_bytes = havok_native::api::havok_convert_ps4_bytes(&source_bytes).unwrap();
    let header = havok_native::hkx::packfile::parse_header(&converted_bytes).unwrap();
    assert_eq!(
        (
            header.pointer_size,
            header.little_endian,
            header.reuse_padding_optimization,
            header.empty_base_class_optimization,
        ),
        (8, 1, 1, 1)
    );

    let converted = havok_native::hkx::read_packfile(&converted_bytes).unwrap();
    assert_eq!(source.objects().len(), converted.objects().len());
    for (source_object, converted_object) in source.objects().iter().zip(converted.objects()) {
        assert_eq!(source_object.class_name, converted_object.class_name);
        assert_eq!(source_object.signature, converted_object.signature);
        assert_eq!(source_object.members, converted_object.members);
    }
}

#[test]
fn ps4_object_array_payloads_reuse_base_class_padding() {
    use havok_native::hkx::descriptors::{DescriptorRegistry, StructureLayout};
    use havok_native::hkx::types::HkxValue;
    use havok_native::hkx::{HkxFile, HkxMember, HkxObject};

    let named_variant = HkxValue::Object(vec![
        HkxMember {
            name: "name".to_string(),
            value: HkxValue::String {
                value: "hkaAnimationContainer".to_string(),
                is_null: false,
            },
        },
        HkxMember {
            name: "className".to_string(),
            value: HkxValue::String {
                value: "hkaAnimationContainer".to_string(),
                is_null: false,
            },
        },
        HkxMember {
            name: "variant".to_string(),
            value: HkxValue::Pointer(None),
        },
    ]);
    let file = HkxFile::from_tagxml(
        11,
        "hk_2014.1.0-r1",
        vec![HkxObject {
            name: Some("#0000".to_string()),
            offset: 0,
            signature: 0x2772_c11e,
            class_name: "hkRootLevelContainer".to_string(),
            members: vec![HkxMember {
                name: "namedVariants".to_string(),
                value: HkxValue::Array(vec![named_variant]),
            }],
        }],
    );
    let mut registry = DescriptorRegistry::for_contents_version(file.contents_version());

    let bytes =
        havok_native::hkx::write_hkx_with_layout(&file, &mut registry, StructureLayout::Generic);
    let parsed = havok_native::hkx::packfile::parse_packfile(&bytes).unwrap();
    let fixups: Vec<_> = parsed
        .local_fixups
        .iter()
        .map(|fixup| (fixup.source, fixup.target))
        .collect();

    assert_eq!(fixups, vec![(0, 16), (16, 40), (24, 64)]);
}

#[test]
fn ps4_batch_uses_nested_ps4_folder_without_reprocessing_it() {
    let temp = clean_temp("havok_convert_ps4_batch");
    let src_root = temp.join("src");
    let dst_root = src_root.join("ps4");
    std::fs::create_dir_all(src_root.join("nested")).unwrap();
    std::fs::create_dir_all(&dst_root).unwrap();
    write_fixture(&test_support::fo4_skeleton_hkx(), &src_root.join("nested/skeleton.hkx"));
    std::fs::write(dst_root.join("ignored.hkx"), b"not an hkx").unwrap();

    let first = havok_native::api::havok_convert_ps4_batch(&src_root, &dst_root, true).unwrap();
    assert_eq!(first.converted, 1);
    assert_eq!(first.skipped, 0);
    assert!(first.errors.is_empty());
    let output = dst_root.join("nested/skeleton.hkx");
    assert!(output.exists());

    let second = havok_native::api::havok_convert_ps4_batch(&src_root, &dst_root, true).unwrap();
    assert_eq!(second.converted, 0);
    assert_eq!(second.skipped, 1);
    assert!(second.errors.is_empty());
}
