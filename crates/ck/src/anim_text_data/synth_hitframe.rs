//! Give every attack clip a `HitFrame` trigger, because FO4 accepts no substitute.
//!
//! FO4 derives an attack's `attackTime` from exactly one event name. `CalculateAnimData`
//! (`0xF7CE20`) zeroes `attackTime`, calls `0x6FF0F0`, and writes the results back to `attackTime`
//! (`[rcx+0x24]`) and `attackDistance` (`[rcx+0x20]`). `0x6FF0F0` looks up the interned string
//! `"HitFrame"` (global at RVA `0x30E1A40`) and on a miss returns false without writing either
//! output, so a clip with no `HitFrame` yields `attackTime == 0` and `attackDistance == 0`.
//! Combat's first filter drops candidates with `attackTime <= 0`, so such a creature never swings.
//!
//! FO76 marks the hit three ways:
//! 1. `HitFrame` on the clip generator's trigger array (RadHog). Works in FO4.
//! 2. `HitFrame` in the animation's own annotation track (Snallygaster, Megasloth). Works in FO4.
//! 3. A damage window instead of an instant: `WeaponSweepAttackStart` / `WeaponSweepAttackStop`,
//!    or `AreaAttackStart` for area attacks, with no `HitFrame` anywhere. FO4 has no such path.
//!
//! Across every FO76 actor behavior, 36 attack clips open a damage window and none also fires
//! `HitFrame` (Sheepsquatch 14, JerseyDevil 9, Trogg 7, ScorchBeast 6); in-game they report
//! `time=0.000 dist=0`.
//!
//! This pass adds `HitFrame` where the FO76 damage window opens, copying a graph donor's flags or
//! using the absolute time of an animation annotation. It repairs the behavior graph rather than
//! the emitted bucket because the graph feeds both: `ClipGeneratorData` gives combat its
//! `attackTime`, and the graph must fire `HitFrame` during playback for the hit to land.
//!
//! Guards against a double or invented hit: a clip whose animation already carries a `HitFrame`
//! annotation (convention 2) is skipped, and a clip with no damage window gets nothing (there is
//! no defensible time to guess). Scoped to the AnimEventInfo clip targets: a non-combat clip that
//! sweeps is not an attack.
//!
//! # FixupReport mapping
//! `records_changed` = number of clip generators given a `HitFrame` trigger.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use havok_native::hkx::read_packfile;
use havok_native::hkx::types::HkxValue;
use havok_native::hkx::{HkxFile, HkxMember, HkxObject};
use rayon::prelude::*;

use super::behavior_index::{clip_leaf, core_project_dir, resolve_leaf};
use super::emit::{AnimTextDataInputs, SubgraphInput};
use super::event_resolver::{candidate_spellings, resolve_anim_events_from_objects};

const HIT_FRAME: &str = "HitFrame";

/// FO76's damage-window openers, in the order we prefer them. `WeaponSweepAttackStart` is the
/// melee sweep; `AreaAttackStart` covers area attacks like ScorchBeast's ground EMP, which has no
/// sweep at all.
const DONOR_EVENTS: [&str; 2] = ["WeaponSweepAttackStart", "AreaAttackStart"];

#[derive(Debug, PartialEq)]
struct Missing {
    clip: usize,
    trigger_array: usize,
    local_time: f32,
    relative_to_end_of_clip: HkxValue,
    acyclic: HkxValue,
    is_annotation: HkxValue,
}

#[derive(Clone, Copy, Default)]
struct AnnotationFacts {
    fires_hit_frame: bool,
    sweep: Option<Option<f32>>,
}

#[derive(Default)]
struct AnnotationCache {
    facts: HashMap<PathBuf, AnnotationFacts>,
    reads: usize,
    parses: usize,
    hits: usize,
    elapsed: Duration,
}

impl AnnotationCache {
    fn get(&mut self, path: &Path, need_sweep: bool) -> AnnotationFacts {
        if let Some(facts) = self.facts.get(path) {
            if !need_sweep || facts.sweep.is_some() || facts.fires_hit_frame {
                self.hits += 1;
                return *facts;
            }
        }
        let started = Instant::now();
        self.reads += 1;
        let facts = match source_vfs::read(path) {
            Ok(bytes) => {
                let fires_hit_frame = bytes_fire_hit_frame(&bytes);
                let sweep = if need_sweep && !fires_hit_frame {
                    self.parses += 1;
                    Some(annotation_sweep_time(&bytes))
                } else {
                    None
                };
                AnnotationFacts {
                    fires_hit_frame,
                    sweep,
                }
            }
            Err(_) => AnnotationFacts {
                fires_hit_frame: false,
                sweep: Some(None),
            },
        };
        self.elapsed += started.elapsed();
        self.facts.insert(path.to_owned(), facts);
        facts
    }
}

