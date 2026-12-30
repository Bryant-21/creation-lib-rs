//! AnimationBridge Skyrim staging. Real-data tests skip when the extracted Skyrim data or the bridge
//! fixtures are absent.

use std::fs;
use std::path::{Path, PathBuf};

use havok_native::animation::bridge::b21clip::{self, Channel, Clip, Event, Track};
use havok_native::animation::bridge::{FamilySource, behavior_closure, bridge_family, skyrim};

const ACTORS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../extracted/skyrimse/meshes/actors");
const BOUNDANIMS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../extracted/skyrimse/meshes/animationdata/boundanims");

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../mods/fusion-framework-fo4/tests/animation/fixtures")
}

fn stage(project: &str, character: &str, skeleton: &str, bound: &str) -> Option<havok_native::animation::bridge::BridgeFamily> {
    let root = Path::new(ACTORS).join(project);
    let character = fs::read(root.join(character)).ok()?;
    let skeleton = fs::read(root.join(skeleton)).unwrap();
    let read = |path: &str| fs::read(root.join(path.replace('\\', "/"))).map_err(|e| format!("{path}: {e}"));
    let behaviors = behavior_closure(&character, read).unwrap();
    let bound = fs::read_to_string(Path::new(BOUNDANIMS).join(bound)).ok();
    let source = FamilySource { skeleton_hkx: &skeleton, character_hkx: &character, behavior_hkx: &behaviors, bound_anims: bound.as_deref(), scene_clips: &[] };
    Some(bridge_family(&source, read).unwrap())
}

fn troll() -> Option<havok_native::animation::bridge::BridgeFamily> {
    stage("troll", "characters/troll.hkx", "character assets/skeleton.hkx", "anims_trollproject.txt")
}

#[test]
fn troll_clips_match_the_bridge_host_fixtures_byte_for_byte() {
    let Some(family) = troll() else {
        eprintln!("skipped: no extracted Skyrim troll");
        return;
    };
    let mut compared = 0;
    for stem in ["mtwalkforward", "h2hattacklefta"] {
        let Ok(expected) = fs::read(fixtures().join(format!("{stem}.b21clip"))) else { continue };
        let clip = family.clips.iter().find(|clip| clip.stem == stem).unwrap_or_else(|| panic!("{stem} not staged"));
        assert!(clip.bytes == expected, "{stem}.b21clip differs from the host fixture");
        compared += 1;
    }
    eprintln!("compared {compared} fixtures");
}

#[test]
fn troll_roles_and_look_at_come_from_its_behaviour_graph() {
    let Some(family) = troll() else { return };
    let role = |stem: &str| family.clips.iter().find(|clip| clip.stem == stem).map(|clip| clip.role.role);
    for (stem, expected) in [
        ("mtidle_standing", "idle"),
        ("mtwalkforward", "walk"),
        ("mtrunforward", "run"),
        ("mtwalkbackward", "backward"),
        ("mtturnleft90", "turn_left"),
        ("mtturnright90", "turn_right"),
        ("h2hattacklefta", "attack"),
        ("h2hattackforwardpowerrush", "power_attack"),
        ("h2hrecoilrightb", "recoil"),
        ("staggerbacka", "stagger"),
        ("getupfaceup", "getup"),
    ] {
        assert_eq!(role(stem), Some(expected), "{stem}");
    }
    assert_eq!(role("mtturnleft180"), None);
    assert!(family.clips.iter().all(|clip| clip.role.set == "default" && clip.role.variant == "normal"));
    let look = family.look_at.expect("troll BSLookAtModifier");
    assert_eq!((look.limit, look.threshold), (60.0, 45.0));
    let bones = look.bones.iter().map(|bone| bone.bone.as_str()).collect::<Vec<_>>();
    assert_eq!(bones, ["NPC Spine1 [Spn1]", "NPC Spine2 [Spn2]", "NPC Neck [Neck]", "NPC Head [Head]"]);
    assert_eq!(look.bones[0].forward, [0.0, 0.997943, -0.064110]);
    assert_eq!((look.bones[0].limit, look.bones[0].on_gain, look.bones[0].off_gain), (180.0, 0.01, 0.05));
    assert_eq!(family.head_bone.as_deref(), Some("NPC Head [Head]"));
}

