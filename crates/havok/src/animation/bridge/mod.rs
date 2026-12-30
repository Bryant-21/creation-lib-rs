//! AnimationBridge staging for Skyrim creatures: Havok 2010 clips sampled into `.b21clip`, root motion from
//! boundanims, annotations mapped to bridge markers, roles and the look-at chain from the behaviour graph.
//! Used by the BACUP Skyrim conversion and by `mods/B21_AnimationBridge/tools/b21clip_stage`.

pub mod b21clip;
pub mod graph;
pub mod roles;
pub mod skyrim;

use std::collections::{BTreeMap, BTreeSet};

use crate::hkx::model::HkxFile;

#[derive(Debug, Clone)]
pub struct BridgeClip {
    /// Lowercase animation file stem; the clip file is `<stem>.b21clip`.
    pub stem: String,
    pub role: roles::ClipRole,
    /// Catalog `attack_event`: the graph event that picks this clip among its role's candidates.
    pub attack_event: Option<String>,
    /// Every event whose transition enters a state around this clip (IDLE `AnimationEvent`s name them).
    pub graph_events: BTreeSet<String>,
    /// The IDLE events that start this special idle ([`roles::special_idle_events`]).
    pub idle_events: BTreeSet<String>,
    pub clip: b21clip::Clip,
    pub bytes: Vec<u8>,
    pub dropped_annotations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LookAtBone {
    pub bone: String,
    pub forward: [f32; 3],
    pub limit: f32,
    pub on_gain: f32,
    pub off_gain: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BridgeLookAt {
    pub limit: f32,
    pub threshold: f32,
    pub bones: Vec<LookAtBone>,
}

#[derive(Debug, Clone)]
pub struct BridgeFamily {
    pub clips: Vec<BridgeClip>,
    /// The [`FamilySource::scene_clips`] the character lists, by stem.
    pub scene_clips: BTreeMap<String, b21clip::Clip>,
    pub look_at: Option<BridgeLookAt>,
    pub head_bone: Option<String>,
}

pub struct FamilySource<'a> {
    pub skeleton_hkx: &'a [u8],
    pub character_hkx: &'a [u8],
    /// The character's behaviour graph and every behaviour it references.
    pub behavior_hkx: &'a [Vec<u8>],
    /// `meshes/animationdata/boundanims/anims_<project>.txt`, when the project has one.
    pub bound_anims: Option<&'a str>,
    /// Stems wanted without a bridge role: furniture poses the caller ties to their furniture.
    pub scene_clips: &'a [&'a str],
}

