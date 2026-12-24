use std::collections::BTreeMap;

use super::b21clip::{Channel, Clip, Event, Track};
use crate::animation::clip::{AnimationKeyframe, extract_clip};
use crate::animation::parsers::{SkeletonRecord, parse_skeleton_xml};
use crate::animation::pose::{quat_conjugate, quat_mul, quat_normalize, quat_rotate};
use crate::hkx::model::HkxFile;
use crate::hkx::tagxml::write_tagxml_string;

const CONSTANT_TOLERANCE: f32 = 1e-6;

/// decode_clip error for additive (overlay) clips, which the bridge does not play.
pub const ADDITIVE_CLIP: &str = "additive clips are not supported";

pub fn tagxml(bytes: &[u8]) -> Result<String, String> {
    let hkx = HkxFile::read(bytes).map_err(|e| e.to_string())?;
    write_tagxml_string(&hkx).map_err(|e| e.to_string())
}

pub fn skeleton(bytes: &[u8]) -> Result<SkeletonRecord, String> {
    parse_skeleton_xml(&tagxml(bytes)?).map_err(|e| e.to_string())
}

/// Contract marker mapping for Skyrim annotations; None drops the annotation.
pub fn translate_annotation(text: &str) -> Option<String> {
    let mapped = match text {
        "HitFrame" => "Hit".to_string(),
        "FootLeft" | "FootRight" | "FootFront" | "FootBack" => text.to_string(),
        "MLh_SpellFire_Event" => "CastFire:Left".to_string(),
        "MRh_SpellFire_Event" => "CastFire:Right".to_string(),
        "Voice_SpellFire_Event" => "CastFire:Voice".to_string(),
        _ => {
            if let Some(sound) = text.strip_prefix("SoundPlay.") {
                format!("Sound: {sound}")
            } else if let Some(shake) = text.strip_prefix("CameraShake.") {
                format!("CameraShake:{shake}")
            } else {
                return None;
            }
        }
    };
    Some(mapped)
}

fn sample_linear<const N: usize>(keys: &[AnimationKeyframe<[f32; N]>], time: f32) -> [f32; N] {
    let next = keys.partition_point(|key| key.time <= time);
    if next == 0 {
        return keys[0].value;
    }
    if next == keys.len() {
        return keys[keys.len() - 1].value;
    }
    let (left, right) = (&keys[next - 1], &keys[next]);
    let fraction = (time - left.time) / (right.time - left.time);
    std::array::from_fn(|i| left.value[i] + (right.value[i] - left.value[i]) * fraction)
}

pub fn normalize(q: [f32; 4]) -> [f32; 4] {
    let length = q.iter().map(|v| v * v).sum::<f32>().sqrt();
    q.map(|v| v / length)
}

pub fn slerp(left: [f32; 4], mut right: [f32; 4], fraction: f32) -> [f32; 4] {
    let mut dot: f32 = left.iter().zip(right).map(|(a, b)| a * b).sum();
    if dot < 0.0 {
        right = right.map(|v| -v);
        dot = -dot;
    }
    let (mut first, mut second) = (1.0 - fraction, fraction);
    if dot < 0.9995 {
        let angle = dot.clamp(-1.0, 1.0).acos();
        first = (first * angle).sin() / angle.sin();
        second = (second * angle).sin() / angle.sin();
    }
    normalize(std::array::from_fn(|i| first * left[i] + second * right[i]))
}

/// Havok x,y,z,w keys sampled at `time`, returned as w,x,y,z with w >= 0 continuity per sample.
fn sample_rotation(keys: &[AnimationKeyframe<[f32; 4]>], time: f32) -> [f32; 4] {
    let next = keys.partition_point(|key| key.time <= time);
    let xyzw = if next == 0 {
        keys[0].value
    } else if next == keys.len() {
        keys[keys.len() - 1].value
    } else {
        let (left, right) = (&keys[next - 1], &keys[next]);
        slerp(left.value, right.value, (time - left.time) / (right.time - left.time))
    };
    let [x, y, z, w] = normalize(xyzw);
    [w, x, y, z]
}

fn collapse<const N: usize>(samples: Vec<[f32; N]>) -> Channel<N> {
    let first = samples[0];
    if samples.iter().all(|s| s.iter().zip(first).all(|(a, b)| (a - b).abs() <= CONSTANT_TOLERANCE)) {
        Channel::Constant(first)
    } else {
        Channel::Sampled(samples)
    }
}

