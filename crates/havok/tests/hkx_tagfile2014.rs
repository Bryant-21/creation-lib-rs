//! Tagfile2014 (binary tagfile v13) reader tests on synthetic v13 buffers built byte by byte from the stream
//! encoding. There is no vendored fixture, since a Skyrim install is not guaranteed in CI.

use havok_native::hkx::tagfile2014::{
    BINARY_MAGIC_0, BINARY_MAGIC_1, TAGFILE_VERSION_2014_2, is_binary_tagfile_magic, parse_header,
    read_tagfile2014, write_tagfile2014,
};
use havok_native::hkx::types::HkxValue;
use havok_native::hkx::{HkxFile, HkxMember, HkxObject};

fn synthesize_header_only(magic_le: bool, tag: u32, version: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(16);
    if magic_le {
        buf.extend_from_slice(&BINARY_MAGIC_0.to_le_bytes());
        buf.extend_from_slice(&BINARY_MAGIC_1.to_le_bytes());
    } else {
        buf.extend_from_slice(&BINARY_MAGIC_0.to_be_bytes());
        buf.extend_from_slice(&BINARY_MAGIC_1.to_be_bytes());
    }
    buf.extend_from_slice(&tag.to_le_bytes());
    buf.extend_from_slice(&version.to_le_bytes());
    buf
}

fn vle_signed(value: i64) -> Vec<u8> {
    let neg = value < 0;
    let mag = if neg { (-value) as u64 } else { value as u64 };
    let mut out = Vec::new();
    let first_mag = (mag & 0x3F) as u8;
    let mut remaining = mag >> 6;
    let cont = remaining != 0;
    let mut first = (first_mag << 1) | u8::from(neg);
    if cont {
        first |= 0x80;
    }
    out.push(first);
    while remaining != 0 {
        let chunk = (remaining & 0x7F) as u8;
        remaining >>= 7;
        let cont = remaining != 0;
        out.push(if cont { chunk | 0x80 } else { chunk });
    }
    out
}

fn vle_string(s: &str) -> Vec<u8> {
    let mut out = vle_signed(s.len() as i64);
    out.extend_from_slice(s.as_bytes());
    out
}

const SYNTH_TAG_FILE_INFO: i64 = 1;
const SYNTH_TAG_METADATA: i64 = 2;
const SYNTH_TAG_FILE_END: i64 = 7;

#[test]
fn magic_detection_and_header_parse_accept_valid_prefixes_and_reject_bad_ones() {
    assert!(is_binary_tagfile_magic(&synthesize_header_only(true, 1, 13)));
    assert!(is_binary_tagfile_magic(&synthesize_header_only(false, 1, 13)));
    let mut bogus = vec![0u8; 16];
    bogus[0..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    for short in [&bogus[..], &[], &[0x1E], &[0x1E, 0x0D, 0xB0, 0xCA, 0xCE, 0xFA, 0x11]] {
        assert!(!is_binary_tagfile_magic(short));
    }

    let mut le = synthesize_header_only(true, 1, TAGFILE_VERSION_2014_2);
    le.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_INFO));
    let mut be = Vec::new();
    be.extend_from_slice(&BINARY_MAGIC_0.to_be_bytes());
    be.extend_from_slice(&BINARY_MAGIC_1.to_be_bytes());
    be.extend_from_slice(&1u32.to_be_bytes());
    be.extend_from_slice(&TAGFILE_VERSION_2014_2.to_be_bytes());
    be.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_INFO));
    // HCT 2014 exports put the stream directly after the two magic words.
    let mut hct = BINARY_MAGIC_0.to_le_bytes().to_vec();
    hct.extend_from_slice(&BINARY_MAGIC_1.to_le_bytes());
    hct.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_INFO));
    hct.extend_from_slice(&vle_signed(3));
    for (label, buf, swap, offset) in [("le", le, false, 16), ("be", be, true, 16), ("hct", hct, false, 8)] {
        let header = parse_header(&buf).unwrap_or_else(|error| panic!("{label}: {error}"));
        assert_eq!(header.swap_bytes, swap, "{label}");
        assert_eq!(header.stream_offset, offset, "{label}");
    }

    let mut bad_magic0 = synthesize_header_only(true, 1, TAGFILE_VERSION_2014_2);
    bad_magic0[0..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    let mut bad_magic1 = synthesize_header_only(true, 1, TAGFILE_VERSION_2014_2);
    bad_magic1[4..8].copy_from_slice(&0u32.to_le_bytes());
    for (buf, message) in [
        (vec![0u8; 7], "Tagfile2014 magic requires"),
        (bad_magic0, "magic0 mismatch"),
        (bad_magic1, "magic1 mismatch"),
        (synthesize_header_only(true, 1, 11), "starts with tag"),
        (synthesize_header_only(true, 7, TAGFILE_VERSION_2014_2), "starts with tag"),
    ] {
        let error = parse_header(&buf).unwrap_err().to_string();
        assert!(error.contains(message), "expected {message:?}, got {error}");
    }
}