pub fn synthesize_missing_hit_frames(
    inputs: &AnimTextDataInputs,
    src_meshes_root: &Path,
) -> Result<u32, String> {
    let _memos = super::hkx_cache::GenerationMemos::begin();
    synthesize_with_current_behaviors(inputs, src_meshes_root)
}

pub(super) fn synthesize_with_current_behaviors(
    inputs: &AnimTextDataInputs,
    src_meshes_root: &Path,
) -> Result<u32, String> {
    if inputs.event_candidates.is_empty() {
        return Ok(0);
    }

    let mut added = 0u32;
    let started = Instant::now();
    let mut annotations = AnnotationCache::default();
    let event_candidates = candidate_spellings(&inputs.event_candidates);
    let mut seen_core: BTreeSet<String> = BTreeSet::new();
    let cores: Vec<(&SubgraphInput, PathBuf)> = inputs
        .subgraphs
        .iter()
        .filter(|subgraph| seen_core.insert(subgraph.core_behavior.to_ascii_lowercase()))
        .map(|subgraph| (subgraph, src_meshes_root.join(subgraph.core_behavior.replace('\\', "/"))))
        .filter(|(_, core_file)| source_vfs::is_file(&core_file))
        .collect();
    // A repair only appends the `HitFrame` event name to a graph (its own or a chain sibling's),
    // which no trigger references yet, so it cannot change another core's survey. Surveying in
    // parallel and repairing the flagged cores in input order is therefore exact.
    let flagged: Vec<bool> = cores
        .par_iter()
        .map_init(AnnotationCache::default, |cache, (subgraph, core_file)| {
            survey_core(core_file, subgraph, src_meshes_root, &event_candidates, cache).is_some()
        })
        .collect();
    let survey_seconds = started.elapsed().as_secs_f64();
    let mut repair = RepairTiming::default();
    let mut checked_siblings = HashSet::new();
    for ((subgraph, core_file), _) in cores.iter().zip(flagged).filter(|(_, flagged)| *flagged) {
        repair.cores += 1;
        let triggers = repair_one_core(
            core_file,
            subgraph,
            src_meshes_root,
            &event_candidates,
            &mut annotations,
            &mut repair,
        )?;
        if triggers > 0 {
            added += triggers;
            let started = Instant::now();
            register_in_chain(core_file, &mut checked_siblings)?;
            repair.chain += started.elapsed();
        }
    }
    if added > 0 {
        super::hkx_cache::clear_derived();
    }
    eprintln!(
        "[animtext_hitframe_timing] total={:.3}s survey={survey_seconds:.3}s cores={} repair[cores={} survey={:.3}s write={:.3}s chain={:.3}s annotations={:.3}s reads={} parses={} cache_hits={} paths={}] triggers={added}",
        started.elapsed().as_secs_f64(),
        cores.len(),
        repair.cores,
        repair.survey.as_secs_f64(),
        repair.write.as_secs_f64(),
        repair.chain.as_secs_f64(),
        annotations.elapsed.as_secs_f64(),
        annotations.reads,
        annotations.parses,
        annotations.hits,
        annotations.facts.len()
    );
    Ok(added)
}

/// The core's graph, event names and the combat clips that need a `HitFrame`; `None` when none do.
fn survey_core(
    core_file: &Path,
    subgraph: &SubgraphInput,
    src_meshes_root: &Path,
    event_candidates: &HashMap<String, String>,
    annotations: &mut AnnotationCache,
) -> Option<(Arc<HkxFile>, Vec<String>, Vec<Missing>)> {
    let hkx = super::hkx_cache::behavior_packfile(core_file)?;
    let events = resolve_anim_events_from_objects(hkx.objects(), event_candidates);
    if events.is_empty() {
        return None;
    }
    let combat_clips: BTreeSet<String> = events
        .iter()
        .flat_map(|e| e.clips.iter().map(|c| c.to_ascii_lowercase()))
        .collect();

    let names = event_names(hkx.objects());
    if names.is_empty() {
        return None;
    }
    let by_index: BTreeMap<usize, &str> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (i, n.as_str()))
        .collect();

    // Survey before mutating: `objects_mut` hands out one borrow at a time, and the event id may not
    // exist yet.
    let core_project = core_project_dir(src_meshes_root, core_file);
    let missing = collect_missing(
        hkx.objects(),
        &combat_clips,
        &by_index,
        src_meshes_root,
        subgraph,
        core_project.as_deref(),
        annotations,
    );
    (!missing.is_empty()).then_some((hkx, names, missing))
}