/// Keep consecutive quaternions in one hemisphere so per-sample lerp/slerp never takes the long way.
fn hemisphere_continuous(samples: &mut [[f32; 4]]) {
    for index in 1..samples.len() {
        let dot: f32 = samples[index - 1].iter().zip(samples[index]).map(|(a, b)| a * b).sum();
        if dot < 0.0 {
            samples[index] = samples[index].map(|v| -v);
        }
    }
}

pub struct Decoded {
    pub clip: Clip,
    pub dropped_annotations: Vec<String>,
}

/// Skyrim root motion from meshes/animationdata/boundanims: translation keys (x y z) and rotation keys
/// (Havok x y z w), both starting implicitly at zero / identity at time 0.
#[derive(Debug, Clone, Default)]
pub struct BoundMotion {
    pub translations: Vec<AnimationKeyframe<[f32; 3]>>,
    pub rotations: Vec<AnimationKeyframe<[f32; 4]>>,
}

/// Parses anims_<project>.txt: blocks of `index, duration, n, n×"t x y z", m, m×"t x y z w"`.
pub fn parse_bound_anims(text: &str) -> Result<BTreeMap<u32, BoundMotion>, String> {
    let mut tokens = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let mut next = || tokens.next().ok_or_else(|| "truncated boundanims".to_string());
    let numbers = |line: &str| line.split_whitespace().map(|v| v.parse::<f32>().map_err(|e| e.to_string())).collect::<Result<Vec<_>, _>>();
    let mut result = BTreeMap::new();
    while let Ok(index_line) = next() {
        let index = index_line.parse::<u32>().map_err(|e| format!("boundanims index {index_line:?}: {e}"))?;
        next()?;
        let mut motion = BoundMotion::default();
        let count = next()?.parse::<usize>().map_err(|e| e.to_string())?;
        for _ in 0..count {
            let v = numbers(next()?)?;
            motion.translations.push(AnimationKeyframe { time: v[0], value: [v[1], v[2], v[3]] });
        }
        let count = next()?.parse::<usize>().map_err(|e| e.to_string())?;
        for _ in 0..count {
            let v = numbers(next()?)?;
            motion.rotations.push(AnimationKeyframe { time: v[0], value: [v[1], v[2], v[3], v[4]] });
        }
        if motion.translations.first().is_none_or(|k| k.time > 0.0) {
            motion.translations.insert(0, AnimationKeyframe { time: 0.0, value: [0.0; 3] });
        }
        if motion.rotations.first().is_none_or(|k| k.time > 0.0) {
            motion.rotations.insert(0, AnimationKeyframe { time: 0.0, value: [0.0, 0.0, 0.0, 1.0] });
        }
        result.insert(index, motion);
    }
    Ok(result)
}

/// hkbCharacterStringData.animationNames in order; the list index is the boundanims block index.
pub fn character_animation_names(bytes: &[u8]) -> Result<Vec<String>, String> {
    let xml = tagxml(bytes)?;
    let doc = roxmltree::Document::parse(&xml).map_err(|e| e.to_string())?;
    let strings = doc
        .descendants()
        .find(|n| n.has_tag_name("hkobject") && n.attribute("class") == Some("hkbCharacterStringData"))
        .ok_or("character has no hkbCharacterStringData")?;
    // The reader presents the 2010 animationNames list as one asset bundle per name, in source order.
    for param in ["animationNames", "animationBundleFilenameData", "animationBundleNameData"] {
        let Some(list) = strings.children().find(|n| n.has_tag_name("hkparam") && n.attribute("name") == Some(param)) else {
            continue;
        };
        let names = list
            .descendants()
            .filter(|n| n.has_tag_name("hkparam") && n.attribute("name") == Some("bundleName"))
            .filter_map(|n| n.text().map(str::to_string))
            .collect::<Vec<_>>();
        if !names.is_empty() {
            return Ok(names);
        }
    }
    Err("character has no animation name list".into())
}

