use std::collections::HashMap;
use std::path::PathBuf;

use havok_native::animation::parsers::CharacterRecord;
use havok_native::asset::discovery::{FileEntry, classify_category};
use havok_native::asset::manifest::build_manifests;

fn make_entry(rel_path: &str, role: &str) -> FileEntry {
    FileEntry {
        abs_path: PathBuf::from(rel_path),
        rel_path: rel_path.to_string(),
        role: role.to_string(),
        category: classify_category(rel_path).to_string(),
        file_type: rel_path.rsplit('.').next().unwrap_or("").to_string(),
        is_xml: rel_path.ends_with(".xml") || rel_path.ends_with(".agx"),
    }
}

#[test]
fn manifests_group_by_root_with_typed_ids_and_skip_unrooted_entries() {
    let entries = vec![
        make_entry("UniqueBehaviors/FlamerFX/Behaviors/flamer.xml", "behavior"),
        make_entry(
            "UniqueBehaviors/FlamerFX/Characters/flamer.xml",
            "character",
        ),
        make_entry(
            "UniqueBehaviors/FlamerFX/CharacterAssets/skeleton.hkx",
            "skeleton",
        ),
        make_entry("Actors/Deathclaw/Behaviors/deathclaw.xml", "behavior"),
        make_entry(
            "GenericBehaviors/Workshop/Behaviors/workshop.xml",
            "behavior",
        ),
        make_entry("AnimTextData/foo.txt", "asset"),
    ];

    let manifests = build_manifests(&entries, &HashMap::new(), "fo4");
    assert_eq!(manifests.len(), 3);
    for (id_part, manifest_type, file_count) in [
        ("FlamerFX", "weapon_fx", 3),
        ("Deathclaw", "actor", 1),
        ("Workshop", "generic_fx", 1),
    ] {
        let manifest = manifests
            .iter()
            .find(|m| m.id.contains(id_part))
            .unwrap_or_else(|| panic!("{id_part} manifest not found"));
        assert!(manifest.id.starts_with("fo4/"), "{}", manifest.id);
        assert_eq!(manifest.manifest_type, manifest_type, "{id_part}");
        assert_eq!(manifest.files.len(), file_count, "{id_part}");
        assert_eq!(manifest.file_count, file_count, "{id_part}");
    }
}

#[test]
fn manifest_skeleton_dependency_only_for_rigs_outside_the_manifest() {
    for (character, rig_name, expected_dependency) in [
        (
            "UniqueBehaviors/FlamerFX/Characters/flamerproject.hkx",
            "../../Actors/Character/CharacterAssets/skeleton.hkx",
            Some("fo4/Actors/Character"),
        ),
        (
            "Actors/Deathclaw/Characters/deathclaw.hkx",
            "CharacterAssets/skeleton.hkx",
            None,
        ),
    ] {
        let entries = vec![make_entry(character, "character")];
        let character_data = HashMap::from([(
            character.to_string(),
            CharacterRecord {
                rig_name: rig_name.to_string(),
                behavior_filename: String::new(),
                model_up: String::new(),
                model_forward: String::new(),
                model_right: String::new(),
            },
        )]);

        let manifests = build_manifests(&entries, &character_data, "fo4");
        assert_eq!(manifests.len(), 1);
        let dependencies = &manifests[0].dependencies;
        match expected_dependency {
            Some(depends_on) => {
                assert_eq!(dependencies.len(), 1, "{character}");
                assert_eq!(dependencies[0].dep_type, "skeleton");
                assert_eq!(dependencies[0].depends_on, depends_on);
            }
            None => assert!(dependencies.is_empty(), "{character}"),
        }
    }
}