/// Every clip the behaviour graphs play that has a bridge role. `read_clip` gets the graph's
/// `animationName` (character-relative, e.g. `Animations\MTWalkForward.hkx`).
pub fn bridge_family(source: &FamilySource<'_>, read_clip: impl Fn(&str) -> Result<Vec<u8>, String>) -> Result<BridgeFamily, String> {
    let skeleton = skyrim::skeleton(source.skeleton_hkx)?;
    let names = skyrim::character_animation_names(source.character_hkx)?;
    let character = skyrim::tagxml(source.character_hkx)?;
    let properties = graph::character_properties(&character)?;
    let mirror = graph::character_mirror(&character)?;
    let bound = source.bound_anims.map(skyrim::parse_bound_anims).transpose()?.unwrap_or_default();
    let mut contexts = BTreeMap::<String, graph::ClipContext>::new();
    let mut animations = BTreeMap::<String, String>::new();
    let mut look_at = None;
    for bytes in source.behavior_hkx {
        let hkx = HkxFile::read(bytes).map_err(|e| e.to_string())?;
        let xml = crate::hkx::tagxml::write_tagxml_string(&hkx).map_err(|e| e.to_string())?;
        if look_at.is_none() {
            look_at = graph::look_at(&hkx, &xml, &properties)?;
        }
        for (stem, context) in graph::clip_contexts(&xml)? {
            let entry = contexts.entry(stem).or_default();
            entry.generators.extend(context.generators);
            entry.chains.extend(context.chains);
        }
        for (key, animation) in graph::clip_animations(&xml)? {
            animations.entry(key).or_insert(animation);
        }
    }

    let mut clips = Vec::new();
    let mut scene_clips = BTreeMap::new();
    for (key, animation) in &animations {
        let stem = key.strip_suffix(graph::MIRRORED).unwrap_or(key);
        // A mirrored generator plays its clip as the mirror image; the mirrored clip is a clip of its own.
        let mirrored = stem.len() != key.len();
        if mirrored && mirror.is_none() {
            continue;
        }
        // Skyrim loads only the clips the character lists; shared behaviours also play other characters' clips.
        let Some(index) = names.iter().position(|name| graph::file_stem(name) == stem) else { continue };
        let context = contexts.get(key);
        let scene = !mirrored && source.scene_clips.contains(&stem);
        if !scene && roles::clip_role(stem, context, None).is_none() {
            continue;
        }
        let motion = bound.get(&(index as u32));
        let bytes = read_clip(animation)?;
        let mut decoded = match skyrim::decode_clip(&bytes, &skeleton, motion) {
            Ok(decoded) => decoded,
            Err(error) if error == skyrim::ADDITIVE_CLIP => continue,
            Err(error) => return Err(format!("{animation}: {error}")),
        };
        if let Some(mirror) = mirror.as_ref().filter(|_| mirrored) {
            // A pair map that does not fit the skeleton loses only the mirrored clip, never the family.
            let Ok(clip) = skyrim::mirror_clip(&decoded.clip, &skeleton, mirror) else { continue };
            decoded.clip = clip;
        }
        if scene {
            scene_clips.insert(stem.to_string(), decoded.clip);
            continue;
        }
        let speed = root_speed(&decoded.clip);
        let Some(mut role) = roles::clip_role(stem, context, speed) else { continue };
        if mirrored {
            role.role = roles::mirrored(role.role);
        }
        let bytes = b21clip::write(&decoded.clip);
        let attack_event = roles::clip_event(stem, context, role.role);
        let graph_events = context.into_iter().flat_map(|context| context.chains.iter().flatten().flat_map(|level| level.events.iter().cloned())).collect();
        clips.push(BridgeClip { stem: key.clone(), role, attack_event, graph_events, idle_events: BTreeSet::new(), clip: decoded.clip, bytes, dropped_annotations: decoded.dropped_annotations });
    }
    let special = clips.iter().filter(|clip| clip.role.role == "special_idle").filter_map(|clip| Some((clip.stem.as_str(), contexts.get(&clip.stem)?)));
    let idle_events: BTreeMap<String, BTreeSet<String>> = roles::special_idle_events(special).into_iter().map(|(stem, events)| (stem.to_string(), events)).collect();
    for clip in clips.iter_mut().filter(|clip| clip.role.role == "special_idle") {
        clip.idle_events = idle_events.get(&clip.stem).cloned().unwrap_or_default();
    }
    complete_roles(&mut clips, &contexts);

    let look_at = look_at
        .map(|look| -> Result<BridgeLookAt, String> {
            let bones = look
                .bones
                .iter()
                .map(|bone| {
                    let name = usize::try_from(bone.index).ok().and_then(|i| skeleton.bone_names.get(i)).ok_or(format!("look-at bone {} is not in the skeleton", bone.index))?;
                    Ok(LookAtBone { bone: name.clone(), forward: bone.forward, limit: bone.limit, on_gain: bone.on_gain, off_gain: bone.off_gain })
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok(BridgeLookAt { limit: look.limit, threshold: look.threshold, bones })
        })
        .transpose()?;
    let head_bone = look_at
        .as_ref()
        .and_then(|look| look.bones.last().map(|bone| bone.bone.clone()))
        .or_else(|| skeleton.bone_names.iter().find(|name| name.to_ascii_lowercase().contains("head")).cloned());
    Ok(BridgeFamily { clips, scene_clips, look_at, head_bone })
}

/// The character's behaviour graph plus every behaviour it references, transitively. `read` gets project-relative
/// paths as the files spell them (`Behaviors\WolfBehavior.hkx`).
pub fn behavior_closure(character_hkx: &[u8], read: impl Fn(&str) -> Result<Vec<u8>, String>) -> Result<Vec<Vec<u8>>, String> {
    let xml = skyrim::tagxml(character_hkx)?;
    let doc = roxmltree::Document::parse(&xml).map_err(|e| e.to_string())?;
    let root = doc
        .descendants()
        .find(|n| n.attribute("name") == Some("behaviorFilename"))
        .and_then(|n| n.text())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .ok_or("character has no behaviorFilename")?;
    let mut pending = vec![root];
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    while let Some(path) = pending.pop() {
        if !seen.insert(path.to_ascii_lowercase()) {
            continue;
        }
        let bytes = read(&path)?;
        pending.extend(graph::behavior_references(&skyrim::tagxml(&bytes)?)?);
        result.push(bytes);
    }
    Ok(result)
}

/// An event shared by several clips of one role does not pick any of them, so it is dropped. A style with only one
/// gait plays it as both walk and run (the dragon's one ground gait), a hover with no idle idles in the hover, and a
/// style with no base idle idles in its combat idle (the dragon's ground stance). A family still without an idle
/// idles on the clip its graph's start states lead to (the bridge drops a race without one).
fn complete_roles(clips: &mut Vec<BridgeClip>, contexts: &BTreeMap<String, graph::ClipContext>) {
    let key = |clip: &BridgeClip| (clip.role.role, clip.role.set, clip.role.variant, clip.attack_event.clone());
    let shared: BTreeSet<_> = clips.iter().filter(|clip| clip.attack_event.is_some() && clips.iter().filter(|other| key(other) == key(clip)).count() > 1).map(key).collect();
    for clip in clips.iter_mut().filter(|clip| clip.role.role != "land" && shared.contains(&key(clip))) {
        clip.attack_event = None;
    }
    let has = |clips: &[BridgeClip], role: &str, set: &str, variant: &str| clips.iter().any(|c| c.role.role == role && c.role.set == set && c.role.variant == variant);
    let mut added = Vec::new();
    for (from, to) in [("run", "walk"), ("walk", "run"), ("hover", "idle")] {
        for clip in clips.iter().filter(|clip| clip.role.role == from && !has(clips, to, clip.role.set, clip.role.variant)) {
            let mut copy = clip.clone();
            copy.role.role = to;
            added.push(copy);
        }
    }
    clips.extend(added);
    let idle_less: Vec<usize> = (0..clips.len())
        .filter(|&i| clips[i].role.role == "special_idle" && clips[i].stem.contains("combatidle") && !has(clips, "idle", clips[i].role.set, clips[i].role.variant))
        .collect();
    for i in idle_less {
        clips[i].role.role = "idle";
    }
    if !clips.iter().any(|clip| clip.role.role == "idle") {
        let candidates = clips.iter().filter_map(|clip| Some((clip.stem.as_str(), contexts.get(&clip.stem)?)));
        if let Some(stem) = roles::default_idle(candidates).map(str::to_string) {
            let mut copy = clips.iter().find(|clip| clip.stem == stem).unwrap().clone();
            copy.role.role = "idle";
            copy.attack_event = None;
            clips.push(copy);
        }
    }
}

fn root_speed(clip: &b21clip::Clip) -> Option<f32> {
    let track = clip.tracks.first().filter(|track| track.bone == clip.accumulation_root)?;
    let b21clip::Channel::Sampled(values) = &track.translation else { return None };
    let (a, b) = (values.first()?, values.last()?);
    (clip.duration > 0.0).then(|| ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt() / clip.duration)
}
