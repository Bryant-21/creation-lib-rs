/// Round-trip tests for the XML bridge. HKX -> XML -> HKX must re-parse to the same object count, class names and contents_version
/// (not byte-identical: the writer re-serializes from the model). XML -> HKX -> XML must re-parse structurally identical.
use havok_native::api::{havok_hkx_to_xml, havok_xml_to_hkx};
use havok_native::hkx::read_packfile;
use havok_native::hkx::tagxml::read_tagxml_string;
use havok_native::test_support;

fn class_names(file: &havok_native::hkx::HkxFile) -> Vec<&str> {
    file.objects()
        .iter()
        .map(|o| o.class_name.as_str())
        .collect()
}

#[test]
fn hkx_to_xml_to_hkx_is_parse_equivalent() {
    let hkx_bytes = test_support::fo4_skeleton_hkx();
    let original = read_packfile(&hkx_bytes).expect("parse original HKX");
    let xml = havok_hkx_to_xml(&hkx_bytes).expect("hkx_to_xml should succeed");
    for needle in ["<hkpackfile", "<hksection", "<hkobject"] {
        assert!(xml.contains(needle), "{needle}");
    }

    let roundtrip = read_packfile(&havok_xml_to_hkx(&xml).expect("xml_to_hkx should succeed"))
        .expect("parse round-tripped HKX");
    assert_eq!(roundtrip.contents_version(), original.contents_version());
    assert_eq!(class_names(&roundtrip), class_names(&original));
}

#[test]
fn xml_to_hkx_to_xml_is_parse_equivalent_and_rejects_garbage() {
    let xml = havok_hkx_to_xml(&test_support::fo4_skeleton_hkx()).expect("synthetic skeleton as XML");
    let original = read_tagxml_string(&xml).expect("parse original XML");
    let hkx_bytes = havok_xml_to_hkx(&xml).expect("xml_to_hkx should succeed");
    assert_eq!(&hkx_bytes[0..8], b"\x57\xE0\xE0\x57\x10\xC0\xC0\x10");

    let roundtrip_xml = havok_hkx_to_xml(&hkx_bytes).expect("hkx_to_xml should succeed");
    let roundtrip = read_tagxml_string(&roundtrip_xml).expect("parse round-tripped XML");
    assert_eq!(roundtrip.contents_version(), original.contents_version());
    assert_eq!(class_names(&roundtrip), class_names(&original));

    assert!(havok_hkx_to_xml(b"not a havok file").is_err());
    assert!(havok_xml_to_hkx("<broken>no closing tag").is_err());
}
