//! Starfield object animation (`.rig` + `.af` clips) -> FO4 `NiControllerManager` sequences. The inverse of
//! `conversion::starfield_doors`: `.af` keys are deltas on the rig reference pose (rotation = ref * key, translation =
//! ref + key, metres), 30 fps, `frame_count` counts both ends. The clips are the `<tag>.af` + `.afx` pairs in the folder
//! the record's `BGSAnimationGraph_Component` names (`CNAM`), on its rig (`BNAM`). Each `.afx` tag names its sequence
//! (doors get FO4's `Open` / `Close`); an `Idle` clip loops as `SpecialIdle`, which FO4 auto-plays on statics.

use std::path::{Path, PathBuf};

use havok_native::starfield_anim::af::{AfClip, AfTarget, decode_af};
use havok_native::starfield_anim::afx::parse_afx_str;
use havok_native::starfield_anim::rig::parse_rig_bytes;
use indexmap::IndexMap;

use crate::bone_edit::quat_util::{mat_to_quat, quat_multiply, quat_normalize};
use crate::model::{NifFile, NifValue};
use crate::operations::nif_file_ext::Transform;

const FPS: f64 = 30.0;
const UNITS_PER_METRE: f32 = 69.99125;
const CYCLE_LOOP: u64 = 0;
const CYCLE_CLAMP: u64 = 2;
const LOOP_SEQUENCE: &str = "SpecialIdle";
const STILL: f32 = 1e-4;
const ANIMATED_NODE_FLAG: u64 = 0x80;

/// A record's animation graph component paths, relative to `Data\Meshes`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SfAnimationSource {
    pub rig: String,
    pub animations: String,
    /// Its graph opens and closes the model.
    pub open_close: bool,
}

pub(crate) struct Clip {
    pub name: String,
    pub looping: bool,
    pub af: AfClip,
}

pub(crate) struct Moving {
    pub track: AfTarget,
    pub rest_rotation: [f64; 4],
    /// Metres.
    pub rest_translation: [f32; 3],
    pub node: usize,
}

pub(crate) struct SfAnimation {
    pub clips: Vec<Clip>,
    pub moving: Vec<Moving>,
}

fn meshes_root(nif: &Path) -> Option<&Path> {
    nif.ancestors().find(|dir| dir.file_name().is_some_and(|name| name.eq_ignore_ascii_case("meshes")))
}

fn under(root: &Path, rel: &str) -> PathBuf {
    rel.split(['\\', '/']).filter(|part| !part.is_empty()).fold(root.to_path_buf(), |path, part| path.join(part))
}

/// An open-close graph also accepts `StateA_Play` and `StateB_Play` as its opening and closing clips.
fn sequence_name(tag: &str, open_close: bool) -> (String, bool) {
    match tag.to_ascii_lowercase().as_str() {
        "idle" => (LOOP_SEQUENCE.to_string(), true),
        "statea_play" if open_close => ("Open".to_string(), false),
        "stateb_play" if open_close => ("Close".to_string(), false),
        _ => (tag.to_string(), false),
    }
}

/// In a stage graph the event `X` plays `XTransition` and stays on its end, the pose of clip `X`; `XNoTransition` jumps to
/// that pose. Scripts name the events, so the sequences do too.
fn name_stages_by_event(clips: &mut [Clip]) {
    let names: Vec<String> = clips.iter().map(|clip| clip.name.to_ascii_lowercase()).collect();
    for (clip, name) in clips.iter_mut().zip(&names) {
        if let Some(stage) = name.strip_suffix("transition").filter(|stage| names.iter().any(|n| n == stage)) {
            clip.name.truncate(stage.len());
        } else if names.contains(&format!("{name}transition")) {
            clip.name.push_str("NoTransition");
        }
    }
}

