use havok_native::cloth::reverse::reverse_cloth_data_lossy;
use havok_native::cloth::schema::{expand_from_fixture, is_known};
use havok_native::cloth::{
    ClothData, cloth_metadata_from_blob, load_cloth_hkx, validate_cloth_blob, validate_cloth_data,
};
use havok_native::hkx::read_packfile;
use havok_native::test_support;

/// Our baked cape, plus the cloth of FO4's own bathrobe when FO4_EXTRACTED_DIR is set.
fn cloth_blobs() -> Vec<(&'static str, Vec<u8>)> {
    let bathrobe = test_support::game_file("FO4_EXTRACTED_DIR", "meshes/clothes/bathrobe/outfitm.nif")
        .map(|nif| test_support::embedded_packfile(&nif, 0).expect("the bathrobe carries its cloth"));
    [Some(("synthetic cape", test_support::cape_cloth_hkx())), bathrobe.map(|blob| ("bathrobe", blob))].into_iter().flatten().collect()
}

#[test]
fn animation_blob_reports_no_cloth_data() {
    let blob = test_support::fo4_skeleton_hkx();

    let metadata = cloth_metadata_from_blob(&blob).expect("parse cloth metadata scaffold");
    assert!(metadata.object_count > 0);
    assert!(
        metadata
            .class_inventory
            .iter()
            .any(|entry| entry.class_name == "hkRootLevelContainer")
    );
    assert!(!metadata.has_cloth_data);
    assert!(!metadata.has_setup_data);
    assert!(!metadata.has_runtime_data);

    let summary = validate_cloth_blob(&blob).expect("validation should succeed for parseable blob");
    let issues = summary
        .get("issues")
        .and_then(|v| v.as_array())
        .expect("issues array");
    assert!(
        issues
            .iter()
            .any(|i| i.get("code").and_then(|c| c.as_str()) == Some("NO_CLOTH_DATA")),
        "expected NO_CLOTH_DATA error in: {summary:?}",
    );
}

#[test]
fn bathrobe_fixture_loads_validates_reverses_and_inspects() {
    for (label, blob) in cloth_blobs() {
        assert_cloth_blob_loads_validates_reverses_and_inspects(label, &blob);
    }
}

fn assert_cloth_blob_loads_validates_reverses_and_inspects(label: &str, blob: &[u8]) {
    let blob = blob.to_vec();
    let metadata = cloth_metadata_from_blob(&blob).expect("parse bathrobe cloth metadata");
    assert!(metadata.has_cloth_data);
    assert!(metadata.has_runtime_data);
    for entry in &metadata.class_inventory {
        assert!(is_known(&entry.class_name), "unknown class {}", entry.class_name);
    }
    let classnames: Vec<_> = havok_native::hkx::packfile::parse_packfile(&blob)
        .unwrap()
        .classnames
        .iter()
        .map(|entry| serde_json::json!({"name": entry.name, "position": entry.position, "signature": entry.signature}))
        .collect();
    let classnames_path = std::env::temp_dir().join(format!("cloth_classnames_{}_{label}.json", std::process::id()));
    std::fs::write(&classnames_path, serde_json::to_string(&classnames).unwrap()).unwrap();
    let fixture_names = expand_from_fixture(&classnames_path).expect("read classnames json");
    let _ = std::fs::remove_file(&classnames_path);
    assert!(fixture_names.contains("hclClothData"), "{label}");
    for name in &fixture_names {
        assert!(is_known(name), "fixture references unknown HCL class {name}");
    }

    let hkx = load_cloth_hkx(&blob).expect("load cloth HKX from bathrobe blob");
    let cloth = ClothData::from_hkx_file(&hkx).expect("bathrobe HKX must contain hclClothData");
    assert!(!cloth.name().is_empty());
    assert!(!cloth.operators().is_empty());
    let sims = cloth.sim_cloth_datas();
    assert!(!sims.is_empty());
    assert!(!sims[0].fixed_particle_indices().is_empty());

    let result = validate_cloth_data(Some(&cloth));
    assert!(
        result.is_valid(),
        "bathrobe cloth data must be lint-clean; errors: {:?}",
        result
            .errors()
            .iter()
            .map(|i| format!("{}: {}", i.code, i.message))
            .collect::<Vec<_>>(),
    );

    let sim_names: Vec<String> = sims.iter().map(|s| s.name().to_string()).collect();
    let setup = reverse_cloth_data_lossy(&cloth);
    assert!(!setup.sim_cloth_setups.is_empty());
    for (sc_setup, runtime_name) in setup.sim_cloth_setups.iter().zip(&sim_names) {
        assert_eq!(&sc_setup.name, runtime_name);
    }

    let json_str = havok_native::api::cloth_inspect_full_json(&blob)
        .expect("cloth_inspect_full_json must succeed on bathrobe");
    let root: serde_json::Value = serde_json::from_str(&json_str).unwrap();
    let particles = root["sim_cloths"][0]["particles"]
        .as_array()
        .expect("bathrobe sim cloth particles");
    assert!(!particles.is_empty());
    for p in particles {
        let pos = p["position"].as_array().expect("particle must have position");
        assert!(pos.len() >= 3);
    }
}