#[test]
fn object_free_streams_materialize_empty_and_malformed_starts_are_rejected() {
    let header = synthesize_header_only(true, 1, 13);
    let err = read_tagfile2014(&header).unwrap_err().to_string();
    assert!(err.contains("truncated") || err.contains("VLE"), "{err}");

    let mut metadata_first = header.clone();
    metadata_first.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    let err = read_tagfile2014(&metadata_first).unwrap_err().to_string();
    assert!(
        err.contains("starts with tag 2") && err.contains("expected TAG_FILE_INFO"),
        "{err}"
    );

    let mut info_only = header.clone();
    info_only.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_INFO));
    info_only.extend_from_slice(&vle_signed(3));

    let mut one_class = info_only.clone();
    one_class.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    one_class.extend_from_slice(&vle_string("TestClass"));
    one_class.extend_from_slice(&vle_signed(0));
    one_class.extend_from_slice(&vle_signed(-1)); // parent index
    one_class.extend_from_slice(&vle_signed(1));
    one_class.extend_from_slice(&vle_string("x"));
    one_class.extend_from_slice(&vle_signed(3)); // TYPE_REAL

    // STRUCT field-type bits require an extra class-name string after the
    // legacy type; the codec must advance past it rather than desync.
    const LT_TYPE_STRUCT: u32 = 9;
    let mut struct_field = info_only.clone();
    struct_field.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    struct_field.extend_from_slice(&vle_string("StructPayload"));
    struct_field.extend_from_slice(&vle_signed(0));
    struct_field.extend_from_slice(&vle_signed(-1));
    struct_field.extend_from_slice(&vle_signed(0));
    struct_field.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    struct_field.extend_from_slice(&vle_string("Container"));
    struct_field.extend_from_slice(&vle_signed(0));
    struct_field.extend_from_slice(&vle_signed(-1));
    struct_field.extend_from_slice(&vle_signed(1));
    struct_field.extend_from_slice(&vle_string("payload"));
    struct_field.extend_from_slice(&vle_signed(LT_TYPE_STRUCT as i64));
    struct_field.extend_from_slice(&vle_signed(-2)); // backref "StructPayload"

    for (label, mut buf) in [
        ("info_only", info_only),
        ("one_class", one_class),
        ("struct_field", struct_field),
    ] {
        buf.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_END));
        let hkx = read_tagfile2014(&buf).unwrap_or_else(|error| panic!("{label}: {error}"));
        assert!(hkx.objects().is_empty(), "{label}");
    }
}