fn repair_one_core(
    core_file: &Path,
    subgraph: &SubgraphInput,
    src_meshes_root: &Path,
    event_candidates: &HashMap<String, String>,
    annotations: &mut AnnotationCache,
    timing: &mut RepairTiming,
) -> Result<u32, String> {
    let started = Instant::now();
    let surveyed = survey_core(core_file, subgraph, src_meshes_root, event_candidates, annotations);
    timing.survey += started.elapsed();
    let Some((hkx, names, missing)) = surveyed else {
        return Ok(0);
    };
    let mut hkx = (*hkx).clone();

    let hit_id = match names.iter().position(|n| n.eq_ignore_ascii_case(HIT_FRAME)) {
        Some(index) => index,
        None => append_event(&mut hkx, names.len())?,
    };

    let mut added = 0u32;
    for entry in &missing {
        // Clips can share an end-trigger array but have different impact times.
        let mut object = hkx.objects()[entry.trigger_array].clone();
        object.name = None;
        let Some(member) = object.members.iter_mut().find(|m| m.name == "triggers") else {
            continue;
        };
        let HkxValue::Array(list) = &mut member.value else {
            continue;
        };
        list.push(new_trigger(entry, hit_id));
        let index = hkx.push_object(object);
        hkx.objects_mut()[entry.clip]
            .members
            .iter_mut()
            .find(|m| m.name == "triggers")
            .unwrap()
            .value = HkxValue::Pointer(Some(index));
        added += 1;
    }

    if added > 0 {
        let started = Instant::now();
        super::hkx_cache::write_behavior(core_file, hkx.save())?;
        timing.write += started.elapsed();
    }
    Ok(added)
}

/// Where the repairs' time went: surveying each flagged core again, saving it, and teaching its
/// folder's graphs the event.
#[derive(Default)]
struct RepairTiming {
    cores: usize,
    survey: Duration,
    write: Duration,
    chain: Duration,
}

/// Teaches the rest of this actor's attack chain the `HitFrame` name. The core behavior is mounted
/// into a root graph, and Havok maps a nested graph's events up to its parent by name; an event
/// the parent lacks dies inside the child (`ScorchBeastCore.hkx` raised `WeaponSweepAttackStart`
/// but never `HitFrame`, because `ScorchBeast.hkx` had the former and not `HitFrame`). Fixing only
/// the clip-owning graph fixes `attackTime` but lands no damage.
///
/// Siblings are chosen by donor event, not filename: one that knows `WeaponSweepAttackStart` is
/// part of this attack chain, which finds the root without a naming convention and never reaches
/// the shared `Actors\Character\Behaviors\*` graphs. Registration only; no triggers are added.
fn register_in_chain(core_file: &Path, checked: &mut HashSet<PathBuf>) -> Result<u32, String> {
    let Some(dir) = core_file.parent() else {
        return Ok(0);
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(0);
    };

    let mut registered = 0u32;
    checked.insert(core_file.to_owned());
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("hkx"))
            || checked.contains(&path)
        {
            continue;
        }
        // The parallel survey already parsed sibling cores. Other siblings need only a one-off
        // inspection and unreadable ones are retried on the next registration.
        let Some(mut hkx) = super::hkx_cache::cached_behavior(&path).or_else(|| {
            let bytes = source_vfs::read(&path).ok()?;
            read_packfile(&bytes).ok().map(Arc::new)
        }) else {
            continue;
        };
        let names = event_names(hkx.objects());
        if !names.iter().any(|n| n.eq_ignore_ascii_case(HIT_FRAME))
            && names.iter().any(|n| DONOR_EVENTS.iter().any(|d| d.eq_ignore_ascii_case(n)))
        {
            if append_event(Arc::make_mut(&mut hkx), names.len()).is_err() {
                continue;
            }
            super::hkx_cache::write_behavior(&path, hkx.save())?;
            registered += 1;
        }
        checked.insert(path);
    }
    Ok(registered)
}

