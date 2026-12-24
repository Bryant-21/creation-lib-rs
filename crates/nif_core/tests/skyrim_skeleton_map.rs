use std::path::PathBuf;

use nif_core_native::skin::bone_remap::SkeletonMap;

/// Skyrim joints must land on the FO4 joint at the same place on the body: Spn0/1/2 sit at FO4
/// SPINE1/SPINE2/Chest height and ForearmTwist1 (not Twist2) is the one next to the hand.
#[test]
fn skyrim_spine_and_forearm_twists_map_to_matching_fo4_joints() {
    let maps = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../conversion/src/embedded/translation_maps");
    let map = SkeletonMap::load(&maps, "skyrimse", "fo4").unwrap();
    for (skyrim, fo4) in [
        ("NPC Spine [Spn0]", "SPINE1"),
        ("NPC Spine1 [Spn1]", "Spine2_skin"),
        ("NPC Spine2 [Spn2]", "Chest_skin"),
        ("NPC L ForearmTwist1 [LLt1]", "LArm_ForeArm3_skin"),
        ("NPC L ForearmTwist2 [LLt2]", "LArm_ForeArm2_skin"),
        ("NPC R ForearmTwist1 [RLt1]", "RArm_ForeArm3_skin"),
        ("NPC R ForearmTwist2 [RLt2]", "RArm_ForeArm2_skin"),
    ] {
        assert_eq!(map.lookup(skyrim), Some(fo4), "{skyrim}");
    }
}

/// FO4 numbers fingers from the thumb (Finger1x); Skyrim's Finger0x and FO3's Thumb are the thumb.
#[test]
fn fingers_map_thumb_to_fo4_finger1_and_pinky_to_finger5() {
    let maps = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../conversion/src/embedded/translation_maps");
    let skyrim = SkeletonMap::load(&maps, "skyrimse", "fo4").unwrap();
    for (from, to) in [("NPC L Finger00 [LF00]", "LArm_Finger11"), ("NPC R Finger42 [RF42]", "RArm_Finger53")] {
        assert_eq!(skyrim.lookup(from), Some(to), "{from}");
    }
    let fo3 = SkeletonMap::load(&maps, "fo3", "fo4").unwrap();
    for (from, to) in [("Bip01 L Thumb1", "LArm_Finger11"), ("Bip01 L Finger1", "LArm_Finger21"), ("Bip01 R Finger42", "RArm_Finger53")] {
        assert_eq!(fo3.lookup(from), Some(to), "{from}");
    }
}