/// The clips and the nodes they move, or `None` when no moving track names a node of `nif`. A rig bone binds to the node
/// of its name, on the rig reference pose. Generic clips shared across models key a name-hash target instead, which binds
/// to the node named after the clip's folder on that node's own pose.
// shortcut: the `.af` name hash function is unknown, so only folder-named generic clips bind;
// decode the hash (redb, Starfield `.af` loader) to bind any name-hash track.
pub(crate) fn load(nif_path: &Path, nif: &NifFile, root: usize, source: &SfAnimationSource) -> Result<Option<SfAnimation>, String> {
    let meshes = meshes_root(nif_path).ok_or_else(|| format!("sf animation: {} is not under a meshes folder", nif_path.display()))?;
    let rig_path = under(meshes, &source.rig);
    let rig = source_vfs::read(&rig_path).map_err(|e| format!("sf animation: {}: {e}", rig_path.display()))?;
    let rig = parse_rig_bytes(&rig).map_err(|e| format!("sf animation: {}: {e}", rig_path.display()))?;
    let folder = under(meshes, &source.animations);
    let mut afx_paths: Vec<PathBuf> = source_vfs::read_dir(&folder)
        .map_err(|e| format!("sf animation: {}: {e}", folder.display()))?
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("afx")))
        .collect();
    afx_paths.sort();
    let mut clips: Vec<Clip> = Vec::new();
    for afx_path in afx_paths {
        let text = source_vfs::read_to_string(&afx_path).map_err(|e| format!("sf animation: {}: {e}", afx_path.display()))?;
        let afx = parse_afx_str(&text).map_err(|e| format!("sf animation: {}: {e}", afx_path.display()))?;
        let (name, looping) = sequence_name(&afx.tag, source.open_close);
        if name.is_empty() || clips.iter().any(|clip| clip.name.eq_ignore_ascii_case(&name)) {
            continue;
        }
        let af_path = afx_path.with_extension("af");
        let bytes = source_vfs::read(&af_path).map_err(|e| format!("sf animation: {}: {e}", af_path.display()))?;
        let af = decode_af(&bytes, &rig).map_err(|e| format!("sf animation: {}: {e}", af_path.display()))?;
        clips.push(Clip { name, looping, af });
    }
    name_stages_by_event(&mut clips);

    let mut targets: Vec<AfTarget> = Vec::new();
    for track in clips.iter().flat_map(|clip| &clip.af.tracks) {
        let moves = track.rotations.iter().any(|key| (key.value[3].abs() - 1.0).abs() > STILL)
            || track.translations.iter().any(|key| key.value.iter().any(|c| c.abs() > STILL));
        if moves && !targets.contains(&track.target) {
            targets.push(track.target);
        }
    }
    let node_named = |name: &str| {
        nif.blocks.iter().position(|block| {
            block.type_name == "NiNode" && matches!(block.get_field("Name"), Some(NifValue::String(n)) if n.eq_ignore_ascii_case(name))
        })
    };
    let folder_node = folder.parent().and_then(|dir| dir.file_name()).and_then(|name| node_named(&name.to_string_lossy()));
    let mut moving = Vec::new();
    for track in targets {
        let bound = match track {
            AfTarget::Bone(bone) => rig.bone_names.get(usize::from(bone)).and_then(|name| node_named(name)).map(|node| {
                let rest = &rig.reference_pose[usize::from(bone)];
                (node, rest.rotation_xyzw.map(f64::from), rest.translation)
            }),
            AfTarget::NameHash(_) => folder_node.map(|node| {
                let local = Transform::from_block(&nif.blocks[node]);
                (node, quat_normalize(mat_to_quat(&local.rotation)), local.translation.map(|c| c as f32))
            }),
        };
        if let Some((node, rest_rotation, rest_translation)) = bound.filter(|(node, ..)| *node != root) {
            if !moving.iter().any(|m: &Moving| m.node == node) {
                moving.push(Moving { track, rest_rotation, rest_translation, node });
            }
        }
    }
    Ok((!moving.is_empty()).then_some(SfAnimation { clips, moving }))
}

fn quat_value(q: [f64; 4]) -> NifValue {
    NifValue::Struct(IndexMap::from([("w", q[3]), ("x", q[0]), ("y", q[1]), ("z", q[2])].map(|(k, v)| (k.to_string(), NifValue::Float(v)))))
}

fn vec_value(v: [f32; 3]) -> NifValue {
    NifValue::Struct(IndexMap::from([("x", v[0]), ("y", v[1]), ("z", v[2])].map(|(k, v)| (k.to_string(), NifValue::Float(f64::from(v))))))
}

fn key(frame: u16, value: NifValue) -> NifValue {
    NifValue::Struct(IndexMap::from([("Time".to_string(), NifValue::Float(f64::from(frame) / FPS)), ("Value".to_string(), value)]))
}

fn set(nif: &mut NifFile, id: usize, fields: Vec<(&str, NifValue)>) {
    for (name, value) in fields {
        nif.blocks[id].set_field(name, value);
    }
}

fn refs(ids: impl IntoIterator<Item = usize>) -> NifValue {
    NifValue::Array(ids.into_iter().map(|id| NifValue::Ref(id as i32)).collect())
}