#[test]
fn write_minimal_v13_object_graph_round_trips_through_reader() {
    let hkx = HkxFile::from_tagxml(
        11,
        "hk_2014.1.0-r1",
        vec![
            HkxObject {
                name: Some("#0001".to_string()),
                offset: 0,
                signature: 0,
                class_name: "Container".to_string(),
                members: vec![
                    HkxMember {
                        name: "name".to_string(),
                        value: HkxValue::String {
                            value: "root".to_string(),
                            is_null: false,
                        },
                    },
                    HkxMember {
                        name: "child".to_string(),
                        value: HkxValue::Pointer(Some(1)),
                    },
                ],
            },
            HkxObject {
                name: Some("#0002".to_string()),
                offset: 0,
                signature: 0,
                class_name: "Child".to_string(),
                members: vec![HkxMember {
                    name: "value".to_string(),
                    value: HkxValue::I64(42),
                }],
            },
        ],
    );

    let bytes = write_tagfile2014(&hkx).expect("minimal v13 writer should accept simple graph");
    assert!(is_binary_tagfile_magic(&bytes));

    let reparsed = read_tagfile2014(&bytes).expect("writer output should parse");
    assert_eq!(reparsed.objects(), hkx.objects());
}

const LT_TYPE_OBJECT: u32 = 8;
const LT_TYPE_STRUCT: u32 = 9;
const LT_TYPE_CSTRING: u32 = 10;
const LT_TYPE_ARRAY: u32 = 0x10;

const SYNTH_TAG_OBJECT_REMEMBER: i64 = 4;

/// Presence bitfield from bools: bit `i` (LSB-first within byte `i/8`) flags member `i`; padding bits are zero.
fn presence_bytes(flags: &[bool]) -> Vec<u8> {
    let n = flags.len();
    let num_bytes = n.div_ceil(8).max(1);
    let mut out = vec![0u8; num_bytes];
    for (i, &flag) in flags.iter().enumerate() {
        if flag {
            out[i / 8] |= 1 << (i % 8);
        }
    }
    out
}