/// The clip's own hkaDefaultAnimatedReferenceFrame (flying clips carry vertical travel here, not in boundanims):
/// sample i = (x, y, z, heading radians about `up`) at duration * i / (n - 1).
pub fn reference_frame_motion(xml: &str, object_name: &str) -> Result<BoundMotion, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    let frame = doc
        .descendants()
        .find(|n| n.has_tag_name("hkobject") && n.attribute("name") == Some(object_name))
        .filter(|n| n.attribute("class") == Some("hkaDefaultAnimatedReferenceFrame"))
        .ok_or(format!("extracted motion {object_name} is not an hkaDefaultAnimatedReferenceFrame"))?;
    let param = |name: &str| {
        frame.children().find(|n| n.has_tag_name("hkparam") && n.attribute("name") == Some(name)).and_then(|n| n.text()).unwrap_or_default()
    };
    let vectors = |text: &str| -> Result<Vec<[f32; 4]>, String> {
        text.split('(')
            .skip(1)
            .filter_map(|group| group.split_once(')').map(|(values, _)| values))
            .map(|values| {
                let v = values.split_whitespace().map(|v| v.parse::<f32>().map_err(|e| e.to_string())).collect::<Result<Vec<_>, _>>()?;
                v.try_into().map_err(|v: Vec<f32>| format!("reference frame vector has {} values", v.len()))
            })
            .collect()
    };
    let up = vectors(param("up"))?.first().copied().unwrap_or([0.0, 0.0, 1.0, 0.0]);
    let duration = param("duration").trim().parse::<f32>().map_err(|e| format!("reference frame duration: {e}"))?;
    let samples = vectors(param("referenceFrameSamples"))?;
    let mut motion = BoundMotion::default();
    let last = samples.len().saturating_sub(1).max(1) as f32;
    for (index, [x, y, z, heading]) in samples.into_iter().enumerate() {
        let time = duration * index as f32 / last;
        let (sin, cos) = (heading * 0.5).sin_cos();
        motion.translations.push(AnimationKeyframe { time, value: [x, y, z] });
        motion.rotations.push(AnimationKeyframe { time, value: [up[0] * sin, up[1] * sin, up[2] * sin, cos] });
    }
    if motion.translations.is_empty() {
        return Err("reference frame has no samples".into());
    }
    Ok(motion)
}

pub fn decode_clip(bytes: &[u8], skeleton: &SkeletonRecord, motion: Option<&BoundMotion>) -> Result<Decoded, String> {
    let xml = tagxml(bytes)?;
    let source = extract_clip(&xml, None).map_err(|e| e.to_string())?;
    if source.original_skeleton_name.as_deref() != Some(skeleton.name.as_str()) {
        return Err(format!("clip binds skeleton {:?}, not {:?}", source.original_skeleton_name, skeleton.name));
    }
    if source.is_additive {
        return Err(ADDITIVE_CLIP.into());
    }
    let fps = if source.native_fps > 0.0 { source.native_fps } else { 30.0 };
    let frame_count = ((source.duration * fps).round() as u32 + 1).max(2);
    let times = (0..frame_count)
        .map(|i| source.duration * i as f32 / (frame_count - 1) as f32)
        .collect::<Vec<_>>();
    let root = skeleton.bone_names.first().ok_or("skeleton has no bones")?.clone();

    let mut tracks = Vec::with_capacity(source.channels.len() + 1);
    for (index, channel) in source.channels.iter().enumerate() {
        let bone_index = source.track_to_bone_indices.get(index).map_or(index, |&b| b as usize);
        let bone = skeleton.bone_names.get(bone_index).ok_or(format!("track {index} has no skeleton bone"))?.clone();
        if bone == root {
            continue; // the accumulation-root track carries the extracted motion instead
        }
        let translation = if channel.translations.is_empty() {
            Channel::Absent
        } else {
            collapse(times.iter().map(|&t| sample_linear(&channel.translations, t)).collect())
        };
        let rotation = if channel.rotations.is_empty() {
            Channel::Absent
        } else {
            let mut samples = times.iter().map(|&t| sample_rotation(&channel.rotations, t)).collect::<Vec<_>>();
            hemisphere_continuous(&mut samples);
            collapse(samples)
        };
        // shortcut: uniform scale only (x component); Skyrim creature clips carry unit scale.
        let scale = if channel.scales.is_empty() {
            Channel::Absent
        } else {
            collapse(times.iter().map(|&t| [sample_linear(&channel.scales, t)[0]]).collect())
        };
        tracks.push(Track { bone, translation, rotation, scale });
    }

    let embedded = if motion.is_none() && !source.extracted_motion_ref.is_empty() {
        Some(reference_frame_motion(&xml, &source.extracted_motion_ref)?)
    } else {
        None
    };
    if let Some(motion) = motion.or(embedded.as_ref()) {
        let translation = collapse(times.iter().map(|&t| sample_linear(&motion.translations, t)).collect());
        let mut rotations = times.iter().map(|&t| sample_rotation(&motion.rotations, t)).collect::<Vec<_>>();
        hemisphere_continuous(&mut rotations);
        let rotation = collapse(rotations);
        tracks.insert(0, Track { bone: root.clone(), translation, rotation, scale: Channel::Absent });
    }

    let mut events = Vec::new();
    let mut dropped_annotations = Vec::new();
    for event in &source.events {
        match translate_annotation(&event.text) {
            Some(text) => events.push(Event { time: event.time, text }),
            None => dropped_annotations.push(event.text.clone()),
        }
    }
    events.sort_by(|a, b| a.time.total_cmp(&b.time));
    Ok(Decoded {
        clip: Clip { duration: source.duration, frame_count, accumulation_root: root, tracks, events },
        dropped_annotations,
    })
}