/// Absolute local rotation (xyzw) and translation (FO4 units) keys of `target` in `clip`; a
/// channel the clip doesn't key holds the rest pose.
fn bone_keys(target: &Moving, clip: &AfClip) -> (Vec<(u16, [f64; 4])>, Vec<(u16, [f32; 3])>) {
    let rest_q = target.rest_rotation;
    let rest_t = target.rest_translation;
    let track = clip.tracks.iter().find(|track| track.target == target.track);
    let mut rotations: Vec<(u16, [f64; 4])> = track
        .map(|track| track.rotations.iter().map(|k| (k.frame, quat_normalize(quat_multiply(rest_q, k.value.map(f64::from))))).collect())
        .unwrap_or_default();
    if rotations.is_empty() {
        rotations.push((0, rest_q));
    }
    // Neighbouring keys on the same hemisphere so the engine never takes the long way round.
    for i in 1..rotations.len() {
        let (prev, cur) = (rotations[i - 1].1, rotations[i].1);
        if (0..4).map(|c| prev[c] * cur[c]).sum::<f64>() < 0.0 {
            rotations[i].1 = cur.map(|c| -c);
        }
    }
    let mut translations: Vec<(u16, [f32; 3])> = track
        .map(|track| track.translations.iter().map(|k| (k.frame, std::array::from_fn(|c| (rest_t[c] + k.value[c]) * UNITS_PER_METRE))).collect())
        .unwrap_or_default();
    if translations.is_empty() {
        translations.push((0, rest_t.map(|c| c * UNITS_PER_METRE)));
    }
    (rotations, translations)
}