/// classes:
///   1. hkaSkeleton                 (one CSTRING field "name")
///   2. hkRootLevelContainerNamedVariant (CSTRING name, CSTRING className, OBJECT variant)
///   3. hkRootLevelContainer        (one ARRAY-of-STRUCT field "namedVariants")
/// objects:
///   #1 (REMEMBER, id=1) hkRootLevelContainer with namedVariants[0]
///      = { name="myskel", className="hkaSkeleton", variant=id 2 }
///   #2 (REMEMBER, id=2) hkaSkeleton with name="MySkeletonName"
#[test]
fn sub_commit_d_root_level_container_with_skeleton_pointer_materializes() {
    let mut buf = synthesize_header_only(true, 1, 13);
    buf.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_INFO));
    buf.extend_from_slice(&vle_signed(3));

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    buf.extend_from_slice(&vle_string("hkaSkeleton"));
    buf.extend_from_slice(&vle_signed(0));
    buf.extend_from_slice(&vle_signed(-1));
    buf.extend_from_slice(&vle_signed(1));
    buf.extend_from_slice(&vle_string("name"));
    buf.extend_from_slice(&vle_signed(LT_TYPE_CSTRING as i64));

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    buf.extend_from_slice(&vle_string("hkRootLevelContainerNamedVariant"));
    buf.extend_from_slice(&vle_signed(0));
    buf.extend_from_slice(&vle_signed(-1));
    buf.extend_from_slice(&vle_signed(3));
    buf.extend_from_slice(&vle_string("name"));
    buf.extend_from_slice(&vle_signed(LT_TYPE_CSTRING as i64));
    buf.extend_from_slice(&vle_string("className"));
    buf.extend_from_slice(&vle_signed(LT_TYPE_CSTRING as i64));
    buf.extend_from_slice(&vle_string("variant"));
    buf.extend_from_slice(&vle_signed(LT_TYPE_OBJECT as i64));
    buf.extend_from_slice(&vle_signed(0)); // OBJECT class name = "" (HK_NULL backref)

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    buf.extend_from_slice(&vle_string("hkRootLevelContainer"));
    buf.extend_from_slice(&vle_signed(0));
    buf.extend_from_slice(&vle_signed(-1));
    buf.extend_from_slice(&vle_signed(1));
    buf.extend_from_slice(&vle_string("namedVariants"));
    buf.extend_from_slice(&vle_signed((LT_TYPE_ARRAY | LT_TYPE_STRUCT) as i64));
    // ARRAY-of-STRUCT: the element class name follows the legacy type, as a backref into prev_strings. Pushed strings by slot:
    // hkaSkeleton 2, name 3, hkRootLevelContainerNamedVariant 4, className 5, variant 6, hkRootLevelContainer 7, namedVariants 8;
    // the second "name" is a backref and pushes nothing.
    buf.extend_from_slice(&vle_signed(-4));

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_OBJECT_REMEMBER));
    buf.extend_from_slice(&vle_signed(3)); // class id = hkRootLevelContainer
    buf.extend_from_slice(&presence_bytes(&[true]));
    buf.extend_from_slice(&vle_signed(1));
    buf.extend_from_slice(&presence_bytes(&[true, true, true]));
    buf.extend_from_slice(&vle_string("myskel"));
    buf.extend_from_slice(&vle_signed(-2));
    // variant: forward-ref pointer to remembered_id 2 (the skeleton, read next).
    buf.extend_from_slice(&vle_signed(2));

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_OBJECT_REMEMBER));
    buf.extend_from_slice(&vle_signed(1)); // class id = hkaSkeleton
    buf.extend_from_slice(&presence_bytes(&[true]));
    buf.extend_from_slice(&vle_string("MySkeletonName"));

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_END));

    let hkx = read_tagfile2014(&buf).expect("synthesized hkRootLevelContainer fixture parses");
    assert_eq!(
        hkx.objects().len(),
        2,
        "two REMEMBER objects materialize: container + skeleton"
    );

    let container = &hkx.objects()[0];
    assert_eq!(container.class_name, "hkRootLevelContainer");
    let variants_member = container
        .members
        .iter()
        .find(|m| m.name == "namedVariants")
        .expect("namedVariants member present");
    let variant_array = match &variants_member.value {
        HkxValue::Array(elements) => elements,
        other => panic!("expected Array for namedVariants, got {other:?}"),
    };
    assert_eq!(variant_array.len(), 1, "exactly one variant");

    let variant_struct = match &variant_array[0] {
        HkxValue::TypedObject {
            class_name,
            members,
        } => {
            assert_eq!(class_name, "hkRootLevelContainerNamedVariant");
            members
        }
        other => panic!("expected TypedObject for variant, got {other:?}"),
    };
    let name = variant_struct
        .iter()
        .find(|m| m.name == "name")
        .expect("variant has name");
    let class_name = variant_struct
        .iter()
        .find(|m| m.name == "className")
        .expect("variant has className");
    let pointer = variant_struct
        .iter()
        .find(|m| m.name == "variant")
        .expect("variant has variant pointer");
    match &name.value {
        HkxValue::String { value, .. } => assert_eq!(value, "myskel"),
        other => panic!("expected String for name, got {other:?}"),
    }
    match &class_name.value {
        HkxValue::String { value, .. } => assert_eq!(value, "hkaSkeleton"),
        other => panic!("expected String for className, got {other:?}"),
    }
    match &pointer.value {
        HkxValue::Pointer(Some(target)) => assert_eq!(
            *target, 1,
            "variant pointer should resolve to skeleton object_index 1"
        ),
        other => panic!("expected Pointer(Some(1)), got {other:?}"),
    }

    let skeleton = &hkx.objects()[1];
    assert_eq!(skeleton.class_name, "hkaSkeleton");
    let skel_name = skeleton
        .members
        .iter()
        .find(|m| m.name == "name")
        .expect("skeleton has name");
    match &skel_name.value {
        HkxValue::String { value, .. } => assert_eq!(value, "MySkeletonName"),
        other => panic!("expected String for skeleton name, got {other:?}"),
    }
}