/// A cloth blob must round-trip byte-exact through `read_packfile` -> writer; FO4's own bathrobe
/// (written by Havok's packer) is checked when FO4_EXTRACTED_DIR is set.
#[test]
fn test_vanilla_cape_roundtrip() {
    for (label, original) in cloth_blobs() {
        assert_cloth_blob_round_trips(label, original);
    }
}

fn assert_cloth_blob_round_trips(label: &str, original: Vec<u8>) {

    let mut parsed = read_packfile(&original).expect("parse vanilla cape blob");
    // Force the writer path (otherwise save() short-circuits to source bytes).
    let _ = parsed.objects_mut();
    let reemitted = parsed.save();

    if original != reemitted {
        let divergence = original
            .iter()
            .zip(reemitted.iter())
            .position(|(a, b)| a != b);
        let len_msg = format!(
            "len(original)={} len(reemitted)={}",
            original.len(),
            reemitted.len()
        );
        let div_msg = match divergence {
            Some(off) => {
                let lo = off.saturating_sub(8);
                let hi_o = (off + 24).min(original.len());
                let hi_r = (off + 24).min(reemitted.len());
                format!(
                    "first divergence at offset 0x{off:x} ({off}); \
                     original[{lo:#x}..{hi_o:#x}]={:02x?}; \
                     reemitted[{lo:#x}..{hi_r:#x}]={:02x?}",
                    &original[lo..hi_o],
                    &reemitted[lo..hi_r],
                )
            }
            None => format!(
                "no byte differs but len mismatch (truncation at {})",
                original.len().min(reemitted.len())
            ),
        };
        panic!("{label} cloth blob must round-trip byte-exact; {len_msg}; {div_msg}");
    }
}


fn floats(value: &havok_native::hkx::types::HkxValue) -> &[f32] {
    match value {
        havok_native::hkx::types::HkxValue::F32List(values) => values,
        other => panic!("expected F32List, got {other:?}"),
    }
}

fn members_of<'a>(
    members: &'a [havok_native::hkx::HkxMember],
    name: &str,
) -> &'a havok_native::hkx::types::HkxValue {
    &members
        .iter()
        .find(|member| member.name == name)
        .unwrap_or_else(|| panic!("missing member {name}"))
        .value
}

fn items(value: &havok_native::hkx::types::HkxValue) -> &[havok_native::hkx::types::HkxValue] {
    match value {
        havok_native::hkx::types::HkxValue::Array(values) => values,
        other => panic!("expected array, got {other:?}"),
    }
}

fn pointer(value: &havok_native::hkx::types::HkxValue) -> usize {
    match value {
        havok_native::hkx::types::HkxValue::Pointer(Some(index)) => *index,
        other => panic!("expected pointer, got {other:?}"),
    }
}

