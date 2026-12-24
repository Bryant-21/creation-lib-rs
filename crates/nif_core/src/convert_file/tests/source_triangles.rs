use super::*;
use havok_native::collision::{SourcePrimitiveShape, extract_direct_source_primitive_from_blob};

#[test]
#[ignore = "requires extracted FO76 meshes"]
fn local_fo76_triangle_bodies_retain_native_footprints() {
    let meshes = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extracted/fo76/meshes");
    let temp = tempfile::tempdir().unwrap();
    let mut checked = 0;
    for path in [
        "architecture/bldkit/siding/bld/bld_siding_wallpeaksmall_01.nif",
        "architecture/bldkit/siding/bld/bld_siding_wallpeaksmall_02_helvbookstore.nif",
        "architecture/workshop/barn/workshopexplosionwallbarnwoodwindow_generic_256.nif",
        "workshop/workshopexplosionwallsidingwoodwindow256.nif",
        "workshop/workshopexplosionwallbarnwoodwindow256.nif",
        "workshop/workshopexplosionwallmetalwindow256.nif",
    ] {
        let input = meshes.join(path);
        let output = temp.path().join("output.nif");
        let report = convert_nif_file(&input, &output, "fo76", "fo4", None, &Default::default()).unwrap();
        assert!(!report.warnings.iter().any(|w| w.contains("source collision unavailable")), "{path}: {:?}", report.warnings);
        let source = NifFile::load(input).unwrap();
        let generated = NifFile::load(output).unwrap();
        for src in source.blocks.iter().filter(|b| b.type_name == "bhkNPCollisionObject") {
            let blob = collision_physics_blob(&source, src).unwrap();
            let body_id = value_usize(src.get_field("Body ID").unwrap()).unwrap();
            let Some(SourcePrimitiveShape::Triangle(original)) = extract_direct_source_primitive_from_blob(&blob, body_id).unwrap() else { continue };
            let parent = source.get_block(field_ref(src, "Target").unwrap() as usize).unwrap();
            let name = string_field(parent, "Name").unwrap();
            let dst_parent = generated.blocks.iter().find(|b| b.type_name == parent.type_name && string_field(b, "Name").as_ref() == Some(&name)).unwrap();
            let binding = generated.get_block(field_ref(dst_parent, "Collision Object").unwrap() as usize).unwrap();
            let output_blob = collision_physics_blob(&generated, binding).unwrap();
            let id = value_usize(binding.get_field("Body ID").unwrap()).unwrap();
            let Some(SourcePrimitiveShape::Triangle(actual)) = extract_direct_source_primitive_from_blob(&output_blob, id).unwrap() else { panic!("{path} {name}: triangle missing") };
            assert_eq!(actual.vertices, original.vertices, "{path} {name}");
            assert_eq!(actual.planes, original.planes);
            assert_eq!(actual.faces, original.faces);
            assert_eq!(actual.indices, original.indices);
            assert_eq!(actual.convex_radius, original.convex_radius);
            let summary: serde_json::Value = serde_json::from_str(&havok_native::api::havok_collision_summary(&output_blob).unwrap()).unwrap();
            let body = &summary["bodies"][id];
            if name.starts_with("GlassChunk") {
                assert!(body["inverse_mass"].as_f64().is_some_and(|v| v > 0.0), "{path} {name}: {body}");
                assert_eq!(body["layer"], 19);
                let source = SourceCollisionContext::new(&blob).body_metadata(body_id);
                let target = SourceCollisionContext::new(&output_blob).body_metadata(id);
                assert_eq!(source.position, target.position);
                assert_eq!(source.orientation, target.orientation);
            } else {
                assert_eq!(body["motion_id"], i32::MAX);
                assert_eq!(body["layer"], 1);
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 10);
}
