// Tests the `model_info` MODT codec against the real generated schema (authoring_serialize.rs's
// `model_info_roundtrips_*` unit tests use the same payloads with a hand-built `SchemaSubrecordJson`). Each
// test skips if the generated schema doesn't report codec=`model_info` for MODT. Fixtures are payloads built
// in the test: rows of made-up hashes with the real row layout.

use esp_authoring_core::plugin_runtime::authoring::authoring_serialize::compact_model_info_payload_json;
use esp_authoring_core::plugin_runtime::{compiled_schema_for_game_str, encode_model_info_json};

/// A MODT payload of `<I4sI>` rows (file hash, extension, folder hash) with made-up hashes.
fn synthetic_modt(textures: u32, addon_nodes: &[u32], srgb_count: u32, materials: u32) -> Vec<u8> {
    let mut data = Vec::new();
    for value in [4, textures, addon_nodes.len() as u32, srgb_count, materials] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    let row = |data: &mut Vec<u8>, index: u32, extension: &[u8; 4]| {
        data.extend_from_slice(&index.wrapping_mul(0x9E37_79B1).to_le_bytes());
        data.extend_from_slice(extension);
        data.extend_from_slice(&(0xC000_0000 | (index % 3)).to_le_bytes());
    };
    for index in 0..textures {
        row(&mut data, index, b"dds\0");
    }
    for node in addon_nodes {
        data.extend_from_slice(&node.to_le_bytes());
    }
    for index in 0..materials {
        row(&mut data, 1000 + index, b"bgsm");
    }
    data
}

fn assert_model_info_roundtrips(record_signature: &str, data: Vec<u8>) {
    let schema = compiled_schema_for_game_str("fo4").expect("fo4 schema must load");
    let record_def = schema
        .record_def(record_signature)
        .unwrap_or_else(|| panic!("{record_signature} must be defined in the fo4 schema"));
    let spec = record_def
        .subrecords
        .iter()
        .find(|sub| sub.id == "MODT")
        .unwrap_or_else(|| panic!("{record_signature} must declare a MODT subrecord"))
        .clone();

    if spec.codec.as_deref() != Some("model_info") {
        eprintln!(
            "skipping modt_roundtrip ({record_signature}): MODT still codec={:?}, \
             pending schema_forge regen",
            spec.codec
        );
        return;
    }

    let decoded = compact_model_info_payload_json(&data, &spec, &schema, &[], "Fallout4.esm")
        .unwrap_or_else(|| panic!("{record_signature} MODT should decode through the real schema"));
    let mapping = decoded.as_object().expect("decoded object").clone();
    let encoded = encode_model_info_json(&spec, &mapping, "MODT")
        .expect("model_info should re-encode through the real schema");
    assert_eq!(
        encoded, data,
        "byte-exact round-trip failed for {record_signature} MODT"
    );
}

#[test]
fn modt_roundtrips_textures_and_single_material() {
    // 19 textures (ext "dds"), 0 addon nodes, srgb_count=15, 1 material (ext "bgsm").
    assert_model_info_roundtrips(
        "STAT",
        synthetic_modt(19, &[], 15, 1),
    );
}

#[test]
fn modt_roundtrips_addon_nodes_and_multiple_materials() {
    // 21 textures, 1 addon node, srgb_count=13, 3 materials (ext "bgsm").
    assert_model_info_roundtrips(
        "TERM",
        synthetic_modt(21, &[195], 13, 3),
    );
}