/// TUPLE(3)+REAL field (a C-array of 3 floats): the reader must emit an Array of 3 F32 values, not a scalar.
#[test]
fn tuple_real_3_decodes_as_array_of_three_f32_values() {
    const LT_TYPE_REAL: u32 = 3;
    const LT_TYPE_TUPLE: u32 = 0x20;
    let tuple_real_3 = LT_TYPE_REAL | LT_TYPE_TUPLE;

    let mut buf = synthesize_header_only(true, 1, 13);
    buf.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_INFO));
    buf.extend_from_slice(&vle_signed(3));

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    buf.extend_from_slice(&vle_string("Vec3Class"));
    buf.extend_from_slice(&vle_signed(0));
    buf.extend_from_slice(&vle_signed(-1));
    buf.extend_from_slice(&vle_signed(1));
    buf.extend_from_slice(&vle_string("pos"));
    buf.extend_from_slice(&vle_signed(tuple_real_3 as i64));
    buf.extend_from_slice(&vle_signed(3)); // tuple_count = 3

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_OBJECT_REMEMBER));
    buf.extend_from_slice(&vle_signed(1));
    buf.extend_from_slice(&presence_bytes(&[true]));
    buf.extend_from_slice(&1.0f32.to_le_bytes());
    buf.extend_from_slice(&2.0f32.to_le_bytes());
    buf.extend_from_slice(&3.0f32.to_le_bytes());

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_END));

    let hkx = read_tagfile2014(&buf).expect("TUPLE+REAL stream materializes");
    assert_eq!(hkx.objects().len(), 1);
    let pos = hkx.objects()[0]
        .members
        .iter()
        .find(|m| m.name == "pos")
        .expect("pos member present");
    match &pos.value {
        HkxValue::Array(elems) => {
            assert_eq!(elems.len(), 3, "expected 3 elements");
            assert_eq!(elems[0], HkxValue::F32(1.0));
            assert_eq!(elems[1], HkxValue::F32(2.0));
            assert_eq!(elems[2], HkxValue::F32(3.0));
        }
        other => panic!("expected Array for TUPLE+REAL, got {other:?}"),
    }
}

/// v6+ FILE_INFO sets real_is_double; VEC_4 fields then read 4 f64 values
/// and narrow them to f32 for the HkxValue::F32List public model.
#[test]
fn v6_file_info_double_precision_vec4_narrows_to_f32_list() {
    const LT_TYPE_VEC_4: u32 = 4;

    let mut buf = synthesize_header_only(true, 1, 13);
    buf.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_INFO));
    buf.extend_from_slice(&vle_signed(6));
    buf.extend_from_slice(&vle_string("sdk_ver")); // contents version string (v4+)
    buf.extend_from_slice(&0u16.to_le_bytes()); // max_predicate (v5+)
    buf.extend_from_slice(&0u16.to_le_bytes()); // num_verified (v5+)
    // v6: real_is_double is set implicitly (no extra stream bytes)

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    buf.extend_from_slice(&vle_string("PosClass"));
    buf.extend_from_slice(&vle_signed(0));
    buf.extend_from_slice(&vle_signed(-1));
    buf.extend_from_slice(&vle_signed(1));
    buf.extend_from_slice(&vle_string("q"));
    buf.extend_from_slice(&vle_signed(LT_TYPE_VEC_4 as i64));

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_OBJECT_REMEMBER));
    buf.extend_from_slice(&vle_signed(1));
    buf.extend_from_slice(&presence_bytes(&[true]));
    buf.extend_from_slice(&1.5f64.to_le_bytes());
    buf.extend_from_slice(&2.5f64.to_le_bytes());
    buf.extend_from_slice(&3.5f64.to_le_bytes());
    buf.extend_from_slice(&0.0f64.to_le_bytes());

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_END));

    let hkx = read_tagfile2014(&buf).expect("v6 double-precision stream materializes");
    assert_eq!(hkx.objects().len(), 1);
    let q = hkx.objects()[0]
        .members
        .iter()
        .find(|m| m.name == "q")
        .expect("q member present");
    match &q.value {
        HkxValue::F32List(floats) => {
            assert_eq!(floats.len(), 4);
            assert!((floats[0] - 1.5f32).abs() < 1e-6);
            assert!((floats[1] - 2.5f32).abs() < 1e-6);
            assert!((floats[2] - 3.5f32).abs() < 1e-6);
            assert!(floats[3].abs() < 1e-6);
        }
        other => panic!("expected F32List for VEC_4 double-precision, got {other:?}"),
    }
}