/// One `NiControllerManager` on `root` playing every clip on `targets` (`animation.moving`
/// index, output node).
pub(crate) fn write_controllers(nif: &mut NifFile, root: usize, animation: &SfAnimation, targets: &[(usize, usize)]) {
    let root_name = match nif.blocks[root].get_field("Name") {
        Some(NifValue::String(name)) => name.clone(),
        _ => String::new(),
    };
    let node_name = |nif: &NifFile, id: usize| match nif.blocks[id].get_field("Name") {
        Some(NifValue::String(name)) => name.clone(),
        _ => String::new(),
    };
    let manager = nif.add_block("NiControllerManager", None);
    let multi = nif.add_block("NiMultiTargetTransformController", None);
    let palette = nif.add_block("NiDefaultAVObjectPalette", None);
    let open_range = || [("Frequency", NifValue::Float(1.0)), ("Phase", NifValue::Float(0.0)), ("Start Time", NifValue::Float(f64::from(f32::MAX))), ("Stop Time", NifValue::Float(-f64::from(f32::MAX))), ("Target", NifValue::Ref(root as i32))];
    let previous = nif.blocks[root].get_field("Controller").cloned().unwrap_or(NifValue::Ref(-1));
    set(nif, multi, [vec![("Next Controller", previous), ("Flags", NifValue::UInt(108)), ("Num Extra Targets", NifValue::UInt(targets.len() as u64)), ("Extra Targets", refs(targets.iter().map(|t| t.1)))], open_range().to_vec()].concat());
    for &(_, node) in targets {
        // Vanilla animated nodes carry 142, statics 14.
        let flags = nif.blocks[node].get_field("Flags").map_or(14, NifValue::as_i64) as u64;
        nif.blocks[node].set_field("Flags", NifValue::UInt(flags | ANIMATED_NODE_FLAG));
    }
    let objects = targets
        .iter()
        .map(|&(_, node)| NifValue::Struct(IndexMap::from([("Name".to_string(), NifValue::String(node_name(nif, node))), ("AV Object".to_string(), NifValue::Ref(node as i32))])))
        .collect::<Vec<_>>();
    set(nif, palette, vec![("Scene", NifValue::Ref(root as i32)), ("Num Objs", NifValue::UInt(objects.len() as u64)), ("Objs", NifValue::Array(objects))]);

    let mut sequences = Vec::new();
    for clip in &animation.clips {
        let stop = f64::from(clip.af.frame_count.saturating_sub(1)) / FPS;
        let mut links = Vec::new();
        for &(index, node) in targets {
            let (rotations, translations) = bone_keys(&animation.moving[index], &clip.af);
            let data = nif.add_block("NiTransformData", None);
            set(nif, data, vec![
                ("Num Rotation Keys", NifValue::UInt(rotations.len() as u64)),
                ("Rotation Type", NifValue::UInt(1)),
                ("Quaternion Keys", NifValue::Array(rotations.iter().map(|(f, q)| key(*f, quat_value(*q))).collect())),
                ("Translations", NifValue::Struct(IndexMap::from([
                    ("Num Keys".to_string(), NifValue::UInt(translations.len() as u64)),
                    ("Interpolation".to_string(), NifValue::UInt(1)),
                    ("Keys".to_string(), NifValue::Array(translations.iter().map(|(f, t)| key(*f, vec_value(*t))).collect())),
                ]))),
                ("Scales", NifValue::Struct(IndexMap::from([("Num Keys".to_string(), NifValue::UInt(0)), ("Keys".to_string(), NifValue::Array(Vec::new()))]))),
            ]);
            let interpolator = nif.add_block("NiTransformInterpolator", None);
            let transform = IndexMap::from([("Translation".to_string(), vec_value(translations[0].1)), ("Rotation".to_string(), quat_value(rotations[0].1)), ("Scale".to_string(), NifValue::Float(1.0))]);
            set(nif, interpolator, vec![("Transform", NifValue::Struct(transform)), ("Data", NifValue::Ref(data as i32))]);
            links.push(NifValue::Struct(IndexMap::from([
                ("Interpolator".to_string(), NifValue::Ref(interpolator as i32)),
                ("Controller".to_string(), NifValue::Ref(multi as i32)),
                ("Priority".to_string(), NifValue::UInt(0)),
                ("Node Name".to_string(), NifValue::String(node_name(nif, node))),
                ("Controller Type".to_string(), NifValue::String("NiTransformController".to_string())),
            ])));
        }
        let text = nif.add_block("NiTextKeyExtraData", None);
        let text_keys = [(0.0, "start"), (stop, "end")].map(|(time, value)| NifValue::Struct(IndexMap::from([("Time".to_string(), NifValue::Float(time)), ("Value".to_string(), NifValue::String(value.to_string()))])));
        set(nif, text, vec![("Num Text Keys", NifValue::UInt(2)), ("Text Keys", NifValue::Array(text_keys.to_vec()))]);
        let sequence = nif.add_block("NiControllerSequence", None);
        set(nif, sequence, vec![
            ("Name", NifValue::String(clip.name.clone())),
            ("Num Controlled Blocks", NifValue::UInt(links.len() as u64)),
            ("Array Grow By", NifValue::UInt(1)),
            ("Controlled Blocks", NifValue::Array(links)),
            ("Weight", NifValue::Float(1.0)),
            ("Text Keys", NifValue::Ref(text as i32)),
            ("Cycle Type", NifValue::UInt(if clip.looping { CYCLE_LOOP } else { CYCLE_CLAMP })),
            ("Frequency", NifValue::Float(1.0)),
            ("Start Time", NifValue::Float(0.0)),
            ("Stop Time", NifValue::Float(stop)),
            ("Manager", NifValue::Ref(manager as i32)),
            ("Accum Root Name", NifValue::String(root_name.clone())),
        ]);
        sequences.push(sequence);
    }
    set(nif, manager, [vec![
        ("Next Controller", NifValue::Ref(multi as i32)),
        ("Flags", NifValue::UInt(76)),
        ("Cumulative", NifValue::UInt(0)),
        ("Num Controller Sequences", NifValue::UInt(sequences.len() as u64)),
        ("Controller Sequences", refs(sequences)),
        ("Object Palette", NifValue::Ref(palette as i32)),
    ], open_range().to_vec()].concat());
    nif.blocks[root].set_field("Controller", NifValue::Ref(manager as i32));
}

#[cfg(test)]
mod tests {
    use super::*;
    use havok_native::starfield_anim::af::{AfKey, AfTrack};

    fn clip(name: &str, looping: bool, rotations: Vec<AfKey<[f32; 4]>>, translations: Vec<AfKey<[f32; 3]>>) -> Clip {
        let track = |bone, rotations, translations| AfTrack { target: AfTarget::Bone(bone), rotations, translations, scalars: Vec::new(), priorities: Vec::new() };
        let af = AfClip {
            frame_count: 31,
            root_rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
            root_translation: [0.0; 3],
            header_extra: [0.0; 3],
            preamble: Vec::new(),
            tracks: vec![track(0, Vec::new(), Vec::new()), track(1, rotations, translations)],
        };
        Clip { name: name.into(), looping, af }
    }