fn collect_missing(
    objects: &[HkxObject],
    combat_clips: &BTreeSet<String>,
    names: &BTreeMap<usize, &str>,
    src_meshes_root: &Path,
    subgraph: &SubgraphInput,
    core_project: Option<&str>,
    annotations: &mut AnnotationCache,
) -> Vec<Missing> {
    let mut out = Vec::new();
    for (clip, obj) in objects.iter().enumerate() {
        if obj.class_name != "hkbClipGenerator" {
            continue;
        }
        let Some(name) = string_member(&obj.members, "name") else {
            continue;
        };
        if !combat_clips.contains(&name.to_ascii_lowercase()) {
            continue;
        }
        let Some(array_index) = pointer_member(&obj.members, "triggers") else {
            continue; // no trigger array at all: nothing to model a hit on
        };
        let Some(array) = objects.get(array_index) else {
            continue;
        };
        let Some(triggers) = array_member(&array.members, "triggers") else {
            continue;
        };

        let mut donor: Option<(usize, &Vec<HkxMember>)> = None;
        let mut already_has_hit = false;
        for trigger in triggers {
            let members = match trigger {
                HkxValue::Object(m) => m,
                HkxValue::TypedObject { members, .. } => members,
                _ => continue,
            };
            let Some(event_name) = event_name_of(members, names) else {
                continue;
            };
            if event_name.eq_ignore_ascii_case(HIT_FRAME) {
                already_has_hit = true;
                break;
            }
            // Prefer the earliest-listed donor by DONOR_EVENTS rank, so a clip carrying both a sweep and an
            // area marker resolves deterministically.
            if let Some(rank) = DONOR_EVENTS
                .iter()
                .position(|d| d.eq_ignore_ascii_case(event_name))
            {
                if donor.as_ref().is_none_or(|(best, _)| rank < *best) {
                    donor = Some((rank, members));
                }
            }
        }
        if already_has_hit {
            continue;
        }
        let facts = animation_path(&obj.members, src_meshes_root, subgraph, core_project)
            .map(|path| annotations.get(&path, donor.is_none()))
            .unwrap_or_default();
        if facts.fires_hit_frame {
            continue;
        }
        let entry = if let Some((_, members)) = donor {
            let Some(local_time) = f32_member(members, "localTime") else {
                continue;
            };
            Missing {
                clip,
                trigger_array: array_index,
                local_time,
                relative_to_end_of_clip: flag_of(members, "relativeToEndOfClip"),
                acyclic: flag_of(members, "acyclic"),
                is_annotation: flag_of(members, "isAnnotation"),
            }
        } else {
            let Some(local_time) = facts.sweep.flatten() else {
                continue;
            };
            Missing {
                clip,
                trigger_array: array_index,
                local_time,
                relative_to_end_of_clip: HkxValue::Bool(false),
                acyclic: HkxValue::Bool(false),
                is_annotation: HkxValue::Bool(false),
            }
        };
        out.push(entry);
    }
    out
}

fn animation_path(
    members: &[HkxMember],
    src_meshes_root: &Path,
    subgraph: &SubgraphInput,
    core_project: Option<&str>,
) -> Option<PathBuf> {
    let animation = string_member(members, "animationName")?;
    if animation.is_empty() {
        return None;
    }
    let leaf = clip_leaf(&animation);
    let rel = resolve_leaf(src_meshes_root, &subgraph.sapt_chain, &leaf, core_project);
    Some(src_meshes_root.join(rel.replace('\\', "/")))
}

fn annotation_sweep_time(data: &[u8]) -> Option<f32> {
    let animation = read_packfile(data).ok()?;
    for donor in DONOR_EVENTS {
        for object in animation.objects() {
            for track in array_member(&object.members, "annotationTracks")
                .into_iter()
                .flatten()
            {
                let Some(members) = track.as_object_members() else {
                    continue;
                };
                for annotation in array_member(members, "annotations").into_iter().flatten() {
                    let Some(members) = annotation.as_object_members() else {
                        continue;
                    };
                    if string_member(members, "text")
                        .is_some_and(|text| text.eq_ignore_ascii_case(donor))
                    {
                        return f32_member(members, "time");
                    }
                }
            }
        }
    }
    None
}

fn bytes_fire_hit_frame(data: &[u8]) -> bool {
    let needle = b"\0HitFrame\0";
    data.windows(needle.len()).any(|w| w == needle)
}