/// KIND_RECORD field-major encoding: TUPLE(2)+STRUCT with 2 fields each. The writer emits one presence bit per
/// struct field, then all values for each present field (x[0], x[1], y[0], y[1]).
#[test]
fn tuple_struct_uses_shared_field_bitmap_then_column_major_data() {
    const LT_TYPE_REAL: u32 = 3;
    const LT_TYPE_STRUCT_CODE: u32 = 9;
    const LT_TYPE_TUPLE: u32 = 0x20;
    let tuple_struct_2 = LT_TYPE_STRUCT_CODE | LT_TYPE_TUPLE;

    let mut buf = synthesize_header_only(true, 1, 13);
    buf.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_INFO));
    buf.extend_from_slice(&vle_signed(3));

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    buf.extend_from_slice(&vle_string("Pair"));
    buf.extend_from_slice(&vle_signed(0));
    buf.extend_from_slice(&vle_signed(-1));
    buf.extend_from_slice(&vle_signed(2));
    buf.extend_from_slice(&vle_string("x"));
    buf.extend_from_slice(&vle_signed(LT_TYPE_REAL as i64));
    buf.extend_from_slice(&vle_string("y"));
    buf.extend_from_slice(&vle_signed(LT_TYPE_REAL as i64));

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_METADATA));
    buf.extend_from_slice(&vle_string("Container"));
    buf.extend_from_slice(&vle_signed(0));
    buf.extend_from_slice(&vle_signed(-1));
    buf.extend_from_slice(&vle_signed(1));
    buf.extend_from_slice(&vle_string("pairs"));
    buf.extend_from_slice(&vle_signed(tuple_struct_2 as i64));
    buf.extend_from_slice(&vle_signed(2)); // tuple_count = 2
    // STRUCT class name = "Pair" (backref: "Pair" was slot 2 in prev_strings)
    buf.extend_from_slice(&vle_signed(-2));

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_OBJECT_REMEMBER));
    buf.extend_from_slice(&vle_signed(2));
    buf.extend_from_slice(&presence_bytes(&[true]));
    // TUPLE(2)+STRUCT "pairs": one shared bit per Pair field; x and y present.
    buf.extend_from_slice(&presence_bytes(&[true, true]));
    buf.extend_from_slice(&1.0f32.to_le_bytes());
    buf.extend_from_slice(&3.0f32.to_le_bytes());
    buf.extend_from_slice(&2.0f32.to_le_bytes());
    buf.extend_from_slice(&4.0f32.to_le_bytes());

    buf.extend_from_slice(&vle_signed(SYNTH_TAG_FILE_END));

    let hkx = read_tagfile2014(&buf).expect("TUPLE+STRUCT stream materializes");
    assert_eq!(hkx.objects().len(), 1);
    let pairs = hkx.objects()[0]
        .members
        .iter()
        .find(|m| m.name == "pairs")
        .expect("pairs member present");
    let elems = match &pairs.value {
        HkxValue::Array(e) => e,
        other => panic!("expected Array for TUPLE+STRUCT, got {other:?}"),
    };
    assert_eq!(elems.len(), 2, "two tuple elements");

    let check = |elem: &HkxValue, fx: f32, fy: f32| {
        let members = match elem {
            HkxValue::TypedObject { members, .. } => members,
            other => panic!("expected TypedObject element, got {other:?}"),
        };
        let x_val = members.iter().find(|m| m.name == "x").expect("x present");
        let y_val = members.iter().find(|m| m.name == "y").expect("y present");
        assert_eq!(x_val.value, HkxValue::F32(fx), "element x");
        assert_eq!(y_val.value, HkxValue::F32(fy), "element y");
    };
    check(&elems[0], 1.0, 2.0);
    check(&elems[1], 3.0, 4.0);
}