fn scalar(value: &havok_native::hkx::types::HkxValue) -> f64 {
    use havok_native::hkx::types::HkxValue::*;
    match value {
        F32(v) => *v as f64,
        U32(v) => *v as f64,
        I32(v) => *v as f64,
        other => panic!("expected scalar, got {other:?}"),
    }
}

/// Conversion moves the collidable so every moving particle clears it by 1 unit (the FO76 backpack flair chain rests 0.007 away).
/// Opt-in: reads a flair from FO76_EXTRACTED_DIR.
#[test]
fn fo76_flair_collidable_clears_resting_chain() {
    let Some(nif) = test_support::game_file("FO76_EXTRACTED_DIR", "meshes/backpack_flair/peppermint_flair/peppermint_backpack_flair.nif") else {
        return;
    };
    let source = test_support::embedded_tag0(&nif, 0).expect("the flair carries its cloth");
    let report = havok_native::api::havok_convert_bytes_report(&source, "fo4")
        .expect("convert FO76 flair cloth");
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.starts_with("cloth rest contact: collidable")),
        "{:?}",
        report.warnings
    );

    let hkx = read_packfile(&report.bytes).expect("read converted packfile");
    let objects = hkx.objects();
    let sim = objects
        .iter()
        .find(|o| o.class_name == "hclSimClothData")
        .expect("sim cloth data");
    let particles = items(members_of(&sim.members, "particleDatas"));
    let masks = items(members_of(&sim.members, "staticCollisionMasks"));
    let pose = &objects[pointer(&items(members_of(&sim.members, "simClothPoses"))[0])];
    let positions = items(members_of(&pose.members, "positions"));
    let collidable =
        &objects[pointer(&items(members_of(&sim.members, "perInstanceCollidables"))[0])];
    let transform = floats(members_of(&collidable.members, "transform"));
    let shape = &objects[pointer(members_of(&collidable.members, "shape"))];
    let tetrahedra = items(members_of(&shape.members, "tetrahedraEquations"));
    let map = match members_of(&sim.members, "collidableTransformMap") {
        havok_native::hkx::types::HkxValue::Object(members) => members,
        other => panic!("expected map struct, got {other:?}"),
    };
    let offset = floats(&items(members_of(map, "offsets"))[0]);
    assert!(
        (offset[13] - 0.993).abs() < 0.01,
        "offset translation {:?}",
        &offset[12..15]
    );
    assert!(offset[12].abs() < 1e-3 && offset[14].abs() < 0.02);

    let mut min_gap = f32::INFINITY;
    for (p, particle) in particles.iter().enumerate() {
        let data = match particle {
            havok_native::hkx::types::HkxValue::Object(members) => members,
            other => panic!("expected particle struct, got {other:?}"),
        };
        if scalar(&masks[p]) as u32 & 1 == 0 || scalar(members_of(data, "invMass")) <= 0.0 {
            continue;
        }
        let position = floats(&positions[p]);
        let d = [
            position[0] - transform[12],
            position[1] - transform[13],
            position[2] - transform[14],
        ];
        let local: [f32; 3] = std::array::from_fn(|c| {
            transform[c * 4] * d[0] + transform[c * 4 + 1] * d[1] + transform[c * 4 + 2] * d[2]
        });
        let distance = tetrahedra
            .iter()
            .map(|t| {
                let e = floats(t);
                (0..4)
                    .map(|i| {
                        e[i] * local[0] + e[4 + i] * local[1] + e[8 + i] * local[2] + e[12 + i]
                    })
                    .fold(f32::NEG_INFINITY, f32::max)
            })
            .fold(f32::INFINITY, f32::min);
        min_gap = min_gap.min(distance - scalar(members_of(data, "radius")) as f32);
    }
    assert!(min_gap >= 1.0 - 1e-3, "rest clearance {min_gap}");
}