/// Appends `HitFrame` to `eventNames` and a matching default entry to `eventInfos`. The two
/// arrays are indexed in lockstep by every `hkbEventProperty::id`, so a push to one without the
/// other silently shifts every event id past the end of the shorter array.
fn append_event(
    hkx: &mut havok_native::hkx::HkxFile,
    expected_len: usize,
) -> Result<usize, String> {
    let mut names_pushed = false;
    let mut infos_pushed = false;

    for obj in hkx.objects_mut() {
        match obj.class_name.as_str() {
            "hkbBehaviorGraphStringData" => {
                if let Some(member) = obj.members.iter_mut().find(|m| m.name == "eventNames") {
                    if let HkxValue::Array(list) = &mut member.value {
                        if list.len() == expected_len {
                            list.push(HkxValue::String {
                                value: HIT_FRAME.to_string(),
                                is_null: false,
                            });
                            names_pushed = true;
                        }
                    }
                }
            }
            "hkbBehaviorGraphData" => {
                if let Some(member) = obj.members.iter_mut().find(|m| m.name == "eventInfos") {
                    if let HkxValue::Array(list) = &mut member.value {
                        if list.len() == expected_len {
                            list.push(HkxValue::Object(vec![HkxMember {
                                name: "flags".to_string(),
                                value: HkxValue::I8(0),
                            }]));
                            infos_pushed = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !names_pushed || !infos_pushed {
        return Err(format!(
            "cannot register HitFrame: eventNames pushed={names_pushed} \
             eventInfos pushed={infos_pushed} (expected both at len {expected_len})"
        ));
    }
    Ok(expected_len)
}

fn new_trigger(entry: &Missing, event_id: usize) -> HkxValue {
    HkxValue::Object(vec![
        HkxMember {
            name: "localTime".to_string(),
            value: HkxValue::F32(entry.local_time),
        },
        HkxMember {
            name: "event".to_string(),
            value: HkxValue::Object(vec![
                HkxMember {
                    name: "id".to_string(),
                    value: HkxValue::I32(event_id as i32),
                },
                HkxMember {
                    name: "payload".to_string(),
                    value: HkxValue::Pointer(None),
                },
            ]),
        },
        HkxMember {
            name: "relativeToEndOfClip".to_string(),
            value: entry.relative_to_end_of_clip.clone(),
        },
        HkxMember {
            name: "acyclic".to_string(),
            value: entry.acyclic.clone(),
        },
        HkxMember {
            name: "isAnnotation".to_string(),
            value: entry.is_annotation.clone(),
        },
    ])
}

fn event_names(objects: &[HkxObject]) -> Vec<String> {
    for obj in objects {
        if obj.class_name != "hkbBehaviorGraphStringData" {
            continue;
        }
        let Some(list) = array_member(&obj.members, "eventNames") else {
            continue;
        };
        return list
            .iter()
            .map(|v| match v {
                HkxValue::String { value, .. } => value.clone(),
                _ => String::new(),
            })
            .collect();
    }
    Vec::new()
}

fn event_name_of<'a>(members: &[HkxMember], names: &BTreeMap<usize, &'a str>) -> Option<&'a str> {
    let event = members.iter().find(|m| m.name == "event")?;
    let inner = match &event.value {
        HkxValue::Object(m) => m,
        HkxValue::TypedObject { members, .. } => members,
        _ => return None,
    };
    let id = int_member(inner, "id")?;
    names.get(&id).copied()
}

fn flag_of(members: &[HkxMember], name: &str) -> HkxValue {
    members
        .iter()
        .find(|m| m.name == name)
        .map(|m| m.value.clone())
        .unwrap_or(HkxValue::Bool(false))
}

fn string_member(members: &[HkxMember], name: &str) -> Option<String> {
    members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| match &m.value {
            HkxValue::String { value, .. } => Some(value.clone()),
            _ => None,
        })
}

fn array_member<'a>(members: &'a [HkxMember], name: &str) -> Option<&'a Vec<HkxValue>> {
    members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| match &m.value {
            HkxValue::Array(list) => Some(list),
            _ => None,
        })
}

fn pointer_member(members: &[HkxMember], name: &str) -> Option<usize> {
    members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| match &m.value {
            HkxValue::Pointer(target) => *target,
            _ => None,
        })
}

fn f32_member(members: &[HkxMember], name: &str) -> Option<f32> {
    members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| match &m.value {
            HkxValue::F32(v) => Some(*v),
            HkxValue::Half(v) => Some(*v),
            _ => None,
        })
}

