use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use havok_native::hkx::descriptors::{DescriptorRegistry, StructureLayout};
use havok_native::hkx::types::HkxType;

fn member<'a>(
    desc: &'a havok_native::hkx::descriptors::ClassDescriptor,
    name: &str,
) -> &'a havok_native::hkx::descriptors::MemberTemplate {
    desc.members
        .iter()
        .find(|member| member.name == name)
        .expect("member exists")
}

fn temp_classxml_dir(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("havok_native_{name}_{stamp}"));
    fs::create_dir_all(&dir).expect("create temp classxml dir");
    dir
}

#[test]
fn generic_layout_reuses_base_class_tail_padding() {
    let mut registry = DescriptorRegistry::new();
    registry.set_structure_layout(StructureLayout::Generic);

    let animation = registry
        .get_all_members("hkaSplineCompressedAnimation")
        .expect("generic animation layout");
    assert_eq!(
        animation
            .iter()
            .find(|member| member.name == "type")
            .unwrap()
            .offset,
        12
    );
    assert_eq!(
        animation
            .iter()
            .find(|member| member.name == "extractedMotion")
            .unwrap()
            .offset,
        32
    );

    let reference_frame = registry
        .get_all_members("hkaDefaultAnimatedReferenceFrame")
        .expect("generic reference-frame layout");
    assert_eq!(
        reference_frame
            .iter()
            .find(|member| member.name == "up")
            .unwrap()
            .offset,
        16
    );
}

#[test]
fn from_dir_scans_without_index_and_rejects_malformed_cyclic_or_unsafe_input() {
    let dir = temp_classxml_dir("scan");
    fs::write(
        dir.join("hkTempThing_2.xml"),
        "<class name='hkTempThing' version='2' signature='0x1'><members><member name='value' type='hkInt32' offset='0' vtype='TYPE_INT32' vsubtype='TYPE_VOID'/></members></class>",
    )
    .expect("write temp classxml");
    let mut registry = DescriptorRegistry::from_dir(&dir).expect("load scanned registry");
    let desc = registry
        .get("hkTempThing")
        .unwrap()
        .expect("scanned descriptor");
    assert_eq!(desc.version, 2);
    assert_eq!(member(desc, "value").vtype, HkxType::Int32);
    fs::remove_dir_all(dir).ok();

    for (name, xml) in [
        (
            "missing_name",
            "<class version='0'><members><member name='value' offset='0' vtype='TYPE_INT32' vsubtype='TYPE_VOID'/></members></class>",
        ),
        (
            "bad_vtype",
            "<class name='hkBad' version='0'><members><member name='value' offset='0' vtype='TYPE_NOT_REAL' vsubtype='TYPE_VOID'/></members></class>",
        ),
        (
            "bad_vsubtype",
            "<class name='hkBad' version='0'><members><member name='value' offset='0' vtype='TYPE_ARRAY' vsubtype='TYPE_NOT_REAL'/></members></class>",
        ),
        (
            "bad_offset",
            "<class name='hkBad' version='0'><members><member name='value' offset='nope' vtype='TYPE_INT32' vsubtype='TYPE_VOID'/></members></class>",
        ),
        (
            "bad_arrsize",
            "<class name='hkBad' version='0'><members><member name='value' offset='0' arrsize='nope' vtype='TYPE_INT32' vsubtype='TYPE_VOID'/></members></class>",
        ),
        (
            "bad_enum",
            "<class name='hkBad' version='0'><enums><enum name='Bad'><enumitem name='BAD' value='nope'/></enum></enums></class>",
        ),
    ] {
        let dir = temp_classxml_dir(name);
        fs::write(dir.join("hkBad_0.xml"), xml).expect("write bad classxml");
        fs::write(dir.join("_index.json"), r#"{"hkBad":"hkBad_0.xml"}"#).expect("write index");

        let mut registry = DescriptorRegistry::from_dir(&dir).expect("load registry");
        assert!(registry.get("hkBad").is_err(), "case {name} should fail");

        fs::remove_dir_all(dir).ok();
    }

    let dir = temp_classxml_dir("cycle");
    fs::write(
        dir.join("hkA_0.xml"),
        "<class name='hkA' version='0' parent='hkB'><members><member name='a' offset='0' vtype='TYPE_INT32' vsubtype='TYPE_VOID'/></members></class>",
    )
    .expect("write hkA");
    fs::write(
        dir.join("hkB_0.xml"),
        "<class name='hkB' version='0' parent='hkA'><members><member name='b' offset='4' vtype='TYPE_INT32' vsubtype='TYPE_VOID'/></members></class>",
    )
    .expect("write hkB");
    fs::write(
        dir.join("_index.json"),
        r#"{"hkA":"hkA_0.xml","hkB":"hkB_0.xml"}"#,
    )
    .expect("write index");

    let mut registry = DescriptorRegistry::from_dir(&dir).expect("load registry");
    let err = registry
        .get_all_members("hkA")
        .expect_err("inheritance cycle should fail");
    assert!(err.to_string().contains("cycle"));

    fs::remove_dir_all(dir).ok();

    for (name, filename) in [
        ("absolute", "C:/outside.xml"),
        ("parent", "../outside.xml"),
        ("separator", "nested/hkBad_0.xml"),
        ("extension", "hkBad_0.txt"),
    ] {
        let dir = temp_classxml_dir(name);
        fs::write(
            dir.join("_index.json"),
            format!(r#"{{"hkBad":"{filename}"}}"#),
        )
        .expect("write unsafe index");

        assert!(
            DescriptorRegistry::from_dir(&dir).is_err(),
            "case {name} should fail"
        );

        fs::remove_dir_all(dir).ok();
    }
}

/// Registries of a bundled directory share its parsed classes, and every registry caches its
/// layouts. Each class must still describe itself as a registry reading the directory afresh.
#[test]
fn shared_registries_and_cached_layouts_match_a_fresh_directory_read() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources").join("classxml");
    let index: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&fs::read_to_string(dir.join("_index.json")).unwrap()).unwrap();
    assert!(index.len() > 500);
    for layout in [StructureLayout::Msvc, StructureLayout::Generic] {
        let mut fresh = DescriptorRegistry::from_dir(&dir).unwrap();
        let mut shared = DescriptorRegistry::for_contents_version("hk_2015.1.0-r1");
        fresh.set_structure_layout(layout);
        shared.set_structure_layout(layout);
        for class in index.keys() {
            assert_eq!(
                shared.get(class).map_err(|e| e.to_string()),
                fresh.get(class).map_err(|e| e.to_string()),
                "{class}"
            );
            let expected = fresh.get_all_members(class).map_err(|e| e.to_string());
            for _ in 0..2 {
                assert_eq!(
                    shared.get_all_members(class).map_err(|e| e.to_string()),
                    expected,
                    "{class} {layout:?}"
                );
            }
        }
    }

    let mut edited = DescriptorRegistry::for_contents_version("hk_2015.1.0-r1");
    let before = edited.get_all_members("hkaSkeleton").unwrap();
    let mut descriptor = edited.get("hkaSkeleton").unwrap().unwrap().clone();
    descriptor.members.truncate(1);
    edited.insert(descriptor);
    assert!(edited.get_all_members("hkaSkeleton").unwrap().len() < before.len());
    let mut other = DescriptorRegistry::for_contents_version("hk_2015.1.0-r1");
    assert_eq!(other.get_all_members("hkaSkeleton").unwrap(), before);
}
