//! AnimEventInfo event->clip resolver: a behavior-graph state-machine walk (CK-free).
//!
//! The event->clip mapping is not ESP-derivable (RACE `ATKD` has no anim field); clip names live
//! only in the behavior graph. Validated byte-exact against CK-generated files: Snallygaster
//! 15/15, Floaters 19/19, deathclaw 26/28 (flags 26/26).
//!
//! ## One entry per transition, not per event
//!
//! One ESP event can fire several transitions that resolve to different clips with different
//! flags, and CK emits each as its own line: deathclaw `ThrowAttackStart` -> `ThrowAttackMoving`
//! (flag 1) and -> `ThrowAttack` (flag 0); `evadeLeft` resolves twice. Entries are collected per
//! transition and de-duplicated by `(event, clip-set)` (case-insensitive), keeping the
//! moving-gated flag on a tie.
//!
//! For each transition of every `hkbStateMachine` (`wildcardTransitions` + each state's local
//! `transitions`):
//! 1. eventId -> event name via `hkbBehaviorGraphStringData.eventNames[]`, emitted under the
//!    matching ESP candidate's spelling (CK's one case-insensitive table).
//! 2. Clips. If `flags & 0x2000` (`FLAG_TO_NESTED_STATE_ID_IS_VALID`), descend the target state's
//!    generator to the first nested `hkbStateMachine` (`find_sm`), pick the state whose
//!    `stateId == toNestedStateId`, and resolve its generator. This selects the specific attack
//!    inside `AttackRoot_Behavior` (the side-swipes); without it multi-clip events lose their 2nd
//!    clip. Otherwise resolve the target state's generator directly. Descent follows generator
//!    wrappers, blenders, selectors and nested state machines (via `startStateId`) to every
//!    reachable `hkbClipGenerator.name`.
//! 3. Flag: `1` iff the triggering transition's `condition` is a moving speed gate
//!    (`Speed >= N` / `Speed > N`), else `0`. Not a `transition.flags` bit (flag-0 and flag-1
//!    entries both carry `flags=8192`), not `clip.mode`, not `clip.flags`; shown by the
//!    `ThrowAttackStart` minimal pair (`Speed >= 20` => 1, `Speed <= 20` => 0).
//! 4. A clip name that case-insensitively equals an ESP event name takes the event's spelling
//!    (clip-gen `EvadeLeft` vs event `evadeLeft` -> `evadeLeft`).
//! 5. Candidates that resolve to no clip are dropped (root behaviors emit the empty form).
//!
//! ## Known gap
//!
//! Two deathclaw entries are not offline-derivable: `evadeLeft -> DeathClaw
//! EvadeForwardMirrored` and `evadeRight -> DeathClaw EvadeForward.HKT00`. The nested evade SM has
//! only Left/Right (stateId 0/1) states; the forward variant is chosen at runtime by a
//! movement-direction variable binding, like the deathclaw melee shared-selector.
//!
//! The walk reads `states` / `transitions` / `generators` pointer arrays, which need the TAG0
//! 8-byte pointer-array stride; a 4-byte stride returns them half-null and yields 0 clips.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

use havok_native::hkx::types::HkxValue;
use havok_native::hkx::{HkxMember, HkxObject};

use super::bucket_files::AnimEvent;

/// When set on a transition, `toNestedStateId` selects the state inside the target state's nested
/// state machine.
const FLAG_TO_NESTED_STATE_ID_IS_VALID: i64 = 0x2000;

fn as_i64(v: &HkxValue) -> Option<i64> {
    match v {
        HkxValue::I8(i) => Some(*i as i64),
        HkxValue::U8(i) => Some(*i as i64),
        HkxValue::I16(i) => Some(*i as i64),
        HkxValue::U16(i) => Some(*i as i64),
        HkxValue::I32(i) => Some(*i as i64),
        HkxValue::U32(i) => Some(*i as i64),
        HkxValue::I64(i) => Some(*i),
        HkxValue::U64(i) => Some(*i as i64),
        _ => None,
    }
}

fn i64_member(obj: &HkxObject, name: &str) -> Option<i64> {
    obj.members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| as_i64(&m.value))
}

fn i64_in(members: &[HkxMember], name: &str) -> Option<i64> {
    members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| as_i64(&m.value))
}