fn int_member(members: &[HkxMember], name: &str) -> Option<usize> {
    members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| match &m.value {
            HkxValue::I8(v) => usize::try_from(*v).ok(),
            HkxValue::U8(v) => Some(*v as usize),
            HkxValue::I16(v) => usize::try_from(*v).ok(),
            HkxValue::U16(v) => Some(*v as usize),
            HkxValue::I32(v) => usize::try_from(*v).ok(),
            HkxValue::U32(v) => usize::try_from(*v).ok(),
            HkxValue::I64(v) => usize::try_from(*v).ok(),
            HkxValue::U64(v) => usize::try_from(*v).ok(),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, value: HkxValue) -> HkxMember {
        HkxMember {
            name: name.into(),
            value,
        }
    }

    fn annotation_fixture(area: f32, sweep: f32) -> Vec<u8> {
        let annotation = |name: &str, time| {
            HkxValue::Object(vec![
                member("time", HkxValue::F32(time)),
                member(
                    "text",
                    HkxValue::String {
                        value: name.into(),
                        is_null: false,
                    },
                ),
            ])
        };
        havok_native::hkx::HkxFile::from_tagxml(
            11,
            "hk_2014.1.0-r1",
            vec![HkxObject {
                name: None,
                offset: 0,
                signature: 0,
                class_name: "hkaInterleavedUncompressedAnimation".into(),
                members: vec![member(
                    "annotationTracks",
                    HkxValue::Array(vec![
                        HkxValue::Object(vec![member(
                            "annotations",
                            HkxValue::Array(vec![annotation("AreaAttackStart", area)]),
                        )]),
                        HkxValue::Object(vec![member(
                            "annotations",
                            HkxValue::Array(vec![annotation("WeaponSweepAttackStart", sweep)]),
                        )]),
                    ]),
                )],
            }],
        )
        .save()
    }

    #[test]
    fn annotation_cache_retains_facts_and_distinguishes_resolved_paths() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("A.hkx");
        let b = dir.path().join("B.hkx");
        std::fs::write(&a, annotation_fixture(0.1, 0.4)).unwrap();
        std::fs::write(&b, annotation_fixture(0.2, 0.7)).unwrap();
        let mut cache = AnnotationCache::default();
        for _ in 0..100 {
            assert_eq!(cache.get(&a, true).sweep, Some(Some(0.4)));
        }
        assert_eq!((cache.reads, cache.parses, cache.hits), (1, 1, 99));
        assert!(!cache.get(&b, false).fires_hit_frame);
        assert_eq!(cache.parses, 1);
        assert_eq!(cache.get(&b, true).sweep, Some(Some(0.7)));
        assert_eq!((cache.reads, cache.parses), (3, 2));
        let absent = dir.path().join("absent.hkx");
        assert_eq!(cache.get(&absent, true).sweep, Some(None));
        assert_eq!(cache.get(&absent, true).sweep, Some(None));
        assert_eq!(cache.reads, 4);
    }

    #[test]
    fn chain_registration_reuses_checked_siblings_and_retries_unreadable_graphs() {
        let dir = tempfile::tempdir().unwrap();
        let core = dir.path().join("Core.hkx");
        let root = dir.path().join("Root.hkx");
        let late = dir.path().join("Late.hkx");
        let event = HkxValue::String { value: DONOR_EVENTS[0].into(), is_null: false };
        let object = |class: &str, field: &str, value| HkxObject {
            name: None, offset: 0, signature: 0, class_name: class.into(),
            members: vec![member(field, HkxValue::Array(vec![value]))],
        };
        let graph = HkxFile::from_tagxml(11, "hk_2014.1.0-r1", vec![
            object("hkbBehaviorGraphStringData", "eventNames", event),
            object("hkbBehaviorGraphData", "eventInfos", HkxValue::Object(vec![member("flags", HkxValue::I8(0))])),
        ]).save();
        std::fs::write(&root, &graph).unwrap();
        std::fs::write(&late, b"incomplete").unwrap();
        let before = super::super::hkx_cache::behavior_packfile(&root).unwrap();
        assert!(super::super::hkx_cache::behavior_packfile(&late).is_none());
        let mut checked = HashSet::new();
        assert_eq!(register_in_chain(&core, &mut checked).unwrap(), 1);
        assert!(checked.contains(&root));
        assert!(!checked.contains(&late));
        let first = std::fs::read(&root).unwrap();
        let fresh = read_packfile(&first).unwrap();
        let cached = super::super::hkx_cache::behavior_packfile(&root).unwrap();
        assert_eq!(event_names(before.objects()), [DONOR_EVENTS[0]]);
        assert_eq!(event_names(cached.objects()), [DONOR_EVENTS[0], HIT_FRAME]);
        assert_eq!(cached.objects(), fresh.objects());
        assert_eq!(cached.source_bytes(), fresh.source_bytes());
        assert_eq!(cached.array_sources(), fresh.array_sources());
        assert!(!cached.is_dirty());
        std::fs::write(&late, graph).unwrap();
        assert_eq!(register_in_chain(&core, &mut checked).unwrap(), 1);
        assert_eq!(std::fs::read(&root).unwrap(), first);
        assert_eq!(std::fs::read(late).unwrap(), first);
        std::fs::remove_file(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        assert!(super::super::hkx_cache::write_behavior(&root, first).is_err());
        assert!(super::super::hkx_cache::behavior_packfile(&root).is_none());
    }

    fn trigger(event_id: i32, time: f32) -> HkxValue {
        HkxValue::Object(vec![
            HkxMember {
                name: "localTime".into(),
                value: HkxValue::F32(time),
            },
            HkxMember {
                name: "event".into(),
                value: HkxValue::Object(vec![
                    HkxMember {
                        name: "id".into(),
                        value: HkxValue::I32(event_id),
                    },
                    HkxMember {
                        name: "payload".into(),
                        value: HkxValue::Pointer(None),
                    },
                ]),
            },
            HkxMember {
                name: "relativeToEndOfClip".into(),
                value: HkxValue::Bool(false),
            },
            HkxMember {
                name: "acyclic".into(),
                value: HkxValue::Bool(false),
            },
            HkxMember {
                name: "isAnnotation".into(),
                value: HkxValue::Bool(false),
            },
        ])
    }

    fn clip(name: &str, triggers_index: usize) -> HkxObject {
        HkxObject {
            name: None,
            offset: 0,
            signature: 0,
            class_name: "hkbClipGenerator".into(),
            members: vec![
                HkxMember {
                    name: "name".into(),
                    value: HkxValue::String {
                        value: name.into(),
                        is_null: false,
                    },
                },
                HkxMember {
                    name: "triggers".into(),
                    value: HkxValue::Pointer(Some(triggers_index)),
                },
            ],
        }
    }

    fn trigger_array(triggers: Vec<HkxValue>) -> HkxObject {
        HkxObject {
            name: None,
            offset: 0,
            signature: 0,
            class_name: "hkbClipTriggerArray".into(),
            members: vec![HkxMember {
                name: "triggers".into(),
                value: HkxValue::Array(triggers),
            }],
        }
    }

    fn names_map(names: &[&'static str]) -> BTreeMap<usize, &'static str> {
        names.iter().enumerate().map(|(i, n)| (i, *n)).collect()
    }

    /// The clips built here carry no `animationName`, so the animation-side guard resolves nothing and
    /// the trigger array is the only source under test.
    fn survey(
        objects: &[HkxObject],
        combat: &BTreeSet<String>,
        names: &BTreeMap<usize, &str>,
    ) -> Vec<Missing> {
        let subgraph = SubgraphInput {
            core_behavior: r"Actors\X\Behaviors\XCoreBehavior.hkx".into(),
            sapt_chain: vec![r"Actors\X\Animations".into()],
            race_dir: None,
        };
        collect_missing(
            objects,
            combat,
            names,
            Path::new("."),
            &subgraph,
            None,
            &mut AnnotationCache::default(),
        )
    }

    #[test]
    fn an_animation_annotated_hit_is_told_apart_from_prehitframe() {
        // Every sweep clip also carries `preHitFrame`, so a substring test would read the whole broken
        // set as already-annotated and repair nothing.
        assert!(bytes_fire_hit_frame(b"\0weaponSwing\0HitFrame\0FootLeft\0"));
        assert!(!bytes_fire_hit_frame(
            b"\0preHitFrame\0WeaponSweepAttackStart\0"
        ));
        assert!(!bytes_fire_hit_frame(b"\0FootLeft\0SoundPlay.AttackA\0"));
    }

    #[test]
    fn scorched_annotation_sweep_supplies_hit_time_without_duplicating_hits() {
        use havok_native::hkx::HkxFile;
        let temp = tempfile::tempdir().unwrap();
        let member = |name: &str, value| HkxMember {
            name: name.into(),
            value,
        };
        let string = |value: &str| HkxValue::String {
            value: value.into(),
            is_null: false,
        };
        let annotation = |name: &str, time| {
            HkxValue::Object(vec![
                member("time", HkxValue::F32(time)),
                member("text", string(name)),
            ])
        };
        for already_hits in [false, true] {
            let mut annotations = vec![
                annotation("preHitFrame", 0.233343),
                annotation("WeaponSweepAttackStart", 0.400010),
            ];
            if already_hits {
                annotations.push(annotation("HitFrame", 0.400010));
            }
            let animation = HkxFile::from_tagxml(
                11,
                "hk_2014.1.0-r1",
                vec![HkxObject {
                    name: None,
                    offset: 0,
                    signature: 0,
                    class_name: "hkaInterleavedUncompressedAnimation".into(),
                    members: vec![member(
                        "annotationTracks",
                        HkxValue::Array(vec![HkxValue::Object(vec![member(
                            "annotations",
                            HkxValue::Array(annotations),
                        )])]),
                    )],
                }],
            );
            std::fs::write(temp.path().join("Attack.hkx"), animation.save()).unwrap();
            let mut attack = clip("H2HAttackStandingA", 1);
            attack
                .members
                .push(member("animationName", string("Animations\\Attack.hkx")));
            let objects = vec![attack, trigger_array(vec![trigger(0, -0.167)])];
            let names = names_map(&["attackEnd"]);
            let subgraph = SubgraphInput {
                core_behavior: "Melee.hkx".into(),
                sapt_chain: vec![".".into()],
                race_dir: None,
            };
            let missing = collect_missing(
                &objects,
                &BTreeSet::from(["h2hattackstandinga".into()]),
                &names,
                temp.path(),
                &subgraph,
                None,
                &mut AnnotationCache::default(),
            );
            if already_hits {
                assert!(missing.is_empty());
            } else {
                assert_eq!(
                    missing.len(),
                    1,
                    "annotation-only sweep must supply a HitFrame"
                );
                assert!((missing[0].local_time - 0.400010).abs() < 0.000001);
                assert_eq!(missing[0].relative_to_end_of_clip, HkxValue::Bool(false));
            }
        }
    }

    #[test]
    fn survey_picks_the_damage_window_hit_time() {
        let cases: [(&[&'static str], &str, Vec<(i32, f32)>, &str, Option<f32>); 6] = [
            (
                &["WeaponSweepAttackStart", "WeaponSweepAttackStop"],
                "WingSwipeLeft",
                vec![(0, 1.2), (1, 1.4)],
                "wingswipeleft",
                Some(1.2),
            ),
            (
                &["WeaponSweepAttackStart", "HitFrame"],
                "WingSwipeLeft",
                vec![(0, 1.2), (1, 1.3)],
                "wingswipeleft",
                None,
            ),
            (
                &["AreaAttackStart", "CameraShake"],
                "GroundAreaAttackClip",
                vec![(1, 0.3), (0, 2.133)],
                "groundareaattackclip",
                Some(2.133),
            ),
            (
                &["AreaAttackStart", "WeaponSweepAttackStart"],
                "Both",
                vec![(0, 2.0), (1, 1.0)],
                "both",
                Some(1.0),
            ),
            (
                &["WeaponSweepAttackStart"],
                "SomeIdle",
                vec![(0, 1.2)],
                "wingswipeleft",
                None,
            ),
            (
                &["CameraShake", "soundPlayAt"],
                "Roar",
                vec![(0, 0.3), (1, 0.0)],
                "roar",
                None,
            ),
        ];
        for (event_names, clip_name, triggers, combat_clip, expected) in cases {
            let names = names_map(event_names);
            let objects = vec![
                clip(clip_name, 1),
                trigger_array(triggers.into_iter().map(|(n, t)| trigger(n, t)).collect()),
            ];
            let combat = BTreeSet::from([combat_clip.to_string()]);
            let missing = survey(&objects, &combat, &names);
            match expected {
                Some(time) => {
                    assert_eq!(missing.len(), 1, "{clip_name}");
                    assert_eq!(missing[0].local_time, time, "{clip_name}");
                    assert_eq!(missing[0].trigger_array, 1);
                }
                None => assert!(missing.is_empty(), "{clip_name}"),
            }
        }
    }
}