    #[test]
    fn clips_become_controller_sequences_on_the_moving_node() {
        let half = std::f32::consts::FRAC_1_SQRT_2;
        let animation = SfAnimation {
            clips: vec![
                clip("Open", false, vec![AfKey { frame: 0, value: [0.0, 0.0, 0.0, 1.0] }, AfKey { frame: 30, value: [0.0, 0.0, half, half] }], Vec::new()),
                clip(LOOP_SEQUENCE, true, Vec::new(), vec![AfKey { frame: 0, value: [0.0; 3] }, AfKey { frame: 30, value: [0.0, 0.0, 2.0] }]),
            ],
            moving: vec![Moving { track: AfTarget::Bone(1), rest_rotation: [0.0, 0.0, 0.0, 1.0], rest_translation: [1.0, 0.0, 0.0], node: 1 }],
        };
        let mut nif = NifFile::new("fo4");
        let root = nif.add_block("NiNode", None);
        let slab = nif.add_block("NiNode", None);
        nif.header.footer_roots = vec![root as i32];
        nif.blocks[root].set_field("Name", NifValue::String("Door".into()));
        nif.blocks[slab].set_field("Name", NifValue::String("Slab".into()));
        nif.blocks[root].set_field("Num Children", NifValue::UInt(1));
        nif.blocks[root].set_field("Children", refs([slab]));
        write_controllers(&mut nif, root, &animation, &[(0, slab)]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("door.nif");
        nif.save(Some(path.clone())).unwrap();
        let back = NifFile::load(path).unwrap();
        let named = |name: &str| back.blocks.iter().find(|b| b.type_name == "NiControllerSequence" && matches!(b.get_field("Name"), Some(NifValue::String(n)) if n == name)).unwrap_or_else(|| panic!("{name}"));
        let float = |v: Option<&NifValue>| match v { Some(NifValue::Float(f)) => *f, other => panic!("{other:?}") };
        let uint = |v: Option<&NifValue>| v.map(NifValue::as_i64).unwrap();
        assert_eq!(uint(back.blocks[slab].get_field("Flags")) & 0x80, 0x80);
        let open = named("Open");
        assert_eq!(uint(open.get_field("Cycle Type")), 2);
        assert!((float(open.get_field("Stop Time")) - 1.0).abs() < 1e-6);
        let Some(NifValue::Array(links)) = open.get_field("Controlled Blocks") else { panic!() };
        let NifValue::Struct(link) = &links[0] else { panic!() };
        assert!(matches!(link.get("Node Name"), Some(NifValue::String(n)) if n == "Slab"));
        let Some(NifValue::Ref(interp)) = link.get("Interpolator") else { panic!() };
        let Some(NifValue::Ref(data)) = back.blocks[*interp as usize].get_field("Data") else { panic!() };
        let data = &back.blocks[*data as usize];
        let Some(NifValue::Array(rot)) = data.get_field("Quaternion Keys") else { panic!() };
        let NifValue::Struct(last) = &rot[1] else { panic!() };
        let Some(NifValue::Struct(q)) = last.get("Value") else { panic!() };
        assert!((float(q.get("z")) - f64::from(half)).abs() < 1e-5 && (float(last.get("Time")) - 1.0).abs() < 1e-6);
        let Some(NifValue::Struct(tr)) = data.get_field("Translations") else { panic!() };
        let Some(NifValue::Array(tk)) = tr.get("Keys") else { panic!() };
        let NifValue::Struct(t0) = &tk[0] else { panic!() };
        let Some(NifValue::Struct(v)) = t0.get("Value") else { panic!() };
        assert!((float(v.get("x")) - f64::from(UNITS_PER_METRE)).abs() < 1e-3, "rest translation in FO4 units");

        let idle = named(LOOP_SEQUENCE);
        assert_eq!(uint(idle.get_field("Cycle Type")), 0);
        let manager = back.blocks.iter().find(|b| b.type_name == "NiControllerManager").unwrap();
        assert!(matches!(manager.get_field("Controller Sequences"), Some(NifValue::Array(s)) if s.len() == 2));
        assert!(matches!(back.blocks[root].get_field("Controller"), Some(NifValue::Ref(id)) if back.blocks[*id as usize].type_name == "NiControllerManager"));
    }

    #[test]
    fn a_stage_event_plays_its_transition() {
        let mut clips = ["Stage1", "Stage2", "Stage2Transition", "Idle"].map(|name| clip(name, false, Vec::new(), Vec::new()));
        name_stages_by_event(&mut clips);
        assert_eq!(clips.map(|clip| clip.name), ["Stage1", "Stage2NoTransition", "Stage2", "Idle"]);
    }

    #[test]
    fn only_an_open_close_graph_names_its_state_clips_open_and_close() {
        assert_eq!(sequence_name("StateA_Play", true).0, "Open");
        assert_eq!(sequence_name("StateB_Play", true).0, "Close");
        assert_eq!(sequence_name("StateA_Play", false).0, "StateA_Play");
    }

}