/// A character's hkbMirroredSkeletonInfo: the mirror plane's normal and each animation bone's mirror partner.
#[derive(Debug, Clone, PartialEq)]
pub struct Mirror {
    pub normal: [f32; 3],
    pub bone_pairs: Vec<usize>,
}

/// Translation and rotation (Havok x, y, z, w).
type Pose = ([f32; 3], [f32; 4]);

fn to_xyzw([w, x, y, z]: [f32; 4]) -> [f32; 4] {
    [x, y, z, w]
}

fn to_wxyz([x, y, z, w]: [f32; 4]) -> [f32; 4] {
    [w, x, y, z]
}

fn sample<const N: usize>(channel: &Channel<N>, frame: usize) -> Option<[f32; N]> {
    match channel {
        Channel::Absent => None,
        Channel::Constant(value) => Some(*value),
        Channel::Sampled(values) => values.get(frame).or(values.last()).copied(),
    }
}

/// Model-space poses; the caller checked that parents come before their children.
fn model_space(locals: &[Pose], parents: &[i32]) -> Vec<Pose> {
    let mut world: Vec<Pose> = Vec::with_capacity(locals.len());
    for (bone, &(t, q)) in locals.iter().enumerate() {
        world.push(match usize::try_from(parents[bone]) {
            Ok(parent) => {
                let (pt, pq) = world[parent];
                let offset = quat_rotate(&pq, &t);
                ([pt[0] + offset[0], pt[1] + offset[1], pt[2] + offset[2]], quat_mul(&pq, &q))
            }
            Err(_) => (t, q),
        });
    }
    world
}