fn member_value<'a>(obj: &'a HkxObject, name: &str) -> Option<&'a HkxValue> {
    obj.members
        .iter()
        .find(|m| m.name == name)
        .map(|m| &m.value)
}

fn ptr_member(obj: &HkxObject, name: &str) -> Option<usize> {
    obj.members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| match &m.value {
            HkxValue::Pointer(Some(i)) => Some(*i),
            _ => None,
        })
}

fn string_member(obj: &HkxObject, name: &str) -> Option<String> {
    obj.members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| match &m.value {
            HkxValue::String { value, .. } if !value.is_empty() => Some(value.clone()),
            _ => None,
        })
}

fn array_member<'a>(obj: &'a HkxObject, name: &str) -> Option<&'a Vec<HkxValue>> {
    obj.members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| match &m.value {
            HkxValue::Array(items) => Some(items),
            _ => None,
        })
}

/// Object indices a generator-reference value points at (single pointer or array of pointers).
/// Inline value-objects are not used for generators in a packfile.
fn ptr_targets(v: &HkxValue) -> Vec<usize> {
    match v {
        HkxValue::Pointer(Some(i)) => vec![*i],
        HkxValue::Array(items) => items
            .iter()
            .filter_map(|it| match it {
                HkxValue::Pointer(Some(i)) => Some(*i),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn ptr_array(obj: &HkxObject, name: &str) -> Vec<usize> {
    member_value(obj, name).map(ptr_targets).unwrap_or_default()
}

fn first_ptr(obj: &HkxObject, name: &str) -> Option<usize> {
    ptr_array(obj, name).into_iter().next()
}

fn collect_event_names(objects: &[HkxObject]) -> Vec<String> {
    for obj in objects {
        if obj.class_name != "hkbBehaviorGraphStringData" {
            continue;
        }
        if let Some(items) = array_member(obj, "eventNames") {
            return items
                .iter()
                .map(|v| match v {
                    HkxValue::String { value, .. } => value.clone(),
                    _ => String::new(),
                })
                .collect();
        }
    }
    Vec::new()
}

/// Last wins, mirroring the reference resolver's dict assignment.
fn sm_states(sm: &HkxObject, objects: &[HkxObject]) -> BTreeMap<i64, usize> {
    let mut m = BTreeMap::new();
    for i in ptr_array(sm, "states") {
        if let Some(st) = objects.get(i) {
            if let Some(sid) = i64_member(st, "stateId") {
                m.insert(sid, i);
            }
        }
    }
    m
}

fn recurse_ref(
    obj: &HkxObject,
    name: &str,
    objects: &[HkxObject],
    seen: &mut HashSet<usize>,
    out: &mut Vec<String>,
    depth: usize,
) {
    for t in ptr_array(obj, name) {
        clip_collect_idx(t, objects, seen, out, depth + 1);
    }
}

fn clip_collect_idx(
    i: usize,
    objects: &[HkxObject],
    seen: &mut HashSet<usize>,
    out: &mut Vec<String>,
    depth: usize,
) {
    if depth > 60 || !seen.insert(i) {
        return;
    }
    let Some(o) = objects.get(i) else {
        return;
    };
    match o.class_name.as_str() {
        "hkbClipGenerator" => {
            if let Some(n) = string_member(o, "name") {
                out.push(n);
            }
        }
        "hkbModifierGenerator" => recurse_ref(o, "generator", objects, seen, out, depth),
        "DynamicAnimationTaggingGenerator" => {
            recurse_ref(o, "pDefaultGenerator", objects, seen, out, depth)
        }
        "hkbBlenderGenerator" => {
            for ch in ptr_array(o, "children") {
                if let Some(co) = objects.get(ch) {
                    if co.class_name == "hkbBlenderGeneratorChild" {
                        recurse_ref(co, "generator", objects, seen, out, depth);
                    }
                }
            }
        }
        "hkbManualSelectorGenerator" | "hkbPoseMatchingGenerator" => {
            for g in ptr_array(o, "generators") {
                clip_collect_idx(g, objects, seen, out, depth + 1);
            }
            for ch in ptr_array(o, "children") {
                if let Some(co) = objects.get(ch) {
                    if co.class_name == "hkbBlenderGeneratorChild" {
                        recurse_ref(co, "generator", objects, seen, out, depth);
                    }
                }
            }
        }
        "hkbStateMachine" => {
            // Nested SM (no toNestedStateId hint here): take the start state's generator.
            let states = sm_states(o, objects);
            let start = i64_member(o, "startStateId").unwrap_or(0);
            if let Some(&st) = states.get(&start) {
                if let Some(so) = objects.get(st) {
                    recurse_ref(so, "generator", objects, seen, out, depth);
                }
            }
        }
        _ => {}
    }
}

fn clips_under_generator(gen_val: &HkxValue, objects: &[HkxObject], out: &mut Vec<String>) {
    let mut seen = HashSet::new();
    for t in ptr_targets(gen_val) {
        clip_collect_idx(t, objects, &mut seen, out, 0);
    }
}

fn find_sm(i: usize, objects: &[HkxObject], depth: usize) -> Option<usize> {
    if depth > 20 {
        return None;
    }
    let o = objects.get(i)?;
    match o.class_name.as_str() {
        "hkbStateMachine" => Some(i),
        "hkbModifierGenerator" => {
            first_ptr(o, "generator").and_then(|j| find_sm(j, objects, depth + 1))
        }
        "hkbBlenderGenerator" => {
            for ch in ptr_array(o, "children") {
                if objects
                    .get(ch)
                    .is_some_and(|c| c.class_name == "hkbBlenderGeneratorChild")
                {
                    if let Some(g) = first_ptr(&objects[ch], "generator") {
                        if let Some(r) = find_sm(g, objects, depth + 1) {
                            return Some(r);
                        }
                    }
                }
            }
            None
        }
        "hkbManualSelectorGenerator" | "hkbPoseMatchingGenerator" => {
            for g in ptr_array(o, "generators") {
                if let Some(r) = find_sm(g, objects, depth + 1) {
                    return Some(r);
                }
            }
            None
        }
        _ => None,
    }
}

fn resolve_transition(
    tgt_idx: usize,
    to_nested: i64,
    flags: i64,
    objects: &[HkxObject],
) -> BTreeSet<String> {
    let gen_val = objects
        .get(tgt_idx)
        .and_then(|o| member_value(o, "generator"));

    if flags & FLAG_TO_NESTED_STATE_ID_IS_VALID != 0 {
        if let Some(gv) = gen_val {
            if let Some(sm_idx) = ptr_targets(gv)
                .first()
                .and_then(|&j| find_sm(j, objects, 0))
            {
                let states = sm_states(&objects[sm_idx], objects);
                if let Some(&ns) = states.get(&to_nested) {
                    let mut out = Vec::new();
                    if let Some(nv) = objects.get(ns).and_then(|o| member_value(o, "generator")) {
                        clips_under_generator(nv, objects, &mut out);
                    }
                    return out.into_iter().filter(|c| !c.is_empty()).collect();
                }
            }
        }
    }

    let mut out = Vec::new();
    if let Some(gv) = gen_val {
        clips_under_generator(gv, objects, &mut out);
    }
    out.into_iter().filter(|c| !c.is_empty()).collect()
}

struct Trans {
    eid: i64,
    tsid: i64,
    flags: i64,
    to_nested: i64,
    cond: Option<String>,
}

/// `hkbExpressionCondition.expression` or `hkbStringCondition.conditionString`.
fn cond_expr(members: &[HkxMember], objects: &[HkxObject]) -> Option<String> {
    let cv = members
        .iter()
        .find(|m| m.name == "condition")
        .map(|m| &m.value)?;
    let idx = match cv {
        HkxValue::Pointer(Some(i)) => *i,
        _ => return None,
    };
    let o = objects.get(idx)?;
    string_member(o, "expression").or_else(|| string_member(o, "conditionString"))
}

/// A moving gate references `Speed` with a `>` / `>=` lower bound. `Speed <= N`, `Speed == N` and
/// non-speed conditions are not moving.
fn is_moving_condition(expr: Option<&str>) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"Speed\s*>=?\s*\d").unwrap());
    expr.is_some_and(|e| re.is_match(e))
}

fn read_transitions(ta_idx: usize, objects: &[HkxObject]) -> Vec<Trans> {
    let Some(arr) = objects.get(ta_idx) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(items) = array_member(arr, "transitions") {
        for it in items {
            let members = match it {
                HkxValue::Pointer(Some(i)) => match objects.get(*i) {
                    Some(o) => o.members.as_slice(),
                    None => continue,
                },
                _ => match it.as_object_members() {
                    Some(ms) => ms,
                    None => continue,
                },
            };
            let (Some(eid), Some(tsid)) =
                (i64_in(members, "eventId"), i64_in(members, "toStateId"))
            else {
                continue;
            };
            out.push(Trans {
                eid,
                tsid,
                flags: i64_in(members, "flags").unwrap_or(0),
                to_nested: i64_in(members, "toNestedStateId").unwrap_or(0),
                cond: cond_expr(members, objects),
            });
        }
    }
    out
}

fn collect_entries(objects: &[HkxObject], event_ids: &HashSet<i64>) -> Vec<(i64, u32, BTreeSet<String>)> {
    let mut out = Vec::new();
    let mut targets = HashMap::new();
    for sm in objects.iter().filter(|o| o.class_name == "hkbStateMachine") {
        let states = sm_states(sm, objects);
        let mut tas: Vec<usize> = Vec::new();
        if let Some(wc) = ptr_member(sm, "wildcardTransitions") {
            tas.push(wc);
        }
        for &st in states.values() {
            if let Some(lt) = objects.get(st).and_then(|o| ptr_member(o, "transitions")) {
                tas.push(lt);
            }
        }
        for ta in tas {
            for t in read_transitions(ta, objects) {
                if !event_ids.contains(&t.eid) {
                    continue;
                }
                let Some(&tgt) = states.get(&t.tsid) else {
                    continue;
                };
                let nested = (t.flags & FLAG_TO_NESTED_STATE_ID_IS_VALID != 0).then_some(t.to_nested);
                let clips = targets.entry((tgt, nested))
                    .or_insert_with(|| resolve_transition(tgt, t.to_nested, t.flags, objects));
                if clips.is_empty() {
                    continue;
                }
                let flag = u32::from(is_moving_condition(t.cond.as_deref()));
                out.push((t.eid, flag, clips.clone()));
            }
        }
    }
    out
}

/// `candidates` = RACE `ATKE` + whitelisted IDLE `ENAM`, original spelling. Returns empty when
/// nothing resolves (a wrong AnimEventInfo is worse than none; the caller emits no file).
pub fn resolve_anim_events(behavior_file: &Path, candidates: &[String]) -> Vec<AnimEvent> {
    let Some(hkx) = super::hkx_cache::behavior_packfile(behavior_file) else {
        return Vec::new();
    };
    resolve_anim_events_from_objects(hkx.objects(), &candidate_spellings(candidates))
}

pub(super) fn candidate_spellings(candidates: &[String]) -> HashMap<String, String> {
    let mut ev_by_lower: HashMap<String, String> = HashMap::new();
    for c in candidates {
        ev_by_lower
            .entry(c.to_ascii_lowercase())
            .or_insert_with(|| c.clone());
    }
    ev_by_lower
}

pub(super) fn resolve_anim_events_from_objects(
    objects: &[HkxObject],
    ev_by_lower: &HashMap<String, String>,
) -> Vec<AnimEvent> {
    let event_names = collect_event_names(objects);
    let event_ids = event_names.iter().enumerate()
        .filter(|(_, name)| ev_by_lower.contains_key(&name.to_ascii_lowercase()))
        .map(|(index, _)| index as i64)
        .collect();
    let entries = collect_entries(objects, &event_ids);

    let mut dedup: BTreeMap<(String, Vec<String>), AnimEvent> = BTreeMap::new();
    for (eid, flag, clips) in entries {
        if eid < 0 {
            continue;
        }
        let Some(ev_name) = event_names.get(eid as usize) else {
            continue;
        };
        let lc = ev_name.to_ascii_lowercase();
        let Some(spelling) = ev_by_lower.get(&lc) else {
            continue;
        };
        let subst: Vec<String> = clips
            .iter()
            .map(|c| {
                ev_by_lower
                    .get(&c.to_ascii_lowercase())
                    .cloned()
                    .unwrap_or_else(|| c.clone())
            })
            .collect();
        let key = (
            lc.clone(),
            subst.iter().map(|s| s.to_ascii_lowercase()).collect(),
        );
        dedup
            .entry(key)
            .and_modify(|e| {
                if e.flag == 0 && flag == 1 {
                    e.flag = 1;
                }
            })
            .or_insert_with(|| AnimEvent {
                name: spelling.clone(),
                flag,
                clips: subst,
            });
    }

    let mut out: Vec<AnimEvent> = dedup.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.clips.cmp(&b.clips)));
    out
}