/// quadrupedbehavior.hkx holds one look-at chain per species, each switched on by a character property (IsBear, IsMammoth, ...).
/// The first is the bear's; on the mammoth skeleton its indices are the hind legs.
#[test]
fn quadrupeds_take_their_own_look_at_from_the_shared_quadruped_behaviour() {
    for (project, character, bound, chain) in [
        ("mammoth", "characters/mammothcharacter.hkx", "anims_mammothproject.txt", &["Mammoth Spine 4", "Mammoth Neck", "Mammoth Head"][..]),
        ("bear", "characters/bearcharacter.hkx", "anims_bearproject.txt", &["NPC Ribcage", "NPC Neck1", "NPC Neck2", "NPC Head"]),
        ("deer", "characters/deercharater.hkx", "anims_deerproject.txt", &["ElkRibcage", "ElkNeck1", "ElkNeck2", "ElkNeck3", "ElkNeck4", "ElkScullBase"]),
        ("goat", "characters/goatcharater.hkx", "anims_goatproject.txt", &["Goat_Spine3", "Goat_Neck1", "Goat_Neck2", "Goat_Neck3", "Goat_Neck4", "Goat_Head"]),
        ("skeever", "characters/skeevercharacter.hkx", "anims_skeeverproject.txt", &["SpineUpperSpine", "Neck", "Head"]),
        ("sabrecat", "characters/sabrecat.hkx", "anims_sabrecatproject.txt", &["Sabrecat_Spine[Spn3]", "Sabrecat_Neck[Nek0]", "Sabrecat_Neck[Nek1]", "Sabrecat_Neck[Nek2]", "Sabrecat_Head [Head]"]),
        ("horker", "characters/horker.hkx", "anims_horkerproject.txt", &["Horker_Ribcage", "Horker_Neck1", "Horker_Neck2", "Horker_Neck3", "Horker_Neck4", "Horker_Head"]),
        ("cow", "characters/h_cowcharater.hkx", "anims_highlandcowproject.txt", &["Ribcage", "Neck1", "Neck2", "Neck3", "Scull"]),
    ] {
        let Some(family) = stage(project, character, "character assets/skeleton.hkx", bound) else {
            eprintln!("skipped: no extracted Skyrim {project}");
            continue;
        };
        let look = family.look_at.unwrap_or_else(|| panic!("{project} BSLookAtModifier"));
        assert_eq!(look.bones.iter().map(|bone| bone.bone.as_str()).collect::<Vec<_>>(), chain, "{project}");
        assert_eq!(family.head_bone.as_deref(), chain.last().copied(), "{project}");
    }
}

#[test]
fn synthetic_clip_round_trips_and_rejects_truncation() {
    let clip = Clip {
        duration: 1.0,
        frame_count: 3,
        accumulation_root: "NPC Root [Root]".into(),
        tracks: vec![
            Track {
                bone: "NPC Root [Root]".into(),
                translation: Channel::Sampled(vec![[0.0, 0.0, 0.0], [0.0, 10.0, 0.0], [0.0, 20.0, 0.0]]),
                rotation: Channel::Constant([1.0, 0.0, 0.0, 0.0]),
                scale: Channel::Absent,
            },
            Track {
                bone: "NPC Head [Head]".into(),
                translation: Channel::Absent,
                rotation: Channel::Sampled(vec![[1.0, 0.0, 0.0, 0.0], [0.9238795, 0.0, 0.0, 0.3826834], [std::f32::consts::FRAC_1_SQRT_2, 0.0, 0.0, std::f32::consts::FRAC_1_SQRT_2]]),
                scale: Channel::Constant([1.5]),
            },
        ],
        events: vec![Event { time: 0.5, text: "Hit".into() }],
    };
    let stored = b21clip::read(&b21clip::write(&clip)).unwrap();
    assert_eq!(stored.tracks[0], clip.tracks[0]);
    assert_eq!(stored.events, clip.events);
    assert!(b21clip::read(b"B21X").is_err());
    let mut truncated = b21clip::write(&clip);
    truncated.pop();
    assert!(b21clip::read(&truncated).is_err());
}

#[test]
fn boundanims_blocks_parse_with_implicit_zero_start() {
    let text = "5\n2.33\n2\n0.3 -2.5 -0.1 0\n2.33 -48.2 -101.2 0\n2\n1.16 0 0 0.0004 1\n2.33 -0 -0 -0.98 -0.19\n\n6\n1\n1\n1 0 0 0\n1\n1 0 0 0 1\n";
    let bound = skyrim::parse_bound_anims(text).unwrap();
    assert_eq!(bound[&5].translations.len(), 3);
    assert_eq!(bound[&5].translations[0].time, 0.0);
    assert_eq!(bound[&5].rotations[0].value, [0.0, 0.0, 0.0, 1.0]);
    assert_eq!(bound[&6].translations.len(), 2);
}

/// quadrupedbehavior.hkx plays the right-side swipe, Attack2 and the right turns as mirrored left clips.
/// Unmirrored, AttackRight1 turned the mammoth 90 deg left, away from a target on its right.
#[test]
fn mammoth_mirrored_generators_become_right_side_clips() {
    let Some(family) = stage("mammoth", "characters/mammothcharacter.hkx", "character assets/skeleton.hkx", "anims_mammothproject.txt") else {
        eprintln!("skipped: no extracted Skyrim mammoth");
        return;
    };
    let clip = |stem: &str| family.clips.iter().find(|clip| clip.stem == stem).unwrap_or_else(|| panic!("{stem} not staged"));
    let yaw = |clip: &havok_native::animation::bridge::BridgeClip| {
        let root = clip.clip.tracks.iter().find(|track| track.bone == clip.clip.accumulation_root).unwrap();
        let Channel::Sampled(samples) = &root.rotation else { panic!("{} root does not turn", clip.stem) };
        let [w, _, _, z] = *samples.last().unwrap();
        2.0 * z.atan2(w)
    };
    let left = clip("attackleft1");
    let right = clip("attackleft1_mirrored");
    assert_eq!(left.attack_event.as_deref(), Some("attackStart_AttackLeft1"));
    assert_eq!((right.role.role, right.attack_event.as_deref()), ("attack", Some("attackStart_AttackRight1")));
    assert!((yaw(left) - 1.56).abs() < 0.05 && (yaw(right) + 1.56).abs() < 0.05, "left {} right {}", yaw(left), yaw(right));
    assert_eq!(clip("attack1_mirrored").attack_event.as_deref(), Some("attackStart_Attack2"));
    assert_eq!(clip("turnloopingl").role.role, "turn_left");
    assert_eq!(clip("turnloopingl_mirrored").role.role, "turn_right");
    assert!(yaw(clip("turnloopingl_mirrored")) < -1.5);
}