/// The clip a graph plays with hkbClipGenerator FLAG_MIRROR (hkaMirroredSkeleton): every bone takes its partner's
/// model-space pose reflected through the mirror plane, times a fixed correction that maps the mirrored reference pose
/// onto the reference pose (the bone frames of a left/right pair need not be mirror images). A bone keeps a channel when
/// it or its partner animates one, and the root's travel and heading mirror with the body.
/// shortcut: event texts are kept (left/right foot or hand cues are not swapped) and scale channels are the partner's.
pub fn mirror_clip(clip: &Clip, skeleton: &SkeletonRecord, mirror: &Mirror) -> Result<Clip, String> {
    let count = skeleton.bone_names.len();
    let pairs = &mirror.bone_pairs;
    if pairs.len() != count || pairs.iter().any(|&pair| pair >= count) || skeleton.reference_pose.len() != count || skeleton.parent_indices.len() != count {
        return Err("mirror bone pairs do not match the skeleton".into());
    }
    if skeleton.parent_indices.iter().enumerate().any(|(bone, &parent)| parent >= bone as i32) {
        return Err("skeleton lists a bone before its parent".into());
    }
    let length = mirror.normal.iter().map(|v| v * v).sum::<f32>().sqrt();
    if length < 1e-6 {
        return Err("mirror axis is zero".into());
    }
    let n = mirror.normal.map(|v| v / length);
    let reflect = |v: [f32; 3]| {
        let d = 2.0 * (v[0] * n[0] + v[1] * n[1] + v[2] * n[2]);
        [v[0] - d * n[0], v[1] - d * n[1], v[2] - d * n[2]]
    };
    // S R S for a rotation R and the reflection S: the axis reflects and the angle changes sign.
    let reflect_rotation = |q: [f32; 4]| {
        let v = reflect([q[0], q[1], q[2]]);
        [-v[0], -v[1], -v[2], q[3]]
    };
    let reference: Vec<Pose> = skeleton.reference_pose.iter().map(|pose| (pose.t, pose.q)).collect();
    let reference_model = model_space(&reference, &skeleton.parent_indices);
    let correction: Vec<[f32; 4]> = (0..count).map(|bone| quat_mul(&quat_conjugate(&reflect_rotation(reference_model[pairs[bone]].1)), &reference_model[bone].1)).collect();
    let tracks: Vec<Option<&Track>> = skeleton.bone_names.iter().map(|name| clip.tracks.iter().find(|track| &track.bone == name)).collect();

    let frames = clip.frame_count.max(1) as usize;
    let mut translations = vec![Vec::with_capacity(frames); count];
    let mut rotations = vec![Vec::with_capacity(frames); count];
    for frame in 0..frames {
        let locals: Vec<Pose> = (0..count)
            .map(|bone| {
                let track = tracks[bone];
                let t = track.and_then(|track| sample(&track.translation, frame)).unwrap_or(reference[bone].0);
                let q = track.and_then(|track| sample(&track.rotation, frame)).map(to_xyzw).unwrap_or(reference[bone].1);
                (t, q)
            })
            .collect();
        let world = model_space(&locals, &skeleton.parent_indices);
        let mirrored: Vec<Pose> = (0..count)
            .map(|bone| {
                let (t, q) = world[pairs[bone]];
                (reflect(t), quat_mul(&reflect_rotation(q), &correction[bone]))
            })
            .collect();
        for bone in 0..count {
            let (t, q) = mirrored[bone];
            let (t, q) = match usize::try_from(skeleton.parent_indices[bone]) {
                Ok(parent) => {
                    let (pt, pq) = mirrored[parent];
                    let inverse = quat_conjugate(&pq);
                    (quat_rotate(&inverse, &[t[0] - pt[0], t[1] - pt[1], t[2] - pt[2]]), quat_mul(&inverse, &q))
                }
                Err(_) => (t, q),
            };
            translations[bone].push(t);
            rotations[bone].push(to_wxyz(quat_normalize(&q)));
        }
    }

    let mut mirrored_tracks = Vec::new();
    for bone in 0..count {
        let (own, partner) = (tracks[bone], tracks[pairs[bone]]);
        if own.is_none() && partner.is_none() {
            continue;
        }
        let animates = |has: fn(&Track) -> bool| own.is_some_and(has) || partner.is_some_and(has);
        let translation = if animates(|track| track.translation != Channel::Absent) { collapse(std::mem::take(&mut translations[bone])) } else { Channel::Absent };
        let rotation = if animates(|track| track.rotation != Channel::Absent) {
            let mut samples = std::mem::take(&mut rotations[bone]);
            hemisphere_continuous(&mut samples);
            collapse(samples)
        } else {
            Channel::Absent
        };
        let scale = partner.map_or(Channel::Absent, |track| track.scale.clone());
        mirrored_tracks.push(Track { bone: skeleton.bone_names[bone].clone(), translation, rotation, scale });
    }
    Ok(Clip { tracks: mirrored_tracks, ..clip.clone() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animation::parsers::BonePose;

    #[test]
    fn mirrored_clip_swaps_sides_reverses_turns_and_is_its_own_inverse() {
        // root, L arm (frame rolled 180 deg about y: the pair's frames are not mirror images), R arm.
        let pose = |t: [f32; 3], q: [f32; 4]| BonePose { t, q, s: [1.0; 3] };
        let skeleton = SkeletonRecord {
            name: "test".into(),
            bone_count: 3,
            bone_names: vec!["Root".into(), "L".into(), "R".into()],
            parent_indices: vec![-1, 0, 0],
            reference_pose: vec![pose([0.0; 3], [0.0, 0.0, 0.0, 1.0]), pose([-10.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0]), pose([10.0, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0])],
            lock_translation: vec![false; 3],
            float_count: 0,
            float_slots: Vec::new(),
            reference_floats: Vec::new(),
            partition_names: Vec::new(),
        };
        let mirror = Mirror { normal: [1.0, 0.0, 0.0], bone_pairs: vec![0, 2, 1] };
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let clip = Clip {
            duration: 1.0,
            frame_count: 2,
            accumulation_root: "Root".into(),
            tracks: vec![
                Track { bone: "Root".into(), translation: Channel::Sampled(vec![[0.0; 3], [-20.0, 50.0, 0.0]]), rotation: Channel::Sampled(vec![[1.0, 0.0, 0.0, 0.0], [h, 0.0, 0.0, h]]), scale: Channel::Absent },
                Track { bone: "R".into(), translation: Channel::Absent, rotation: Channel::Sampled(vec![[1.0, 0.0, 0.0, 0.0], [h, 0.0, 0.0, h]]), scale: Channel::Absent },
            ],
            events: vec![Event { time: 0.5, text: "HitFrame".into() }],
        };
        let mirrored = mirror_clip(&clip, &skeleton, &mirror).unwrap();
        let last = |clip: &Clip, bone: &str| -> ([f32; 3], [f32; 4]) {
            let track = clip.tracks.iter().find(|track| track.bone == bone).unwrap();
            let t = sample(&track.translation, 1).unwrap_or([0.0; 3]);
            let q = sample(&track.rotation, 1).unwrap();
            (t, if q[0] < 0.0 { q.map(|v| -v) } else { q })
        };
        let close = |a: &[f32], b: &[f32]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4);
        let (t, q) = last(&mirrored, "Root");
        assert!(close(&t, &[20.0, 50.0, 0.0]) && close(&q, &[h, 0.0, 0.0, -h]), "root {t:?} {q:?}");
        // the left arm now carries the swing, mirrored: same world motion reflected, expressed in its own frame
        assert_eq!(mirrored.tracks.iter().map(|track| track.bone.as_str()).collect::<Vec<_>>(), ["Root", "L", "R"]);
        assert!(matches!(mirrored.tracks[2].rotation, Channel::Constant(q) if close(&q, &[1.0, 0.0, 0.0, 0.0])), "{:?}", mirrored.tracks[2].rotation);
        let (_, left) = last(&mirrored, "L");
        // world: reflected right-arm swing (-90 deg about z) on the left arm's reference frame (180 deg about y)
        let expected = to_wxyz(quat_mul(&[0.0, 0.0, -h, h], &[0.0, 1.0, 0.0, 0.0]));
        let expected = if expected[0] < 0.0 { expected.map(|v| -v) } else { expected };
        assert!(close(&left, &expected), "left {left:?} vs {expected:?}");
        assert_eq!(mirrored.events, clip.events);
        let twice = mirror_clip(&mirrored, &skeleton, &mirror).unwrap();
        for bone in ["Root", "R"] {
            let (a, b) = (last(&twice, bone), last(&clip, bone));
            assert!(close(&a.0, &b.0) && close(&a.1, &b.1), "{bone}: {a:?} vs {b:?}");
        }
        assert!(matches!(twice.tracks[1].rotation, Channel::Constant(q) if close(&q, &[0.0, 0.0, 1.0, 0.0]) || close(&q, &[0.0, 0.0, -1.0, 0.0])));
    }

    #[test]
    fn reference_frame_motion_reads_translation_and_heading() {
        let xml = r##"<hkpackfile><hksection><hkobject name="#0005" class="hkaDefaultAnimatedReferenceFrame"><hkparam name="up">(0 0 1 0)</hkparam><hkparam name="forward">(0 1 0 0)</hkparam><hkparam name="duration">2</hkparam><hkparam name="referenceFrameSamples" numelements="3">(0 0 0 0)(0 10 5 0)(0 20 40 3.1415927)</hkparam></hkobject></hksection></hkpackfile>"##;
        let motion = super::reference_frame_motion(xml, "#0005").unwrap();
        assert_eq!(motion.translations.len(), 3);
        assert_eq!(motion.translations[2].time, 2.0);
        assert_eq!(motion.translations[2].value, [0.0, 20.0, 40.0]);
        let [x, y, z, w] = motion.rotations[2].value;
        assert!(x == 0.0 && y == 0.0 && (z - 1.0).abs() < 1e-6 && w.abs() < 1e-6);
        assert!(super::reference_frame_motion(xml, "#0001").is_err());
    }
}
