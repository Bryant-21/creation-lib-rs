//! AnimationSpeedInfo contour codec and CK producer topology.
//!
//! Creature contours come directly from clip root motion. Weapon contours use the CK
//! intermediate-record model: a typed evaluation recipe whose sampled surfaces and producer
//! metadata come from the behavior evaluator (`evaluate_recipe`) before encoding.
//!
//! The file is a recursive `Collection`/`Individual` contour tree rooted at the creature's
//! locomotion state machine, mirroring the behavior graph's generator sub-tree:
//! * SM children are ordered by `stateId`, not by `states[]` index;
//! * a speed-bound `hkbClipGenerator` (its `variableBindingSet` binds `playbackSpeed`) is an
//!   `Individual`; an SM/blender containing at least one is a `Collection`;
//! * no-speed branches are pruned and unary collections collapsed.
//!
//! Each `Individual` carries `direction = normalize3(D)`, `value = |D|/duration` (D = the loop
//! clip's total root displacement from the binary `hkaDefaultAnimatedReferenceFrame`), the bound
//! `param` variable, the state's enter-event `clip` slot, the SM-selector `cond`, and a recursive
//! selector-path `entry`.
//!
//! The `sm_path` seed is the deepest SM on the default-state (`startStateId`) chain, from the
//! graph's `rootGenerator`, whose subtree still holds a speed-bound clip. The chain stops at the
//! first no-speed SM (e.g. Snallygaster `StandingStateMachine`), which leaves its parent
//! (`IdleLocomotion_SM`) as the seed. Its contour collapses unary down to the first branching SM
//! (`WalkRunJog_NonStrafing_SM`), the root `Collection`.

use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicUsize, Ordering};

use havok_native::behavior_eval::{
    AnimationPackfile, BehaviorEvaluator, LoadOptions, ReferenceFrame, RootMotionProjection,
    VariableValue as EvaluatorVariableValue,
};
use havok_native::hkx::types::HkxValue;
use havok_native::hkx::{HkxFile, HkxMember, HkxObject};
use sha2::{Digest, Sha256};

use super::hkx_cache::{FileMemo, behavior_packfile, path_key};
use super::offsets::{evaluator_clip, extract_baked_reference_frame};

mod contour;
mod producer;
mod tiered;

pub use contour::{
    CenterMode, CollectionContour, CollectionRootMetadata, Contour, ContourCodecError,
    ContourStats, DirectionCurve, Entry as ContourEntry, EntryLink as ContourEntryLink,
    IndividualContour, RootMetadata, SamplePair, SpeedInfoFile, SpeedInfoRoot, SpeedSampledContour,
    decode_speed_info, encode_speed_info, normalize_entry_links,
};
pub use producer::{
    BehaviorGraphOwner, BehaviorReplay, DirectionalSummaryEvaluation, EvaluationRequest,
    EvaluationRequestId, GeneratorSelector, IndividualEvaluation, NeedsEvaluation, PathAction,
    ProducerClass, ProducerRecord, RecipeContour, RecipeEntry, RecipeRecordHandle,
    RecipeRecordParentage, RecipeStats, RootMetadataEvaluation, RootMetadataRecipe, SampleDomain,
    SpeedInfoProducerError, SpeedInfoRootRecipe, SpeedSampledEvaluation,
};

/// Producer metadata of the single-file creature path. Weapon roots take theirs from an explicit
/// evaluator request.
const CREATURE_PRODUCER_METADATA_BITS: u32 = 0x3E08_888D;

/// Vanilla SuperMutant `MTBehavior.hkb/MTDefault`. The sibling grenade/mine roots differ by only
/// 7-16 ULP because CK samples their otherwise-identical transition at slightly different times.
const SHARED_MT_PRODUCER_METADATA_BITS: u32 = 0x3DDD_DF37;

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

fn f32_member(obj: &HkxObject, name: &str) -> Option<f32> {
    obj.members
        .iter()
        .find(|member| member.name == name)
        .and_then(|member| match member.value {
            HkxValue::F32(value) | HkxValue::Half(value) => Some(value),
            _ => as_i64(&member.value).map(|value| value as f32),
        })
}

fn i64_in(members: &[HkxMember], name: &str) -> Option<i64> {
    members
        .iter()
        .find(|m| m.name == name)
        .and_then(|m| as_i64(&m.value))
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
    obj.members
        .iter()
        .find(|m| m.name == name)
        .map(|m| ptr_targets(&m.value))
        .unwrap_or_default()
}

fn first_ptr(obj: &HkxObject, name: &str) -> Option<usize> {
    ptr_array(obj, name).into_iter().next()
}

/// `variableNames` and `eventNames` of `hkbBehaviorGraphStringData`, index-preserving.
fn collect_string_data(objects: &[HkxObject]) -> (Vec<String>, Vec<String>) {
    fn list(obj: &HkxObject, name: &str) -> Vec<String> {
        array_member(obj, name)
            .map(|items| {
                items
                    .iter()
                    .map(|v| match v {
                        HkxValue::String { value, .. } => value.clone(),
                        _ => String::new(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    for o in objects {
        if o.class_name == "hkbBehaviorGraphStringData" {
            return (list(o, "variableNames"), list(o, "eventNames"));
        }
    }
    (Vec::new(), Vec::new())
}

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

/// The behavior variable bound to `member_path` on `obj` (via its `variableBindingSet`), e.g.
/// `playbackSpeed` -> `WalkForwardSpeedMult`, `startStateId` -> `iWalkDirection`.
fn bound_var(
    obj: &HkxObject,
    member_path: &str,
    objects: &[HkxObject],
    var_names: &[String],
) -> Option<String> {
    let vbs = objects.get(first_ptr(obj, "variableBindingSet")?)?;
    for b in array_member(vbs, "bindings")? {
        let members: &[HkxMember] = match b {
            HkxValue::Pointer(Some(i)) => match objects.get(*i) {
                Some(o) => o.members.as_slice(),
                None => continue,
            },
            _ => match b.as_object_members() {
                Some(ms) => ms,
                None => continue,
            },
        };
        let mp = members
            .iter()
            .find(|m| m.name == "memberPath")
            .and_then(|m| match &m.value {
                HkxValue::String { value, .. } => Some(value.as_str()),
                _ => None,
            });
        if mp == Some(member_path) {
            let vi = i64_in(members, "variableIndex")?;
            return var_names.get(vi as usize).cloned();
        }
    }
    None
}

fn speed_var_of_clip(
    clip: &HkxObject,
    objects: &[HkxObject],
    var_names: &[String],
) -> Option<String> {
    bound_var(clip, "playbackSpeed", objects, var_names)
}

fn selector_var_of_sm(
    sm: &HkxObject,
    objects: &[HkxObject],
    var_names: &[String],
) -> Option<String> {
    bound_var(sm, "startStateId", objects, var_names)
}

fn subtree_has_speed(
    idx: usize,
    objects: &[HkxObject],
    var_names: &[String],
    seen: &mut HashSet<usize>,
) -> bool {
    if !seen.insert(idx) {
        return false;
    }
    let Some(o) = objects.get(idx) else {
        return false;
    };
    if o.class_name == "hkbClipGenerator" {
        return speed_var_of_clip(o, objects, var_names).is_some();
    }
    for f in [
        "generator",
        "pDefaultGenerator",
        "pBlenderGenerator",
        "child",
    ] {
        if let Some(g) = first_ptr(o, f) {
            if subtree_has_speed(g, objects, var_names, seen) {
                return true;
            }
        }
    }
    for f in ["generators", "children", "states", "layers"] {
        for g in ptr_array(o, f) {
            let target = match objects.get(g) {
                Some(go)
                    if matches!(
                        go.class_name.as_str(),
                        "hkbStateMachineStateInfo" | "hkbBlenderGeneratorChild" | "hkbLayer"
                    ) =>
                {
                    match first_ptr(go, "generator") {
                        Some(gg) => gg,
                        None => continue,
                    }
                }
                _ => g,
            };
            if subtree_has_speed(target, objects, var_names, seen) {
                return true;
            }
        }
    }
    false
}

/// Used to exclude the `CameraStateMachine` subtree from weapon SpeedInfo root selection: its
/// sync-idle camera SMs bind `iSyncIdleLocomotion` too, but CK ships no SpeedInfo for them.
fn collect_subtree(idx: usize, objects: &[HkxObject], out: &mut HashSet<usize>) {
    if !out.insert(idx) {
        return;
    }
    let Some(o) = objects.get(idx) else {
        return;
    };
    for f in [
        "generator",
        "pDefaultGenerator",
        "pBlenderGenerator",
        "child",
    ] {
        if let Some(g) = first_ptr(o, f) {
            collect_subtree(g, objects, out);
        }
    }
    for f in ["generators", "children", "states", "layers"] {
        for g in ptr_array(o, f) {
            collect_subtree(g, objects, out);
        }
    }
}

fn descend_to_sm(idx: usize, objects: &[HkxObject], depth: usize) -> Option<usize> {
    if depth > 40 {
        return None;
    }
    let o = objects.get(idx)?;
    match o.class_name.as_str() {
        "hkbStateMachine" => Some(idx),
        "hkbModifierGenerator" => {
            first_ptr(o, "generator").and_then(|g| descend_to_sm(g, objects, depth + 1))
        }
        "DynamicAnimationTaggingGenerator" => {
            first_ptr(o, "pDefaultGenerator").and_then(|g| descend_to_sm(g, objects, depth + 1))
        }
        "BSCyclicBlendTransitionGenerator" => {
            first_ptr(o, "pBlenderGenerator").and_then(|g| descend_to_sm(g, objects, depth + 1))
        }
        "hkbLayerGenerator" => {
            for l in ptr_array(o, "layers") {
                if let Some(g) = objects.get(l).and_then(|lo| first_ptr(lo, "generator")) {
                    if let Some(r) = descend_to_sm(g, objects, depth + 1) {
                        return Some(r);
                    }
                }
            }
            None
        }
        "hkbBlenderGenerator" => {
            for ch in ptr_array(o, "children") {
                if let Some(g) = objects
                    .get(ch)
                    .filter(|c| c.class_name == "hkbBlenderGeneratorChild")
                    .and_then(|c| first_ptr(c, "generator"))
                {
                    if let Some(r) = descend_to_sm(g, objects, depth + 1) {
                        return Some(r);
                    }
                }
            }
            None
        }
        "hkbManualSelectorGenerator" | "hkbPoseMatchingGenerator" => {
            for g in ptr_array(o, "generators") {
                if let Some(r) = descend_to_sm(g, objects, depth + 1) {
                    return Some(r);
                }
            }
            None
        }
        _ => None,
    }
}

fn locomotion_seed_sm(objects: &[HkxObject], var_names: &[String]) -> Option<usize> {
    locomotion_seed_sm_impl(objects, var_names, false)
}

/// Like `locomotion_seed_sm`, but when the default-state chain dead-ends at an SM that still has
/// speed (as in Grafton's `RootBehavior`), continues to the unique speed-bearing child SM
/// (`IdleLocomotion_SM`) that sits off the default path. Fallback only, when the plain seed yields
/// no encodable contour.
fn locomotion_seed_sm_deep(objects: &[HkxObject], var_names: &[String]) -> Option<usize> {
    locomotion_seed_sm_impl(objects, var_names, true)
}

fn locomotion_seed_sm_impl(
    objects: &[HkxObject],
    var_names: &[String],
    follow_dead_end: bool,
) -> Option<usize> {
    let bg = objects
        .iter()
        .find(|o| o.class_name == "hkbBehaviorGraph")?;
    let mut cur = descend_to_sm(first_ptr(bg, "rootGenerator")?, objects, 0);
    let mut seed = None;
    let mut visited = HashSet::new();
    while let Some(sm_idx) = cur {
        if !visited.insert(sm_idx) {
            break;
        }
        if !subtree_has_speed(sm_idx, objects, var_names, &mut HashSet::new()) {
            break;
        }
        seed = Some(sm_idx);
        let sm = &objects[sm_idx];
        let start = i64_member(sm, "startStateId").unwrap_or(0);
        let states = sm_states(sm, objects);
        let default_next = states
            .get(&start)
            .and_then(|&st| first_ptr(&objects[st], "generator"))
            .and_then(|gen_ptr| descend_to_sm(gen_ptr, objects, 0));
        cur = default_next.or_else(|| {
            if !follow_dead_end {
                return None;
            }
            // Ambiguity (0 or more than 1 candidates) leaves the chain stopped.
            let mut speed_children = states
                .values()
                .filter_map(|&st| first_ptr(&objects[st], "generator"))
                .filter_map(|gen_ptr| descend_to_sm(gen_ptr, objects, 0))
                .filter(|&s| {
                    s != sm_idx && subtree_has_speed(s, objects, var_names, &mut HashSet::new())
                });
            let first = speed_children.next()?;
            speed_children.next().is_none().then_some(first)
        });
    }
    seed
}

/// `stateId -> enterEventId` from wildcard and per-state transitions. Wildcards are scanned first
/// so they keep priority when both sources target a state.
fn sm_enter_eventmap(sm: &HkxObject, objects: &[HkxObject]) -> HashMap<i64, i64> {
    let mut m = HashMap::new();
    let mut scan = |transitions: &HkxObject| {
        if let Some(trans) = array_member(transitions, "transitions") {
            for t in trans {
                let members: &[HkxMember] = match t {
                    HkxValue::Pointer(Some(i)) => match objects.get(*i) {
                        Some(o) => o.members.as_slice(),
                        None => continue,
                    },
                    _ => match t.as_object_members() {
                        Some(ms) => ms,
                        None => continue,
                    },
                };
                if let (Some(ev), Some(ts)) =
                    (i64_in(members, "eventId"), i64_in(members, "toStateId"))
                {
                    m.entry(ts).or_insert(ev);
                }
            }
        }
    };
    if let Some(transitions) = first_ptr(sm, "wildcardTransitions").and_then(|i| objects.get(i)) {
        scan(transitions);
    }
    for state_idx in ptr_array(sm, "states") {
        let Some(state) = objects.get(state_idx) else {
            continue;
        };
        if let Some(transitions) = first_ptr(state, "transitions").and_then(|i| objects.get(i)) {
            scan(transitions);
        }
    }
    m
}

fn surviving_count(g: &BehaviorGraph, f: usize, sm_idx: usize) -> usize {
    let mut n = 0;
    for sref in ptr_array(&g.objs(f)[sm_idx], "states") {
        let Some(si) = g.objs(f).get(sref) else {
            continue;
        };
        if si.class_name != "hkbStateMachineStateInfo" {
            continue;
        }
        if let Some(gen_idx) = first_ptr(si, "generator") {
            if subtree_has_speed(gen_idx, g.objs(f), g.vars(f), &mut HashSet::new()) {
                n += 1;
            }
        }
    }
    n
}

#[derive(Clone)]
struct Leaf {
    param: String,
    clip: String,
    cond: String,
    /// `(file, idx)` of the speed-bound `hkbClipGenerator`; its loop clip gives the root motion.
    speed_clip: (usize, usize),
    /// `(file, sm_idx, state_idx, enterEventId)` from root contour SM down to this leaf's state;
    /// file-aware so a chain across a behavior reference resolves each link in its own index space.
    ancestors: Vec<(usize, usize, usize, i64)>,
    /// True when the path from the deepest state to this clip crossed a blender edge. Weapon contours
    /// encode such a leaf's `clip` slot as an empty string; the creature serializer ignores it.
    through_blender: bool,
}

#[derive(Clone)]
enum Node {
    Collection(Vec<Node>),
    Individual(Leaf),
}

/// The per-Individual recursive selector path (the "trailer"); `link` ascends toward the root.
struct Entry {
    state_id: i64,
    link: Option<(String, String, Box<Entry>)>,
}

// A stance SM's locomotion contour descends through `hkbBehaviorReferenceGenerator.behaviorName`
// into another behavior file. Each file has its own variableBindingSet/event/
// `hkbBehaviorGraph.name` index space, so graphs are not merged: every object reference is a
// `(file, idx)` pair and each file keeps its own string data.

/// One parsed behavior file plus its per-file string-index spaces, shared by every subgraph of a
/// race and memoized by disk path in [`behavior_core`].
struct BehaviorCore {
    /// The shared parse: a decoded behavior is ~30x its file size, so it is never copied.
    hkx: Arc<HkxFile>,
    var_names: Vec<String>,
    event_names: Vec<String>,
    graph_name: String,
    root_generator: Option<usize>,
}

impl BehaviorCore {
    fn objects(&self) -> &[HkxObject] {
        self.hkx.objects()
    }
}

struct Behavior {
    core: Arc<BehaviorCore>,
    /// Normalized (`\`-separated) relpath this file was reached by; `behaviorName`s resolve relative to
    /// its parent dir. Empty for a single-file (creature) graph.
    rel: String,
}

static BEHAVIOR_CORES: FileMemo<Option<Arc<BehaviorCore>>> = FileMemo::new();

fn behavior_core(disk: &Path) -> Option<Arc<BehaviorCore>> {
    BEHAVIOR_CORES.get_or_init(&path_key(disk), || {
        let hkx = behavior_packfile(disk)?;
        let objects = hkx.objects();
        let (var_names, event_names) = collect_string_data(objects);
        let graph = objects.iter().find(|o| o.class_name == "hkbBehaviorGraph");
        let graph_name = graph
            .and_then(|o| string_member(o, "name"))
            .unwrap_or_default();
        let root_generator = graph.and_then(|o| first_ptr(o, "rootGenerator"));
        Some(Arc::new(BehaviorCore {
            hkx,
            var_names,
            event_names,
            graph_name,
            root_generator,
        }))
    })
}

pub(super) fn clear_behavior_memo() {
    BEHAVIOR_CORES.clear();
    CLIP_DIRECTORIES.clear();
    DIRECTORY_ENTRIES.clear();
    EVALUATOR_SLICES.clear();
}

struct BehaviorGraph<'a> {
    files: Vec<Behavior>,
    by_rel: HashMap<String, usize>, // lowercased `\`-rel → file id
    roots: &'a [&'a Path],
}

impl<'a> BehaviorGraph<'a> {
    fn objs(&self, f: usize) -> &[HkxObject] {
        self.files[f].core.objects()
    }
    fn vars(&self, f: usize) -> &[String] {
        &self.files[f].core.var_names
    }
    fn evs(&self, f: usize) -> &[String] {
        &self.files[f].core.event_names
    }

    fn resolve(&self, from: usize, behavior_name: &str) -> Option<usize> {
        let rel = join_behavior_rel(&behavior_parent_dir(&self.files[from].rel), behavior_name);
        self.by_rel
            .get(&rel.replace('/', "\\").to_ascii_lowercase())
            .copied()
    }

    fn load_single(core_disk: &Path, roots: &'a [&'a Path]) -> Option<Self> {
        Some(BehaviorGraph {
            files: vec![Behavior {
                core: behavior_core(core_disk)?,
                rel: String::new(),
            }],
            by_rel: HashMap::new(),
            roots,
        })
    }

    /// Also loads every behavior transitively referenced via `hkbBehaviorReferenceGenerator.behaviorName`
    /// (BFS), resolved across `roots`.
    fn load_reachable(core_rel: &str, roots: &'a [&'a Path]) -> Self {
        let mut g = BehaviorGraph {
            files: Vec::new(),
            by_rel: HashMap::new(),
            roots,
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(core_rel.to_string());
        while let Some(rel) = queue.pop_front() {
            let key = rel.replace('/', "\\").to_ascii_lowercase();
            if !seen.insert(key.clone()) {
                continue;
            }
            let Some(disk) = find_behavior_on_disk(&rel, roots) else {
                continue;
            };
            let Some(core) = behavior_core(&disk) else {
                continue;
            };
            let parent = behavior_parent_dir(&rel);
            for o in core.objects() {
                if o.class_name == "hkbBehaviorReferenceGenerator" {
                    if let Some(name) = string_member(o, "behaviorName") {
                        queue.push_back(join_behavior_rel(&parent, &name));
                    }
                }
            }
            let fid = g.files.len();
            g.by_rel.insert(key, fid);
            g.files.push(Behavior { core, rel });
        }
        g
    }

    fn load_reachable_checked(
        core_rel: &str,
        roots: &'a [&'a Path],
    ) -> Result<Self, SpeedInfoProducerError> {
        let mut graph = BehaviorGraph {
            files: Vec::new(),
            by_rel: HashMap::new(),
            roots,
        };
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([core_rel.to_string()]);
        while let Some(rel) = queue.pop_front() {
            let key = rel.replace('/', "\\").to_ascii_lowercase();
            if !seen.insert(key.clone()) {
                continue;
            }
            let disk = find_behavior_on_disk(&rel, roots)
                .ok_or_else(|| SpeedInfoProducerError::BehaviorNotFound(rel.clone()))?;
            let core = behavior_core(&disk)
                .ok_or_else(|| SpeedInfoProducerError::BehaviorDecode(rel.clone()))?;
            let parent = behavior_parent_dir(&rel);
            for object in core.objects() {
                if object.class_name == "hkbBehaviorReferenceGenerator" {
                    let behavior_name = string_member(object, "behaviorName").ok_or(
                        SpeedInfoProducerError::MissingProducerData {
                            behavior_file: graph.files.len(),
                            object_index: 0,
                            field: "behaviorName",
                        },
                    )?;
                    queue.push_back(join_behavior_rel(&parent, &behavior_name));
                }
            }
            let file_id = graph.files.len();
            graph.by_rel.insert(key, file_id);
            graph.files.push(Behavior { core, rel });
        }
        Ok(graph)
    }
}

fn build(
    g: &BehaviorGraph,
    f: usize,
    idx: usize,
    ancestors: Vec<(usize, usize, usize, i64)>,
    ref_depth: usize,
    through_blender: bool,
) -> Option<Node> {
    let o = g.objs(f).get(idx)?;
    match o.class_name.as_str() {
        "hkbClipGenerator" => {
            let param = speed_var_of_clip(o, g.objs(f), g.vars(f))?;
            let &(af, sm_idx, _state_idx, enter_ev) = ancestors.last()?;
            let clip = if enter_ev >= 0 {
                g.evs(af)
                    .get(enter_ev as usize)
                    .cloned()
                    .unwrap_or_default()
            } else {
                string_member(o, "name").unwrap_or_default()
            };
            let cond =
                selector_var_of_sm(&g.objs(af)[sm_idx], g.objs(af), g.vars(af)).unwrap_or_default();
            Some(Node::Individual(Leaf {
                param,
                clip,
                cond,
                speed_clip: (f, idx),
                ancestors,
                through_blender,
            }))
        }
        "hkbStateMachine" => {
            let emap = sm_enter_eventmap(o, g.objs(f));
            let mut kids: Vec<(i64, Node)> = Vec::new();
            for sref in ptr_array(o, "states") {
                let Some(si) = g.objs(f).get(sref) else {
                    continue;
                };
                if si.class_name != "hkbStateMachineStateInfo" {
                    continue;
                }
                let stid = i64_member(si, "stateId").unwrap_or(0);
                let Some(gen_idx) = first_ptr(si, "generator") else {
                    continue;
                };
                let mut anc = ancestors.clone();
                anc.push((f, idx, sref, emap.get(&stid).copied().unwrap_or(-1)));
                if let Some(sub) = build(g, f, gen_idx, anc, ref_depth, false) {
                    kids.push((stid, sub));
                }
            }
            if kids.is_empty() {
                return None;
            }
            kids.sort_by_key(|(s, _)| *s);
            let ch: Vec<Node> = kids.into_iter().map(|(_, n)| n).collect();
            Some(collapse(ch))
        }
        "hkbBehaviorReferenceGenerator" => {
            // Cross-file descent: continue in the referenced behavior's own index space from its graph
            // `rootGenerator`. Ancestors carry their own file ids, so the upper links stay resolvable.
            if ref_depth >= 16 {
                return None; // cyclic / pathologically deep behaviorName chain
            }
            let name = string_member(o, "behaviorName")?;
            let tf = g.resolve(f, &name)?;
            let entry = g.files[tf].core.root_generator?;
            build(g, tf, entry, ancestors, ref_depth + 1, through_blender)
        }
        _ => {
            // Same generator-edge set as `subtree_has_speed`. A stance descends RifleRelaxed_SM ->
            // BSCyclicBlendTransitionGenerator --pBlenderGenerator--> directional blend -> loop clip; without
            // pBlenderGenerator/pDefaultGenerator/layers, `build()` stalls before the locomotion leaves.
            for field in [
                "generators",
                "children",
                "generator",
                "child",
                "pBlenderGenerator",
                "pDefaultGenerator",
                "layers",
            ] {
                let subs: Vec<Node> = ptr_array(o, field)
                    .into_iter()
                    .filter_map(|r| {
                        let crossed_blender = through_blender
                            || matches!(
                                field,
                                "children" | "pBlenderGenerator" | "pDefaultGenerator" | "layers"
                            );
                        build(g, f, r, ancestors.clone(), ref_depth, crossed_blender)
                    })
                    .collect();
                if !subs.is_empty() {
                    return Some(collapse(subs));
                }
            }
            None
        }
    }
}

fn collapse(mut ch: Vec<Node>) -> Node {
    if ch.len() == 1 {
        ch.pop().unwrap()
    } else {
        Node::Collection(ch)
    }
}

fn make_entry(g: &BehaviorGraph, leaf: &Leaf) -> Entry {
    // Entry-chain ceiling is the contour root (first branching SM); unary-collapsed ancestors
    // (e.g. IdleLocomotion_SM, surviving==1) are dropped.
    let anc: Vec<(usize, usize, usize, i64)> = leaf
        .ancestors
        .iter()
        .copied()
        .filter(|a| surviving_count(g, a.0, a.1) > 1)
        .collect();

    if anc.is_empty() {
        return Entry {
            state_id: 0,
            link: None,
        };
    }

    // One trailer per enclosing collection, innermost first, each with its own level's enter event,
    // selector and state id (the flat form CK writes:
    // `E[dir] link(moveBackward/iSyncDirection) E[dir] link(walkStart/iLocomotionSpeedState) E[speed]`).
    // `normalize_entry_links` trims it to the depth the tree allows.
    let level = |index: usize| -> (String, String, i64) {
        let (file, state_machine, state, enter_event) = anc[index];
        let event = if enter_event >= 0 {
            g.evs(file)
                .get(enter_event as usize)
                .cloned()
                .unwrap_or_default()
        } else {
            String::new()
        };
        let selector = selector_var_of_sm(&g.objs(file)[state_machine], g.objs(file), g.vars(file))
            .unwrap_or_default();
        let state_id = i64_member(&g.objs(file)[state], "stateId").unwrap_or(0);
        (event, selector, state_id)
    };

    let innermost = anc.len() - 1;
    let mut entry = Entry {
        state_id: level(0).2,
        link: None,
    };
    for index in 1..anc.len() {
        let outer = level(index - 1);
        entry = Entry {
            state_id: level(index).2,
            link: Some((outer.0, outer.1, Box::new(entry))),
        };
    }
    let own = level(innermost);
    Entry {
        state_id: own.2,
        link: Some((own.0, own.1, Box::new(entry))),
    }
}

fn leaf_basename(animation_name: &str) -> String {
    let norm = animation_name.replace('/', "\\");
    let last = norm.rsplit('\\').next().unwrap_or(&norm);
    match last.rfind('.') {
        Some(d) => &last[..d],
        None => last,
    }
    .to_ascii_lowercase()
}

fn animation_key(animation_name: &str) -> String {
    let normalized = animation_name.replace('/', "\\").to_ascii_lowercase();
    normalized
        .strip_suffix(".hkt")
        .or_else(|| normalized.strip_suffix(".hkx"))
        .unwrap_or(&normalized)
        .to_string()
}

static DIRECTORY_ENTRIES: FileMemo<Arc<HashMap<String, PathBuf>>> = FileMemo::new();

/// `dir`'s entries by ASCII-lowercased name, listed once per run.
fn directory_entries(dir: &Path) -> Arc<HashMap<String, PathBuf>> {
    DIRECTORY_ENTRIES.get_or_init(&path_key(dir), || {
        let mut entries = HashMap::new();
        for path in source_vfs::read_dir(dir).into_iter().flatten() {
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                entries.entry(name.to_ascii_lowercase()).or_insert_with(|| path.clone());
            }
        }
        Arc::new(entries)
    })
}

// Every speed clip that misses re-probes the same base directories from every thread; an uncached
// listing per miss made FNV AnimTextData run for 40+ minutes.
fn resolve_case_insensitive(root: &Path, relative: &Path) -> Option<PathBuf> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let name = component.as_os_str().to_str()?.to_ascii_lowercase();
        current = directory_entries(&current).get(&name)?.clone();
    }
    Some(current)
}

fn declared_animation_path(animation_name: &str, sapt: &str) -> Option<PathBuf> {
    let animation_components = animation_name
        .replace('/', "\\")
        .split('\\')
        .map(str::to_string)
        .collect::<Vec<_>>();
    let animation_root = animation_components
        .iter()
        .position(|component| component.eq_ignore_ascii_case("Animations"))?;
    let mut relative = PathBuf::new();
    for component in sapt
        .trim_end_matches(['\r', '\n', ' '])
        .replace('/', "\\")
        .split('\\')
    {
        relative.push(component);
        if component.eq_ignore_ascii_case("Animations") {
            break;
        }
    }
    if !relative
        .components()
        .any(|component| component.as_os_str().eq_ignore_ascii_case("Animations"))
    {
        return None;
    }
    for component in &animation_components[animation_root + 1..] {
        relative.push(component);
    }
    relative.set_extension("hkx");
    Some(relative)
}

static CLIP_DIRECTORIES: FileMemo<Arc<HashMap<String, PathBuf>>> = FileMemo::new();

/// The `.hkx` whose stem equals `leaf`, directly inside `dir` (non-recursive, case-insensitive):
/// the SAPT-override match, resolved at the SAPT dir rather than re-anchored at the base
/// `Animations` root.
fn find_clip_stem_in_dir(root: &Path, dir: &str, leaf: &str) -> Option<PathBuf> {
    let clips = CLIP_DIRECTORIES.get_or_init(&path_key(&root.join(dir)), || {
        let mut clips = HashMap::new();
        if let Some(disk_dir) = resolve_case_insensitive(root, Path::new(dir))
            && let Ok(entries) = source_vfs::read_dir(disk_dir)
        {
            for path in entries {
                if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("hkx"))
                    && source_vfs::is_file(&path)
                    && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
                {
                    clips.entry(stem.to_ascii_lowercase()).or_insert(path);
                }
            }
        }
        Arc::new(clips)
    });
    clips.get(&leaf.to_ascii_lowercase()).cloned()
}

/// Resolves a speed clip's `animationName` to the on-disk `.hkx` along the subgraph SAPT chain.
/// `roots` is searched in order per SAPT dir (mod first, then base for weapons); the SAPT chain is
/// the outer override-priority loop. Creature callers pass `&[mod]`.
///
/// The clip's basename is looked up in every SAPT dir first (nearest wins), before the
/// declared-path rebuild: `declared_animation_path` re-anchors the name at the base `Animations`
/// root, which would shadow an injured/override clip (the injured MegaSloth RunForward is a
/// limp-run ~3x slower than base).
fn clip_loop_path(clip: &HkxObject, roots: &[&Path], sapt_chain: &[String]) -> Option<PathBuf> {
    let animation_name = string_member(clip, "animationName")?;
    let leaf = leaf_basename(&animation_name);
    for sapt in sapt_chain {
        let dir = sapt.trim_end_matches(['\r', '\n', ' ']).replace('\\', "/");
        for root in roots {
            if let Some(p) = find_clip_stem_in_dir(root, &dir, &leaf) {
                return Some(p);
            }
        }
    }
    // Phase 2, only once the chain is exhausted: the graph's own declared path re-rooted onto the
    // SAPT's prefix up to `Animations`. It must not be interleaved into phase 1:
    // `declared_animation_path` ignores everything in the SAPT after `Animations`, so on an
    // `Actors\Character\Animations\...` chain every entry yields the same path and would resolve on
    // entry 1, giving rifle and pistol grips one shared contour. The loop stays because the prefix
    // differs across chains rooted at another actor.
    for sapt in sapt_chain {
        for root in roots {
            if let Some(relative) = declared_animation_path(&animation_name, sapt)
                && let Some(path) = resolve_case_insensitive(root, &relative)
                && source_vfs::is_file(&path)
            {
                return Some(path);
            }
        }
    }
    None
}

/// `(value, direction)` from a loop clip: `value = |D|/duration`, `dir = normalize3(D)`, D the
/// binary reference frame's final displacement (true f32; the `%f` XML's 1-ULP-low duration
/// pushes the value off).
fn value_dir(loop_clip: &Path) -> Option<(f32, [f32; 3])> {
    let rf = extract_baked_reference_frame(loop_clip)?;
    let last = rf.samples.last()?;
    let (dx, dy, dz) = (last[0], last[1], last[2]);
    let mag = (dx * dx + dy * dy + dz * dz).sqrt();
    if rf.duration == 0.0 {
        return None;
    }
    let value = mag / rf.duration;
    let inv = if mag != 0.0 { 1.0 / mag } else { 0.0 };
    Some((value, [dx * inv, dy * inv, dz * inv]))
}

fn creature_contour(node: &Node, g: &BehaviorGraph, sapt_chain: &[String]) -> Option<Contour> {
    match node {
        Node::Collection(ch) => {
            let children: Option<Vec<Contour>> = ch
                .iter()
                .map(|child| creature_contour(child, g, sapt_chain))
                .collect();
            Some(Contour::Collection(CollectionContour {
                children: children?,
            }))
        }
        Node::Individual(leaf) => {
            let (cf, ci) = leaf.speed_clip;
            let loop_clip = clip_loop_path(&g.objs(cf)[ci], g.roots, sapt_chain)?;
            let (speed, direction) = value_dir(&loop_clip)?;
            Some(Contour::Individual(IndividualContour {
                direction,
                parameter: leaf.param.clone(),
                speed,
                clip: leaf.clip.clone(),
                condition: leaf.cond.clone(),
                entry: contour_entry(&make_entry(g, leaf)),
            }))
        }
    }
}

struct ResolvedLeaf {
    source: Leaf,
    dir: [f32; 3],
}

enum ResolvedNode {
    Collection(Vec<ResolvedNode>),
    Individual(ResolvedLeaf),
}

/// Resolves weapon root motion leaf by leaf. A missing variant removes only that leaf; empty
/// collections disappear, and a root is rejected only when no leaves remain.
fn resolve_weapon_node(
    node: &Node,
    g: &BehaviorGraph,
    sapt_chain: &[String],
) -> Option<ResolvedNode> {
    match node {
        Node::Collection(children) => {
            let mut resolved: Vec<ResolvedNode> = children
                .iter()
                .filter_map(|child| resolve_weapon_node(child, g, sapt_chain))
                .collect();
            match resolved.len() {
                0 => None,
                1 => resolved.pop(),
                _ => Some(ResolvedNode::Collection(resolved)),
            }
        }
        Node::Individual(source) => {
            let (file, clip_idx) = source.speed_clip;
            let loop_clip = clip_loop_path(&g.objs(file)[clip_idx], g.roots, sapt_chain)?;
            let (_, dir) = value_dir(&loop_clip)?;
            Some(ResolvedNode::Individual(ResolvedLeaf {
                source: source.clone(),
                dir,
            }))
        }
    }
}

fn resolve_mt_locomotion(
    node: &Node,
    g: &BehaviorGraph,
    sapt_chain: &[String],
) -> Option<ResolvedNode> {
    fn collect<'node>(node: &'node Node, leaves: &mut Vec<&'node Leaf>) {
        match node {
            Node::Collection(children) => {
                for child in children {
                    collect(child, leaves);
                }
            }
            Node::Individual(leaf) => leaves.push(leaf),
        }
    }

    let mut leaves = Vec::new();
    collect(node, &mut leaves);
    let children: Vec<ResolvedNode> = ["WalkSpeedMult", "JogSpeedMult", "RunSpeedMult"]
        .into_iter()
        .filter_map(|parameter| {
            leaves
                .iter()
                .filter(|leaf| leaf.param.eq_ignore_ascii_case(parameter))
                .find_map(|leaf| {
                    resolve_weapon_node(&Node::Individual((*leaf).clone()), g, sapt_chain)
                })
        })
        .collect();
    (children.len() > 1).then_some(ResolvedNode::Collection(children))
}

struct DirectionalParent {
    state_id: i64,
    enter_event: String,
    selector: String,
}

struct DirectionalContext {
    key: (usize, usize, i64),
    state_id: i64,
    start_state_id: i64,
    enter_event: String,
    selector: String,
    parent: Option<DirectionalParent>,
    world_center_angle: f32,
}

fn directional_context(g: &BehaviorGraph, leaf: &Leaf) -> Option<DirectionalContext> {
    if !leaf.through_blender {
        return None;
    }
    // `rposition` takes the innermost match, so a direction state machine wins over the speed-state
    // one outside it. `iLocomotionSpeedState` is the fallback for collections whose directions come
    // from a blender with no direction SM (the walk collection, keyed `walkStart|iLocomotionSpeedState`
    // in vanilla). An unresolved collection keeps source order and gets no chained entry, and since
    // the engine bins every child against the first collection's order, it misaligns all of them.
    let dir_pos = leaf.ancestors.iter().rposition(|(f, sm_idx, _, _)| {
        matches!(
            selector_var_of_sm(&g.objs(*f)[*sm_idx], g.objs(*f), g.vars(*f)).as_deref(),
            Some("iSyncDirection" | "iSyncRunDirection" | "iLocomotionSpeedState")
        )
    })?;
    let (file, sm_idx, state_idx, enter_event_id) = leaf.ancestors[dir_pos];
    let state_id = i64_member(&g.objs(file)[state_idx], "stateId")?;
    let start_state_id = i64_member(&g.objs(file)[sm_idx], "startStateId").unwrap_or(0);
    let enter_event = g
        .evs(file)
        .get(usize::try_from(enter_event_id).ok()?)?
        .clone();
    if enter_event.is_empty() {
        return None;
    }
    let selector = selector_var_of_sm(&g.objs(file)[sm_idx], g.objs(file), g.vars(file))?;
    let states: Vec<i64> = sm_states(&g.objs(file)[sm_idx], g.objs(file))
        .into_keys()
        .collect();
    let ordinal = states.iter().position(|candidate| *candidate == state_id)?;
    let world_center_angle =
        std::f32::consts::FRAC_PI_2 - ordinal as f32 * std::f32::consts::TAU / states.len() as f32;

    let parent = leaf.ancestors[..dir_pos].iter().rev().find_map(
        |(pf, psm_idx, pstate_idx, penter_event_id)| {
            let pselector = selector_var_of_sm(&g.objs(*pf)[*psm_idx], g.objs(*pf), g.vars(*pf))?;
            if pselector != "iLocomotionSpeedState" {
                return None;
            }
            let pstate_id = i64_member(&g.objs(*pf)[*pstate_idx], "stateId")?;
            let penter_event = g
                .evs(*pf)
                .get(usize::try_from(*penter_event_id).ok()?)?
                .clone();
            if penter_event.is_empty() {
                return None;
            }
            Some(DirectionalParent {
                state_id: pstate_id,
                enter_event: penter_event,
                selector: pselector,
            })
        },
    );

    Some(DirectionalContext {
        key: (file, sm_idx, state_id),
        state_id,
        start_state_id,
        enter_event,
        selector,
        parent,
        world_center_angle,
    })
}

fn directional_entry(context: &DirectionalContext, is_last: bool) -> Option<Entry> {
    let terminal = Entry {
        state_id: context.state_id,
        link: None,
    };
    if !is_last {
        return Some(terminal);
    }
    let parent = if context.state_id == context.start_state_id {
        terminal
    } else {
        let parent = context.parent.as_ref()?;
        Entry {
            state_id: context.state_id,
            link: Some((
                parent.enter_event.clone(),
                parent.selector.clone(),
                Box::new(Entry {
                    state_id: parent.state_id,
                    link: None,
                }),
            )),
        }
    };
    Some(Entry {
        state_id: context.state_id,
        link: Some((
            context.enter_event.clone(),
            context.selector.clone(),
            Box::new(parent),
        )),
    })
}

/// Unwraps heading around the forward/backward arc's center before descending-angle order, so the
/// transition-seam endpoint stays last on both arcs (e.g. +135 degrees is -225 on the back arc).
fn directional_angle(leaf: &ResolvedLeaf, context: &DirectionalContext) -> f32 {
    let center = context.world_center_angle;
    let mut angle = leaf.dir[1].atan2(leaf.dir[0]);
    while angle < center - std::f32::consts::PI {
        angle += std::f32::consts::TAU;
    }
    while angle >= center + std::f32::consts::PI {
        angle -= std::f32::consts::TAU;
    }
    angle
}

/// Encodes one subgraph's `AnimationSpeedInfo` body from an explicit locomotion-SM `seed`; `None`
/// if the seed has no name, the contour is not a `Collection`, or a loop clip's root motion is
/// missing. The encode error is swallowed so the caller can try an alternate seed.
fn speed_info_body_for_seed(
    g: &BehaviorGraph,
    seed: usize,
    graph_name: &str,
    sapt_chain: &[String],
) -> Option<Vec<u8>> {
    let sm_name = string_member(&g.objs(0)[seed], "name")?;
    let sm_path = format!("{graph_name}/{sm_name}");
    let tree = build(g, 0, seed, Vec::new(), 0, false)?;
    let contour = creature_contour(&tree, g, sapt_chain)?;
    if !matches!(contour, Contour::Collection(_)) {
        return None;
    }
    encode_speed_info(&SpeedInfoFile {
        roots: vec![SpeedInfoRoot {
            state_machine_path: sm_path,
            contour,
            metadata: RootMetadata::Collection(CollectionRootMetadata {
                center_mode: CenterMode::PiCentered,
                producer: ContourEntry {
                    state_id: -1,
                    value: f32::from_bits(CREATURE_PRODUCER_METADATA_BITS),
                    link: None,
                },
            }),
        }],
    })
    .ok()
}

/// Builds one subgraph's `AnimationSpeedInfo` body, or `None` for a non-locomotion creature or
/// when a loop clip's root motion is missing (no file rather than a wrong one). The primary seed is
/// the default-state-chain locomotion SM; when that dead-ends at a container SM with an invalid
/// contour (Grafton: `RootBehavior` -> `InvalidEntryLink`), the deep seed is tried. A seed that
/// never yields an encodable contour is reported as a warning.
pub fn build_speed_info_body(
    core_behavior_disk: &Path,
    roots: &[&Path],
    sapt_chain: &[String],
) -> Option<Vec<u8>> {
    let g = BehaviorGraph::load_single(core_behavior_disk, roots)?;
    let graph_name = g.files[0].core.graph_name.clone();
    if graph_name.is_empty() {
        return None;
    }
    let primary = locomotion_seed_sm(g.objs(0), g.vars(0));
    let deep = locomotion_seed_sm_deep(g.objs(0), g.vars(0));
    for seed in primary
        .into_iter()
        .chain(deep.filter(|&d| Some(d) != primary))
    {
        if let Some(body) = speed_info_body_for_seed(&g, seed, &graph_name, sapt_chain) {
            return Some(body);
        }
    }
    // No seed produced an encodable contour: warn, and leave the file absent so the engine falls back
    // to the Offsets locomotion loops.
    if primary.is_some() || deep.is_some() {
        eprintln!(
            "AnimationSpeedInfo: no encodable locomotion contour for {} ({graph_name}); \
             emitting no SpeedInfo (locomotion loops remain in Offsets)",
            core_behavior_disk.display()
        );
    }
    None
}

// Weapon / character path: the locomotion contour lives in a base-game behavior referenced by the
// (also base-game) core behavior, so the single-file, mod-only `build_speed_info_body` can't
// reach it. The single-file contour runs on each reachable behavior with its own string data and
// graph name (`WeaponBehavior.hkb`), resolving loop clips across `[mod, base]`.

/// Drops `Behaviors\X.hkx`, giving the `Actors\<Race>` dir a `behaviorName` is relative to.
fn behavior_parent_dir(rel: &str) -> String {
    let norm = rel.replace('/', "\\");
    let parts: Vec<&str> = norm.split('\\').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        parts[..parts.len() - 2].join("\\")
    } else {
        String::new()
    }
}

fn join_behavior_rel(parent: &str, name: &str) -> String {
    let name = name.replace('/', "\\");
    if parent.is_empty() {
        name
    } else {
        format!("{parent}\\{name}")
    }
}

fn find_behavior_on_disk(rel: &str, roots: &[&Path]) -> Option<PathBuf> {
    for root in roots {
        let p = root.join(rel.replace('\\', "/"));
        if source_vfs::is_file(&p) {
            return Some(p);
        }
    }
    None
}

fn locomotion_only(node: Node) -> Option<Node> {
    match node {
        Node::Collection(children) => {
            let mut filtered: Vec<Node> = children.into_iter().filter_map(locomotion_only).collect();
            match filtered.len() {
                0 => None,
                1 => filtered.pop(),
                _ => Some(Node::Collection(filtered)),
            }
        }
        Node::Individual(leaf) => {
            let parameter = leaf.param.to_ascii_lowercase();
            (parameter.starts_with("flocomotion") && parameter.ends_with("playbackspeed"))
                .then_some(Node::Individual(leaf))
        }
    }
}

fn generator_children(object: &HkxObject) -> Vec<usize> {
    let mut children = Vec::new();
    for field in [
        "generator",
        "pDefaultGenerator",
        "pBlenderGenerator",
        "child",
        "generators",
        "children",
        "states",
        "layers",
    ] {
        children.extend(ptr_array(object, field));
    }
    children
}

struct LocomotionRootCandidate<'a> {
    file: usize,
    state_machine: usize,
    state_machine_path: String,
    tree: &'a Node,
    sampled_source: Option<&'a SampledSource>,
}

fn subtree_contains_object(objects: &[HkxObject], root: usize, target: usize) -> bool {
    let mut pending = vec![root];
    let mut seen = HashSet::new();
    while let Some(index) = pending.pop() {
        if index == target {
            return true;
        }
        if seen.insert(index)
            && let Some(object) = objects.get(index)
        {
            pending.extend(generator_children(object));
        }
    }
    false
}

fn is_overlay_shadow_root(graph: &BehaviorGraph, file: usize, state_machine: usize) -> bool {
    for state in sm_states(&graph.objs(file)[state_machine], graph.objs(file)).into_values() {
        let Some(generator) = first_ptr(&graph.objs(file)[state], "generator") else {
            continue;
        };
        let blender = &graph.objs(file)[generator];
        if blender.class_name != "hkbBlenderGenerator" {
            continue;
        }
        let generators: Vec<usize> = ptr_array(blender, "children")
            .into_iter()
            .filter_map(|child| first_ptr(&graph.objs(file)[child], "generator"))
            .collect();
        let locomotion: Vec<usize> = generators
            .iter()
            .copied()
            .filter(|child| {
                subtree_has_speed(
                    *child,
                    graph.objs(file),
                    graph.vars(file),
                    &mut HashSet::new(),
                )
            })
            .collect();
        if let [locomotion] = locomotion.as_slice()
            && graph.objs(file)[*locomotion].class_name != "hkbStateMachine"
            && generators
                .iter()
                .filter(|generator| *generator != locomotion)
                .all(|generator| graph.objs(file)[*generator].class_name == "hkbStateMachine")
        {
            return true;
        }
    }
    false
}

/// Removes only roots shadowed by source state-machine parentage or by a state-machine overlay
/// around a shared locomotion branch. Animation-clip sets are not compared.
fn remove_shadowed_sampled_roots(
    candidates: &mut Vec<LocomotionRootCandidate>,
    graph: &BehaviorGraph,
) {
    let enclosing: HashSet<(usize, usize)> = candidates
        .iter()
        .filter(|candidate| {
            candidate.sampled_source.is_some()
                && candidates.iter().any(|other| {
                    candidate.state_machine != other.state_machine
                        && candidate.file == other.file
                        && other.sampled_source.is_some()
                        && subtree_contains_object(
                            graph.objs(candidate.file),
                            candidate.state_machine,
                            other.state_machine,
                        )
                })
        })
        .map(|candidate| (candidate.file, candidate.state_machine))
        .collect();
    candidates.retain(|candidate| {
        if enclosing.contains(&(candidate.file, candidate.state_machine)) {
            return false;
        }
        candidate.sampled_source.is_none()
            || !is_overlay_shadow_root(graph, candidate.file, candidate.state_machine)
    });
}

#[derive(Clone)]
struct SourceStateSelection {
    file: usize,
    state_machine: usize,
    state: usize,
}

/// Replays state selections from the outer graph toward the sampled/leaf generator. An explicit
/// state override activates the destination directly; the evaluator then emits that state's enter
/// notifications.
fn state_replay(g: &BehaviorGraph, states: &[SourceStateSelection]) -> Vec<BehaviorReplay> {
    let mut replay = Vec::<BehaviorReplay>::new();
    for selection in states {
        let state_id = i64_member(&g.objs(selection.file)[selection.state], "stateId")
            .unwrap_or_default() as i32;
        let owner = BehaviorGraphOwner {
            behavior_file: selection.file,
            relative_path: g.files[selection.file].rel.clone(),
            graph_name: g.files[selection.file].core.graph_name.clone(),
        };
        if replay.last().is_none_or(|segment| segment.owner != owner) {
            replay.push(BehaviorReplay {
                owner,
                root: GeneratorSelector::ObjectIndex(selection.state_machine),
                actions: Vec::new(),
            });
        }
        let actions = &mut replay.last_mut().unwrap().actions;
        if let Some(variable) = selector_var_of_sm(
            &g.objs(selection.file)[selection.state_machine],
            g.objs(selection.file),
            g.vars(selection.file),
        ) {
            actions.push(PathAction::SetVariable {
                name: variable,
                value: EvaluatorVariableValue::Int(state_id),
            });
        }
        actions.push(PathAction::SetState {
            state_machine: GeneratorSelector::ObjectIndex(selection.state_machine),
            state_id,
        });
    }
    replay
}

fn leaf_state_selections(leaf: &Leaf) -> Vec<SourceStateSelection> {
    leaf.ancestors
        .iter()
        .map(|(file, state_machine, state, _)| SourceStateSelection {
            file: *file,
            state_machine: *state_machine,
            state: *state,
        })
        .collect()
}

fn contour_entry(entry: &Entry) -> ContourEntry {
    ContourEntry {
        state_id: entry.state_id as i32,
        value: 0.0,
        link: entry
            .link
            .as_ref()
            .map(|(event, variable, next)| ContourEntryLink {
                event: event.clone(),
                variable: variable.clone(),
                next: Box::new(contour_entry(next)),
            }),
    }
}

struct RecipeBuilder<'graph, 'roots> {
    graph: &'graph BehaviorGraph<'roots>,
    sapt_chain: &'graph [String],
    records: Vec<ProducerRecord>,
    requests: Vec<EvaluationRequest>,
}

impl<'graph, 'roots> RecipeBuilder<'graph, 'roots> {
    fn record(
        &mut self,
        class: ProducerClass,
        parentage: RecipeRecordParentage,
        source_file: usize,
        source_object: usize,
    ) -> Result<RecipeRecordHandle, SpeedInfoProducerError> {
        let handle = u32::try_from(self.records.len())
            .map(RecipeRecordHandle)
            .map_err(|_| SpeedInfoProducerError::RecordHandleOverflow)?;
        let recipe_ordinal = handle.0;
        self.records.push(ProducerRecord {
            handle,
            recipe_ordinal,
            class,
            parentage,
            source_file,
            source_object,
        });
        Ok(handle)
    }

    fn request(
        &mut self,
        request: EvaluationRequest,
    ) -> Result<EvaluationRequestId, SpeedInfoProducerError> {
        let id = u32::try_from(self.requests.len())
            .map(EvaluationRequestId)
            .map_err(|_| SpeedInfoProducerError::RequestIdOverflow)?;
        self.requests.push(request);
        Ok(id)
    }

    fn individual(
        &mut self,
        leaf: &ResolvedLeaf,
        parent: RecipeRecordHandle,
        entry: ContourEntry,
    ) -> Result<RecipeContour, SpeedInfoProducerError> {
        let (file, clip_index) = leaf.source.speed_clip;
        let clip = &self.graph.objs(file)[clip_index];
        let animation_name = string_member(clip, "animationName").ok_or(
            SpeedInfoProducerError::MissingProducerData {
                behavior_file: file,
                object_index: clip_index,
                field: "animationName",
            },
        )?;
        let animation_path = clip_loop_path(clip, self.graph.roots, self.sapt_chain)
            .ok_or_else(|| SpeedInfoProducerError::BehaviorNotFound(animation_name.clone()))?;
        let record = self.record(
            ProducerClass::Individual,
            RecipeRecordParentage::Child { parent },
            file,
            clip_index,
        )?;
        let replay = state_replay(self.graph, &leaf_state_selections(&leaf.source));
        let evaluation = self.request(EvaluationRequest::Individual(IndividualEvaluation {
            record,
            animation_name,
            animation_path,
            playback_parameter: Some(leaf.source.param.clone()),
            replay,
        }))?;
        Ok(RecipeContour::Individual {
            record,
            parameter: leaf.source.param.clone(),
            clip: if leaf.source.through_blender {
                String::new()
            } else {
                leaf.source.clip.clone()
            },
            condition: leaf.source.cond.clone(),
            entry: RecipeEntry::Selector(entry),
            evaluation,
        })
    }

    fn resolved_node(
        &mut self,
        node: &ResolvedNode,
        parentage: RecipeRecordParentage,
        source_file: usize,
        source_object: usize,
    ) -> Result<RecipeContour, SpeedInfoProducerError> {
        match node {
            ResolvedNode::Collection(children) => {
                let record = self.record(
                    ProducerClass::Collection,
                    parentage,
                    source_file,
                    source_object,
                )?;
                let directional: Option<(DirectionalContext, Vec<&ResolvedLeaf>)> = (|| {
                    let mut leaves = Vec::with_capacity(children.len());
                    let mut first_context = None;
                    for child in children {
                        let ResolvedNode::Individual(leaf) = child else {
                            return None;
                        };
                        let context = directional_context(self.graph, &leaf.source)?;
                        if first_context
                            .as_ref()
                            .is_some_and(|first: &DirectionalContext| first.key != context.key)
                        {
                            return None;
                        }
                        first_context.get_or_insert(context);
                        leaves.push(leaf);
                    }
                    let context = first_context?;
                    directional_entry(&context, true)?;
                    Some((context, leaves))
                })(
                );
                let mut recipe_children = Vec::with_capacity(children.len());
                if let Some((context, mut leaves)) = directional {
                    leaves.sort_by(|a, b| {
                        directional_angle(b, &context).total_cmp(&directional_angle(a, &context))
                    });
                    // Vanilla almost never puts two children of one collection on the same angle (0.76% of
                    // collections, all lean triplets). Converted ones can (the MT alias table points both diagonals
                    // of a pair at one cardinal clip), and a repeated angle leaves the fan unbinnable so the engine
                    // falls back to the walk contour mid-combat. Duplicates share a clip and speed, so keeping the
                    // first loses nothing.
                    let mut kept_angles: Vec<f32> = Vec::with_capacity(leaves.len());
                    leaves.retain(|leaf| {
                        let angle = directional_angle(leaf, &context);
                        if kept_angles.iter().any(|kept| (kept - angle).abs() < 1e-3) {
                            return false;
                        }
                        kept_angles.push(angle);
                        true
                    });
                    let last = leaves.len().saturating_sub(1);
                    for (index, leaf) in leaves.into_iter().enumerate() {
                        let entry = directional_entry(&context, index == last).ok_or(
                            SpeedInfoProducerError::MissingProducerData {
                                behavior_file: source_file,
                                object_index: source_object,
                                field: "directional entry",
                            },
                        )?;
                        recipe_children.push(self.individual(
                            leaf,
                            record,
                            contour_entry(&entry),
                        )?);
                    }
                } else {
                    for child in children {
                        recipe_children.push(self.resolved_node(
                            child,
                            RecipeRecordParentage::Child { parent: record },
                            source_file,
                            source_object,
                        )?);
                    }
                }
                Ok(RecipeContour::Collection {
                    record,
                    children: recipe_children,
                })
            }
            ResolvedNode::Individual(leaf) => {
                let RecipeRecordParentage::Child { parent } = parentage else {
                    return Err(SpeedInfoProducerError::MissingProducerData {
                        behavior_file: source_file,
                        object_index: source_object,
                        field: "Individual parent record",
                    });
                };
                let entry = directional_context(self.graph, &leaf.source)
                    .and_then(|context| directional_entry(&context, true))
                    .map(|entry| contour_entry(&entry))
                    .unwrap_or_else(|| contour_entry(&make_entry(self.graph, &leaf.source)));
                self.individual(leaf, parent, entry)
            }
        }
    }

    fn root_metadata(
        &mut self,
        record: RecipeRecordHandle,
        replay: Vec<BehaviorReplay>,
    ) -> Result<EvaluationRequestId, SpeedInfoProducerError> {
        self.request(EvaluationRequest::RootMetadata(RootMetadataEvaluation {
            record,
            replay,
        }))
    }
}

fn first_resolved_leaf(node: &ResolvedNode) -> Option<&ResolvedLeaf> {
    match node {
        ResolvedNode::Collection(children) => children.iter().find_map(first_resolved_leaf),
        ResolvedNode::Individual(leaf) => Some(leaf),
    }
}

struct SampledDirectionSource {
    state: usize,
    transition_event: String,
    direction_blender: usize,
    direction_variable: String,
    speed_variable: String,
    speed_min: f32,
    speed_max: f32,
    direction_min: f32,
    direction_max: f32,
    center_mode: CenterMode,
    lower_animation_names: HashSet<String>,
    summary_clips: Vec<usize>,
}

struct SampledSource {
    file: usize,
    speed_state_machine: usize,
    speed_state: usize,
    direction_state_machine: usize,
    direction_selector: String,
    directions: Vec<SampledDirectionSource>,
}

fn transition_event_for_state(
    g: &BehaviorGraph,
    file: usize,
    state_machine: usize,
    state: usize,
) -> Option<String> {
    let state_id = i64_member(&g.objs(file)[state], "stateId")?;
    let event_id = *sm_enter_eventmap(&g.objs(file)[state_machine], g.objs(file)).get(&state_id)?;
    usize::try_from(event_id)
        .ok()
        .and_then(|index| g.evs(file).get(index))
        .filter(|event| !event.is_empty())
        .cloned()
}

/// Slack when deciding whether a direction fan sits on heading 0 or already wraps the whole circle.
const CENTER_TOLERANCE: f32 = std::f32::consts::PI / 72.0;

/// `hkbBlenderGenerator::FLAG_IS_PARAMETRIC_BLEND_CYCLIC`. FO4's blender flags are renumbered
/// against stock Havok, where this bit means something else.
const BLENDER_FLAG_PARAMETRIC_BLEND_CYCLIC: i64 = 0x20;

fn wrap_signed(angle: f32) -> f32 {
    let wrapped = angle.rem_euclid(std::f32::consts::TAU);
    if wrapped > std::f32::consts::PI {
        wrapped - std::f32::consts::TAU
    } else {
        wrapped
    }
}

fn cyclic_distance(value: f32, center: f32) -> f32 {
    let delta = (value - center).rem_euclid(std::f32::consts::TAU);
    delta.min(std::f32::consts::TAU - delta)
}

fn sampled_direction_source(
    g: &BehaviorGraph,
    file: usize,
    direction_state_machine: usize,
    state: usize,
) -> Option<SampledDirectionSource> {
    let transition_event = transition_event_for_state(g, file, direction_state_machine, state)?;
    let generator = first_ptr(&g.objs(file)[state], "generator")?;
    let mut cyclic = Vec::new();
    collect_objects_of_class(
        g.objs(file),
        generator,
        "BSCyclicBlendTransitionGenerator",
        &mut HashSet::new(),
        &mut cyclic,
    );
    for cyclic_index in cyclic {
        let direction_variable = bound_var(
            &g.objs(file)[cyclic_index],
            "fBlendParameter",
            g.objs(file),
            g.vars(file),
        )?;
        let direction_blender = first_ptr(&g.objs(file)[cyclic_index], "pBlenderGenerator")?;
        let direction_children = ptr_array(&g.objs(file)[direction_blender], "children");
        if direction_children.is_empty() {
            continue;
        }
        let mut speed_variable = None;
        let mut speed_min = f32::INFINITY;
        let mut speed_max = f32::NEG_INFINITY;
        let mut lower_animation_names = HashSet::new();
        let mut summary_clips = Vec::new();
        let mut direction_weights = Vec::new();
        let mut valid = true;
        for direction_child in direction_children {
            let direction_child = g
                .objs(file)
                .get(direction_child)
                .filter(|child| child.class_name == "hkbBlenderGeneratorChild");
            let Some(direction_child) = direction_child else {
                valid = false;
                break;
            };
            let Some(direction_weight) = f32_member(direction_child, "weight") else {
                valid = false;
                break;
            };
            direction_weights.push(direction_weight);
            let speed_blender = first_ptr(direction_child, "generator");
            let Some(speed_blender) = speed_blender
                .filter(|index| g.objs(file)[*index].class_name == "hkbBlenderGenerator")
            else {
                valid = false;
                break;
            };
            let Some(variable) = bound_var(
                &g.objs(file)[speed_blender],
                "blendParameter",
                g.objs(file),
                g.vars(file),
            ) else {
                valid = false;
                break;
            };
            if speed_variable
                .as_ref()
                .is_some_and(|known| known != &variable)
            {
                valid = false;
                break;
            }
            speed_variable.get_or_insert(variable);
            let mut endpoints = Vec::new();
            for speed_child in ptr_array(&g.objs(file)[speed_blender], "children") {
                let Some(child) = g.objs(file).get(speed_child) else {
                    valid = false;
                    break;
                };
                let Some(weight) = f32_member(child, "weight") else {
                    valid = false;
                    break;
                };
                speed_min = speed_min.min(weight);
                speed_max = speed_max.max(weight);
                let generator = first_ptr(child, "generator")?;
                endpoints.push((weight, generator));
                let mut clips = Vec::new();
                collect_clips_in_order(g.objs(file), generator, &mut HashSet::new(), &mut clips);
                summary_clips.extend(clips);
            }
            let Some((_, lower_generator)) = endpoints
                .into_iter()
                .min_by(|left, right| left.0.total_cmp(&right.0))
            else {
                valid = false;
                break;
            };
            let mut clips = Vec::new();
            collect_clips_in_order(
                g.objs(file),
                lower_generator,
                &mut HashSet::new(),
                &mut clips,
            );
            lower_animation_names.extend(clips.into_iter().filter_map(|clip| {
                string_member(&g.objs(file)[clip], "animationName").map(|name| leaf_basename(&name))
            }));
        }
        if !valid || !speed_min.is_finite() || !speed_max.is_finite() {
            continue;
        }
        // The direction fan, verbatim from CK. A child's heading is `weight * TAU`; the fan is wrapped
        // into [-PI, PI] only when some child already sits on heading 0, and a cyclic blender whose
        // remaining gap is no wider than its average step covers the whole circle. Not
        // `PI/2 - TAU * weight`: that mirrors the fan, which only `CombatWalk*` (weights symmetric about
        // 0.125) survives; vanilla `RelaxedWalkBackward` is pi-centred over [1.5645, 4.7061].
        let child_count = direction_weights.len();
        let has_zero_child = direction_weights
            .iter()
            .any(|weight| cyclic_distance(weight * std::f32::consts::TAU, 0.0) < CENTER_TOLERANCE);
        let angles = direction_weights.iter().map(|weight| {
            let angle = weight * std::f32::consts::TAU;
            if has_zero_child {
                wrap_signed(angle)
            } else {
                angle
            }
        });
        let (mut direction_min, mut direction_max) = angles
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(low, high), angle| {
                (low.min(angle), high.max(angle))
            });
        if !direction_min.is_finite() || !direction_max.is_finite() {
            continue;
        }
        let cyclic_blender = i64_in(&g.objs(file)[direction_blender].members, "flags")
            .is_some_and(|flags| flags & BLENDER_FLAG_PARAMETRIC_BLEND_CYCLIC != 0);
        if cyclic_blender && child_count > 1 {
            let span = (direction_max - direction_min).rem_euclid(std::f32::consts::TAU);
            if std::f32::consts::TAU - span < 1.1 * span / (child_count - 1) as f32 {
                direction_min = -std::f32::consts::PI;
                direction_max = std::f32::consts::PI;
            }
        }
        let center_mode = if direction_max - direction_min
            > std::f32::consts::TAU - CENTER_TOLERANCE
            || has_zero_child
        {
            CenterMode::ZeroCentered
        } else {
            CenterMode::PiCentered
        };
        return Some(SampledDirectionSource {
            state,
            transition_event,
            direction_blender,
            direction_variable,
            speed_variable: speed_variable?,
            speed_min,
            speed_max,
            direction_min,
            direction_max,
            center_mode,
            lower_animation_names,
            summary_clips,
        });
    }
    None
}

fn discover_sampled_source(
    g: &BehaviorGraph,
    file: usize,
    root_state_machine: usize,
) -> Option<SampledSource> {
    let mut speed_state_machines = Vec::new();
    collect_state_machines_across_files(
        g,
        file,
        root_state_machine,
        0,
        &mut HashSet::new(),
        &mut speed_state_machines,
    );
    for (file, speed_state_machine) in speed_state_machines {
        let Some(selector) = selector_var_of_sm(
            &g.objs(file)[speed_state_machine],
            g.objs(file),
            g.vars(file),
        )
        .filter(|selector| selector == "iLocomotionSpeedState") else {
            continue;
        };
        for speed_state in sm_states(&g.objs(file)[speed_state_machine], g.objs(file)).values() {
            // Nested direction state machines first. A weapon speed state nests a direction SM
            // (`iSyncDirection`) whose states are the sectors, normally `moveForward` plus `moveBackward`
            // (the pair CK emits in its own collection). The single-sector fallback below must not run
            // first: `sampled_direction_source` returns the first `BSCyclicBlendTransitionGenerator` it
            // reaches, the nested SM's forward blender on a weapon graph, so taking it early collapses the
            // fan to one sector and drops 135-315 degrees (every strafe-right and rearward angle).
            if let Some(generator) = first_ptr(&g.objs(file)[*speed_state], "generator") {
                let mut nested_state_machines = Vec::new();
                collect_objects_of_class(
                    g.objs(file),
                    generator,
                    "hkbStateMachine",
                    &mut HashSet::new(),
                    &mut nested_state_machines,
                );
                for direction_state_machine in nested_state_machines {
                    let Some(direction_selector) = selector_var_of_sm(
                        &g.objs(file)[direction_state_machine],
                        g.objs(file),
                        g.vars(file),
                    ) else {
                        continue;
                    };
                    let states: Vec<usize> =
                        sm_states(&g.objs(file)[direction_state_machine], g.objs(file))
                            .into_values()
                            .collect();
                    if states.is_empty() {
                        continue;
                    }
                    // An unresolved sector is dropped, not fatal: direction state machines routinely carry transition
                    // states holding a plain clip rather than a Direction-parametric blender, and CK emits no contour
                    // for those.
                    let mut directions: Vec<_> = states
                        .iter()
                        .filter_map(|state| {
                            sampled_direction_source(g, file, direction_state_machine, *state)
                        })
                        .collect();
                    if directions.is_empty() {
                        continue;
                    }
                    directions.sort_by_key(|source| match source.center_mode {
                        CenterMode::PiCentered => 0,
                        CenterMode::ZeroCentered => 1,
                    });
                    return Some(SampledSource {
                        file,
                        speed_state_machine,
                        speed_state: *speed_state,
                        direction_state_machine,
                        direction_selector,
                        directions,
                    });
                }
            }
            // Fallback: a speed state can carry the directional blend directly, with no nested direction SM
            // (`LocomotionRoot`'s `MeleeWalkRunState_CBT` children are `Speed`-bound blenders spanning walk
            // to run; the sibling `MeleeRun_SM` cyclics blend clip generators, so the scan above rejects
            // them). One state, one sector: the blend covers the whole circle on `Direction` (angle
            // [-PI, PI], `cond` = this selector), as vanilla emits it. Reached with no `generator` too, so it
            // is not folded into the `if let` above.
            if let Some(direction) =
                sampled_direction_source(g, file, speed_state_machine, *speed_state)
            {
                return Some(SampledSource {
                    file,
                    speed_state_machine,
                    speed_state: *speed_state,
                    direction_state_machine: speed_state_machine,
                    direction_selector: selector,
                    directions: vec![direction],
                });
            }
        }
    }
    None
}

/// Path of state selections from a root generator to a target object, across behavior references
/// (the melee locomotion source lives in `Locomotion_8wayBlend.hkx`, reached from
/// `MeleeBehavior.hkx` through a `hkbBehaviorReferenceGenerator`; `state_replay` opens a fresh
/// segment per owning file). The `?` on a state's `generator` is deliberate: a state machine with
/// a generator-less state abandons that whole branch rather than skipping the state.
fn find_state_path_across_files(
    g: &BehaviorGraph,
    file: usize,
    current: usize,
    target: (usize, usize),
    ref_depth: usize,
    seen: &mut HashSet<(usize, usize)>,
) -> Option<Vec<SourceStateSelection>> {
    if (file, current) == target {
        return Some(Vec::new());
    }
    if !seen.insert((file, current)) {
        return None;
    }
    let object = g.objs(file).get(current)?;
    if object.class_name == "hkbStateMachine" {
        for state in sm_states(object, g.objs(file)).into_values() {
            let generator = first_ptr(&g.objs(file)[state], "generator")?;
            if let Some(mut path) =
                find_state_path_across_files(g, file, generator, target, ref_depth, seen)
            {
                path.insert(0, source_state_selection(file, current, state));
                seen.remove(&(file, current));
                return Some(path);
            }
        }
    } else if object.class_name == "hkbBehaviorReferenceGenerator" {
        if ref_depth < 16
            && let Some(referenced) = string_member(object, "behaviorName")
                .and_then(|name| g.resolve(file, &name))
                .filter(|referenced| *referenced != file)
            && let Some(entry) = g.files[referenced].core.root_generator
            && let Some(path) =
                find_state_path_across_files(g, referenced, entry, target, ref_depth + 1, seen)
        {
            seen.remove(&(file, current));
            return Some(path);
        }
    } else {
        for child in generator_children(object) {
            if let Some(path) =
                find_state_path_across_files(g, file, child, target, ref_depth, seen)
            {
                seen.remove(&(file, current));
                return Some(path);
            }
        }
    }
    seen.remove(&(file, current));
    None
}

fn source_state_selection(file: usize, state_machine: usize, state: usize) -> SourceStateSelection {
    SourceStateSelection {
        file,
        state_machine,
        state,
    }
}

fn sampled_replay(
    g: &BehaviorGraph,
    root_file: usize,
    root_state_machine: usize,
    source: &SampledSource,
    direction: &SampledDirectionSource,
) -> Option<Vec<BehaviorReplay>> {
    let mut selections = find_state_path_across_files(
        g,
        root_file,
        root_state_machine,
        (source.file, source.speed_state_machine),
        0,
        &mut HashSet::new(),
    )?;
    selections.push(source_state_selection(
        source.file,
        source.speed_state_machine,
        source.speed_state,
    ));
    selections.push(source_state_selection(
        source.file,
        source.direction_state_machine,
        direction.state,
    ));
    Some(state_replay(g, &selections))
}

fn resolved_animation_names(node: &ResolvedNode, g: &BehaviorGraph, out: &mut HashSet<String>) {
    match node {
        ResolvedNode::Collection(children) => {
            for child in children {
                resolved_animation_names(child, g, out);
            }
        }
        ResolvedNode::Individual(leaf) => {
            let (file, clip) = leaf.source.speed_clip;
            if let Some(name) = string_member(&g.objs(file)[clip], "animationName") {
                out.insert(leaf_basename(&name));
            }
        }
    }
}

/// The animation a numbered generator shares with its siblings: FO4's weapon graphs play one walk
/// from `WPNWalkForwardReady`, `WPNWalkForwardReady00`, `01`, ...; once `align_clip_names` gives
/// each generator its own copy, the sampled walk and the directional walks no longer share a name,
/// and FNV's 3P gun sets shipped no standing SpeedInfo.
fn shared_animation(name: &str) -> &str {
    match name.len().checked_sub(2) {
        Some(stem) if stem > 0 && name.as_bytes()[stem..].iter().all(u8::is_ascii_digit) => &name[..stem],
        _ => name,
    }
}

fn sampled_insertion_index(
    resolved: &ResolvedNode,
    source: &SampledSource,
    g: &BehaviorGraph,
) -> Option<usize> {
    let ResolvedNode::Collection(children) = resolved else {
        return None;
    };
    let lower_names: HashSet<&str> = source
        .directions
        .iter()
        .flat_map(|direction| direction.lower_animation_names.iter().map(|name| shared_animation(name)))
        .collect();
    children
        .iter()
        .enumerate()
        .map(|(index, child)| {
            let mut names = HashSet::new();
            resolved_animation_names(child, g, &mut names);
            let matches = names
                .iter()
                .filter(|name| lower_names.contains(shared_animation(name)))
                .count();
            (matches, index + 1)
        })
        .filter(|(matches, _)| *matches > 0)
        .max_by_key(|(matches, _)| *matches)
        .map(|(_, insertion)| insertion)
}

fn insert_sampled_recipe(
    builder: &mut RecipeBuilder,
    root_file: usize,
    root_state_machine: usize,
    root: &mut RecipeContour,
    source: &SampledSource,
    insertion: usize,
) -> Result<(), SpeedInfoProducerError> {
    let RecipeContour::Collection {
        record: root_record,
        children,
    } = root
    else {
        return Err(SpeedInfoProducerError::UnsupportedProducerClass {
            class_name: "SpeedSampled root without Collection parent".to_string(),
            behavior_file: source.file,
            object_index: source.speed_state_machine,
        });
    };
    // A lone sampled contour goes directly under the root; the engine reads a `collection x1` as a
    // distinct node and stops merging the root's remaining children there.
    let sampled_collection = (source.directions.len() > 1)
        .then(|| {
            builder.record(
                ProducerClass::Collection,
                RecipeRecordParentage::Child {
                    parent: *root_record,
                },
                source.file,
                source.direction_state_machine,
            )
        })
        .transpose()?;
    let sampled_parent = sampled_collection.unwrap_or(*root_record);
    let mut sampled_children = Vec::with_capacity(source.directions.len());
    for direction in &source.directions {
        let record = builder.record(
            ProducerClass::SpeedSampled,
            RecipeRecordParentage::Child {
                parent: sampled_parent,
            },
            source.file,
            direction.direction_blender,
        )?;
        let domain = SampleDomain::historical_fo4(
            direction.direction_variable.clone(),
            direction.speed_variable.clone(),
            direction.direction_min,
            direction.direction_max,
            direction.speed_min,
            direction.speed_max,
        );
        let replay = sampled_replay(
            builder.graph,
            root_file,
            root_state_machine,
            source,
            direction,
        )
        .ok_or(SpeedInfoProducerError::MissingProducerData {
            behavior_file: source.file,
            object_index: source.speed_state_machine,
            field: "sampled source state path",
        })?;
        let directional_summary = direction
            .summary_clips
            .iter()
            .map(|clip_index| {
                let clip = &builder.graph.objs(source.file)[*clip_index];
                let animation_name = string_member(clip, "animationName").ok_or(
                    SpeedInfoProducerError::MissingProducerData {
                        behavior_file: source.file,
                        object_index: *clip_index,
                        field: "animationName",
                    },
                )?;
                let animation_path = clip_loop_path(clip, builder.graph.roots, builder.sapt_chain)
                    .ok_or_else(|| {
                        SpeedInfoProducerError::BehaviorNotFound(animation_name.clone())
                    })?;
                Ok(DirectionalSummaryEvaluation {
                    animation_name,
                    animation_path,
                })
            })
            .collect::<Result<Vec<_>, SpeedInfoProducerError>>()?;
        let evaluation =
            builder.request(EvaluationRequest::SpeedSampled(SpeedSampledEvaluation {
                record,
                domain,
                direction_input_scale: 1.0,
                directional_summary,
                replay,
            }))?;
        sampled_children.push(RecipeContour::SpeedSampled {
            record,
            center_mode: direction.center_mode,
            clip: direction.transition_event.clone(),
            condition: source.direction_selector.clone(),
            entry: RecipeEntry::Selector(ContourEntry {
                state_id: i64_member(&builder.graph.objs(source.file)[direction.state], "stateId")
                    .unwrap_or_default() as i32,
                value: 0.0,
                link: None,
            }),
            evaluation,
        });
    }
    // The speed state's own trailer. Every contour node carries
    // `center_mode, clip, condition, state_id, value`; for a sampled group it names the speed state
    // (`walkRunBlendStart` on `iLocomotionSpeedState`), not the direction sectors. It is the chained
    // link off the last child, because the wrapping collection's `center_mode` byte of 1 is the link
    // marker. A single-sector group has no wrapping collection, so the bare contour carries the same
    // trailer (vanilla: 10,966 bare vs 41,679 paired).
    if let Some(RecipeContour::SpeedSampled {
        entry: RecipeEntry::Selector(entry),
        ..
    }) = sampled_children.last_mut()
    {
        let speed_objects = builder.graph.objs(source.file);
        if let (Some(event), Some(variable)) = (
            transition_event_for_state(
                builder.graph,
                source.file,
                source.speed_state_machine,
                source.speed_state,
            ),
            selector_var_of_sm(
                &speed_objects[source.speed_state_machine],
                speed_objects,
                builder.graph.vars(source.file),
            ),
        ) {
            entry.link = Some(ContourEntryLink {
                event,
                variable,
                next: Box::new(ContourEntry {
                    state_id: i64_member(&speed_objects[source.speed_state], "stateId")
                        .unwrap_or_default() as i32,
                    value: 0.0,
                    link: None,
                }),
            });
        }
    }
    let node = match sampled_collection {
        Some(record) => RecipeContour::Collection {
            record,
            children: sampled_children,
        },
        None => sampled_children
            .pop()
            .ok_or(SpeedInfoProducerError::MissingProducerData {
                behavior_file: source.file,
                object_index: source.direction_state_machine,
                field: "sampled direction",
            })?,
    };
    children.insert(insertion.min(children.len()), node);
    Ok(())
}

fn collect_clips_in_order(
    objects: &[HkxObject],
    object_index: usize,
    seen: &mut HashSet<usize>,
    out: &mut Vec<usize>,
) {
    if !seen.insert(object_index) {
        return;
    }
    let Some(object) = objects.get(object_index) else {
        return;
    };
    if object.class_name == "hkbClipGenerator" {
        out.push(object_index);
        return;
    }
    for child in generator_children(object) {
        collect_clips_in_order(objects, child, seen, out);
    }
}

fn collect_objects_of_class(
    objects: &[HkxObject],
    object_index: usize,
    class_name: &str,
    seen: &mut HashSet<usize>,
    out: &mut Vec<usize>,
) {
    if !seen.insert(object_index) {
        return;
    }
    let Some(object) = objects.get(object_index) else {
        return;
    };
    if object.class_name == class_name {
        out.push(object_index);
    }
    for child in generator_children(object) {
        collect_objects_of_class(objects, child, class_name, seen, out);
    }
}

/// Like `collect_objects_of_class`, but descends through `hkbBehaviorReferenceGenerator` into the
/// referenced behavior's own index space, as `build` does. The locomotion selector a sampled
/// contour keys on (`iLocomotionSpeedState`) usually lives in a referenced behavior (17 of FO4's
/// 44 Character behaviors declare it, `Locomotion_8wayBlend.hkx` among them), not in
/// `MeleeBehavior`/`MTBehavior` themselves.
fn collect_state_machines_across_files(
    g: &BehaviorGraph,
    file: usize,
    object_index: usize,
    ref_depth: usize,
    seen: &mut HashSet<(usize, usize)>,
    out: &mut Vec<(usize, usize)>,
) {
    if !seen.insert((file, object_index)) {
        return;
    }
    let Some(object) = g.objs(file).get(object_index) else {
        return;
    };
    if object.class_name == "hkbStateMachine" {
        out.push((file, object_index));
    }
    if object.class_name == "hkbBehaviorReferenceGenerator" {
        if ref_depth >= 16 {
            return; // cyclic / pathologically deep behaviorName chain
        }
        let Some(target) = string_member(object, "behaviorName")
            .and_then(|name| g.resolve(file, &name))
            .filter(|target| *target != file)
        else {
            return;
        };
        if let Some(entry) = g.files[target].core.root_generator {
            collect_state_machines_across_files(g, target, entry, ref_depth + 1, seen, out);
        }
        return;
    }
    for child in generator_children(object) {
        collect_state_machines_across_files(g, file, child, ref_depth, seen, out);
    }
}

fn horizontal_clip_path(
    g: &BehaviorGraph,
    file: usize,
    clip_index: usize,
    sapt_chain: &[String],
) -> Option<PathBuf> {
    let path = clip_loop_path(&g.objs(file)[clip_index], g.roots, sapt_chain)?;
    let (_, direction) = value_dir(&path)?;
    ((direction[0] * direction[0] + direction[1] * direction[1]).sqrt() > 0.5).then_some(path)
}

fn direct_cyclic_collection(
    g: &BehaviorGraph,
    file: usize,
    state_machine: usize,
    sapt_chain: &[String],
) -> Option<(i32, Vec<(usize, PathBuf)>)> {
    for (state_id, state) in sm_states(&g.objs(file)[state_machine], g.objs(file)) {
        let generator = first_ptr(&g.objs(file)[state], "generator")?;
        let mut cyclic = Vec::new();
        collect_objects_of_class(
            g.objs(file),
            generator,
            "BSCyclicBlendTransitionGenerator",
            &mut HashSet::new(),
            &mut cyclic,
        );
        for cyclic_index in cyclic {
            if bound_var(
                &g.objs(file)[cyclic_index],
                "fBlendParameter",
                g.objs(file),
                g.vars(file),
            )
            .is_none()
            {
                continue;
            }
            let blender = first_ptr(&g.objs(file)[cyclic_index], "pBlenderGenerator")?;
            let mut resolved = Vec::new();
            let mut seen_clips = HashSet::new();
            for child in ptr_array(&g.objs(file)[blender], "children") {
                let Some(generator) = g
                    .objs(file)
                    .get(child)
                    .filter(|object| object.class_name == "hkbBlenderGeneratorChild")
                    .and_then(|object| first_ptr(object, "generator"))
                else {
                    continue;
                };
                let Some(clip) = linear_clip_descendant(g.objs(file), generator) else {
                    continue;
                };
                if !seen_clips.insert(clip) {
                    continue;
                }
                if let Some(path) = horizontal_clip_path(g, file, clip, sapt_chain) {
                    resolved.push((clip, path));
                }
            }
            if !resolved.is_empty() {
                return Some((state_id as i32, resolved));
            }
        }
    }
    None
}

fn linear_clip_descendant(objects: &[HkxObject], object_index: usize) -> Option<usize> {
    let object = objects.get(object_index)?;
    if object.class_name == "hkbClipGenerator" {
        return Some(object_index);
    }
    let children = generator_children(object);
    match children.as_slice() {
        [child] => linear_clip_descendant(objects, *child),
        _ => None,
    }
}

fn direct_state_leaf(
    g: &BehaviorGraph,
    file: usize,
    state_machine: usize,
    sapt_chain: &[String],
) -> Option<(usize, PathBuf, i32)> {
    let enter_events = sm_enter_eventmap(&g.objs(file)[state_machine], g.objs(file));
    if enter_events.is_empty() {
        return None;
    }
    for (state_id, state_index) in sm_states(&g.objs(file)[state_machine], g.objs(file)) {
        if !enter_events.contains_key(&state_id) {
            continue;
        }
        let generator = first_ptr(&g.objs(file)[state_index], "generator")?;
        let Some(clip) = linear_clip_descendant(g.objs(file), generator) else {
            continue;
        };
        if let Some(path) = horizontal_clip_path(g, file, clip, sapt_chain) {
            return Some((clip, path, state_id as i32));
        }
    }
    None
}

impl<'graph, 'roots> RecipeBuilder<'graph, 'roots> {
    fn direct_individual(
        &mut self,
        file: usize,
        clip_index: usize,
        animation_path: PathBuf,
        parentage: RecipeRecordParentage,
        replay: Vec<BehaviorReplay>,
        entry: RecipeEntry,
    ) -> Result<RecipeContour, SpeedInfoProducerError> {
        let animation_name = string_member(&self.graph.objs(file)[clip_index], "animationName")
            .ok_or(SpeedInfoProducerError::MissingProducerData {
                behavior_file: file,
                object_index: clip_index,
                field: "animationName",
            })?;
        let record = self.record(ProducerClass::Individual, parentage, file, clip_index)?;
        let evaluation = self.request(EvaluationRequest::Individual(IndividualEvaluation {
            record,
            animation_name,
            animation_path,
            playback_parameter: None,
            replay,
        }))?;
        Ok(RecipeContour::Individual {
            record,
            parameter: String::new(),
            clip: String::new(),
            condition: String::new(),
            entry,
            evaluation,
        })
    }
}

fn root_replay(
    g: &BehaviorGraph,
    file: usize,
    state_machine: usize,
    state_id: i32,
) -> Option<Vec<BehaviorReplay>> {
    let state = *sm_states(&g.objs(file)[state_machine], g.objs(file)).get(&(state_id as i64))?;
    Some(state_replay(
        g,
        &[source_state_selection(file, state_machine, state)],
    ))
}

/// Constructs source-topology records and evaluation work for one weapon subgraph. Runtime
/// `AnimationSpeedInformation` stores roots in a `BSTHashMap<BSFixedString, ...>`, so file order
/// is not semantic; recipes use a deterministic reachable-file/object order. The topology has no
/// sampled values and cannot be serialized until an independent behavior evaluator reconciles
/// every request.
pub fn build_speed_info_recipe_weapon(
    core_rel: &str,
    roots: &[&Path],
    sapt_chain: &[String],
) -> Result<NeedsEvaluation, SpeedInfoProducerError> {
    let g = BehaviorGraph::load_reachable_checked(core_rel, roots)?;
    build_weapon_recipe(&g, &weapon_locomotion_selectors(&g), sapt_chain)
}

struct WeaponSelector {
    file: usize,
    state_machine: usize,
    tree: OnceLock<Option<Node>>,
    sampled: OnceLock<Option<SampledSource>>,
}

impl WeaponSelector {
    fn tree(&self, graph: &BehaviorGraph) -> Option<&Node> {
        self.tree
            .get_or_init(|| build(graph, self.file, self.state_machine, Vec::new(), 0, false).and_then(locomotion_only))
            .as_ref()
    }
}

fn weapon_locomotion_selectors(g: &BehaviorGraph) -> Vec<WeaponSelector> {
    let mut selectors = Vec::new();
    for f in 0..g.files.len() {
        let objects = g.objs(f);
        if g.files[f].core.graph_name.is_empty() {
            continue;
        }
        let mut camera_subtree: HashSet<usize> = HashSet::new();
        if let Some(cam) = objects.iter().position(|o| {
            o.class_name == "hkbStateMachine"
                && string_member(o, "name").as_deref() == Some("CameraStateMachine")
        }) {
            collect_subtree(cam, objects, &mut camera_subtree);
        }
        for idx in 0..objects.len() {
            let obj = &objects[idx];
            if obj.class_name != "hkbStateMachine" {
                continue;
            }
            if selector_var_of_sm(obj, objects, g.vars(f)).as_deref() != Some("iSyncIdleLocomotion")
            {
                continue;
            }
            if camera_subtree.contains(&idx) {
                continue;
            }
            selectors.push(WeaponSelector {
                file: f,
                state_machine: idx,
                tree: OnceLock::new(),
                sampled: OnceLock::new(),
            });
        }
    }
    selectors
}

fn build_weapon_recipe(
    g: &BehaviorGraph,
    selectors: &[WeaponSelector],
    sapt_chain: &[String],
) -> Result<NeedsEvaluation, SpeedInfoProducerError> {
    let mut locomotion_candidates = Vec::new();
    let mut selector_candidates = Vec::with_capacity(selectors.len());
    let mut locomotion_like = HashSet::new();
    for selector in selectors {
        let (f, idx) = (selector.file, selector.state_machine);
        let Some(sm_name) = string_member(&g.objs(f)[idx], "name") else {
            return Err(SpeedInfoProducerError::MissingProducerData {
                behavior_file: f,
                object_index: idx,
                field: "name",
            });
        };
        let sm_path = format!("{}/{sm_name}", g.files[f].core.graph_name);
        selector_candidates.push((f, idx, sm_path.clone()));
        if let Some(tree) = selector.tree(g) {
            locomotion_like.insert((f, idx));
            let sampled_source = selector.sampled.get_or_init(|| discover_sampled_source(g, f, idx));
            locomotion_candidates.push(LocomotionRootCandidate {
                file: f,
                state_machine: idx,
                state_machine_path: sm_path,
                tree,
                sampled_source: sampled_source.as_ref(),
            });
        }
    }

    remove_shadowed_sampled_roots(&mut locomotion_candidates, g);
    let mut locomotion_by_object: BTreeMap<(usize, usize), LocomotionRootCandidate> =
        locomotion_candidates
            .into_iter()
            .map(|candidate| ((candidate.file, candidate.state_machine), candidate))
            .collect();
    let mut builder = RecipeBuilder {
        graph: g,
        sapt_chain,
        records: Vec::new(),
        requests: Vec::new(),
    };
    let mut recipe_roots = Vec::new();

    for (file, state_machine, state_machine_path) in selector_candidates {
        if let Some(source) = tiered::source(g, file, state_machine, sapt_chain) {
            recipe_roots.push(tiered::recipe_root(
                &mut builder, file, state_machine, state_machine_path, source,
            )?);
            continue;
        }
        if let Some(candidate) = locomotion_by_object.remove(&(file, state_machine)) {
            let Some(resolved) = resolve_weapon_node(candidate.tree, g, sapt_chain) else {
                continue;
            };
            let first_leaf = first_resolved_leaf(&resolved).ok_or(
                SpeedInfoProducerError::MissingProducerData {
                    behavior_file: file,
                    object_index: state_machine,
                    field: "locomotion leaf",
                },
            )?;
            let metadata_replay = state_replay(g, &leaf_state_selections(&first_leaf.source));
            let sampled_insertion = candidate.sampled_source
                .and_then(|source| sampled_insertion_index(&resolved, source, g));
            let mut contour = builder.resolved_node(
                &resolved,
                RecipeRecordParentage::SourceRoot {
                    behavior_file: file,
                    state_machine,
                },
                file,
                state_machine,
            )?;
            if let Some(source) = candidate.sampled_source {
                let insertion =
                    sampled_insertion.ok_or(SpeedInfoProducerError::MissingProducerData {
                        behavior_file: file,
                        object_index: state_machine,
                        field: "sampled contour placement",
                    })?;
                insert_sampled_recipe(
                    &mut builder,
                    file,
                    state_machine,
                    &mut contour,
                    source,
                    insertion,
                )?;
            }
            let record = match &contour {
                RecipeContour::Collection { record, .. } => *record,
                _ => {
                    return Err(SpeedInfoProducerError::UnsupportedProducerClass {
                        class_name: "non-Collection locomotion root".to_string(),
                        behavior_file: file,
                        object_index: state_machine,
                    });
                }
            };
            let metadata_evaluation = builder.root_metadata(record, metadata_replay)?;
            recipe_roots.push(SpeedInfoRootRecipe {
                record,
                state_machine_path: candidate.state_machine_path,
                contour,
                metadata: RootMetadataRecipe::Collection {
                    center_mode: CenterMode::PiCentered,
                    evaluation: metadata_evaluation,
                },
            });
            continue;
        }
        if locomotion_like.contains(&(file, state_machine)) {
            continue;
        }

        if let Some((state_id, direct_children)) =
            direct_cyclic_collection(g, file, state_machine, sapt_chain)
        {
            let record = builder.record(
                ProducerClass::Collection,
                RecipeRecordParentage::SourceRoot {
                    behavior_file: file,
                    state_machine,
                },
                file,
                state_machine,
            )?;
            let replay = root_replay(g, file, state_machine, state_id).ok_or(
                SpeedInfoProducerError::MissingProducerData {
                    behavior_file: file,
                    object_index: state_machine,
                    field: "direct collection source state",
                },
            )?;
            let mut children = Vec::with_capacity(direct_children.len());
            for (clip_index, path) in direct_children {
                children.push(builder.direct_individual(
                    file,
                    clip_index,
                    path,
                    RecipeRecordParentage::Child { parent: record },
                    replay.clone(),
                    RecipeEntry::Selector(ContourEntry {
                        state_id: -1,
                        value: 0.0,
                        link: None,
                    }),
                )?);
            }
            let metadata_evaluation = builder.root_metadata(record, replay)?;
            recipe_roots.push(SpeedInfoRootRecipe {
                record,
                state_machine_path,
                contour: RecipeContour::Collection { record, children },
                metadata: RootMetadataRecipe::Collection {
                    center_mode: CenterMode::ZeroCentered,
                    evaluation: metadata_evaluation,
                },
            });
            continue;
        }

        if let Some((clip_index, animation_path, state_id)) =
            direct_state_leaf(g, file, state_machine, sapt_chain)
        {
            let replay = root_replay(g, file, state_machine, state_id).ok_or(
                SpeedInfoProducerError::MissingProducerData {
                    behavior_file: file,
                    object_index: state_machine,
                    field: "direct Individual source state",
                },
            )?;
            let record = builder.record(
                ProducerClass::Individual,
                RecipeRecordParentage::SourceRoot {
                    behavior_file: file,
                    state_machine,
                },
                file,
                clip_index,
            )?;
            let animation_name = string_member(&g.objs(file)[clip_index], "animationName").ok_or(
                SpeedInfoProducerError::MissingProducerData {
                    behavior_file: file,
                    object_index: clip_index,
                    field: "animationName",
                },
            )?;
            let individual_evaluation =
                builder.request(EvaluationRequest::Individual(IndividualEvaluation {
                    record,
                    animation_name,
                    animation_path,
                    playback_parameter: None,
                    replay: replay.clone(),
                }))?;
            let metadata_evaluation = builder.root_metadata(record, replay)?;
            recipe_roots.push(SpeedInfoRootRecipe {
                record,
                state_machine_path,
                contour: RecipeContour::Individual {
                    record,
                    parameter: String::new(),
                    clip: String::new(),
                    condition: String::new(),
                    entry: RecipeEntry::RootMetadata(metadata_evaluation),
                    evaluation: individual_evaluation,
                },
                metadata: RootMetadataRecipe::DirectIndividual {
                    evaluation: metadata_evaluation,
                },
            });
        }
    }

    if recipe_roots.is_empty() {
        return Err(SpeedInfoProducerError::NoSpeedInfoTopology);
    }
    Ok(NeedsEvaluation {
        records: builder.records,
        roots: recipe_roots,
        requests: builder.requests,
    })
}

fn is_shared_mt_behavior(core_rel: &str) -> bool {
    core_rel
        .replace('/', "\\")
        .eq_ignore_ascii_case(r"Actors\Character\Behaviors\MTBehavior.hkx")
}

/// Constructs the role-0 locomotion contours mounted by humanoid creatures. The shared MT graph is
/// not a weapon graph: its walk/jog/run leaves bind `WalkSpeedMult`/`JogSpeedMult`/
/// `RunSpeedMult`, so the weapon-only `fLocomotion*PlaybackSpeed` filter removes every useful
/// root. This selects the sync-locomotion state machines directly and keeps the Collection roots
/// whose clips resolve through this race's SAPT chain.
fn build_speed_info_body_mt(
    g: &BehaviorGraph,
    sapt_chain: &[String],
    mut leaves: Option<&mut BTreeSet<String>>,
) -> Option<Vec<u8>> {
    fn contour(
        node: &ResolvedNode,
        graph: &BehaviorGraph,
        sapt_chain: &[String],
    ) -> Option<Contour> {
        match node {
            ResolvedNode::Collection(children) => Some(Contour::Collection(CollectionContour {
                children: children
                    .iter()
                    .map(|child| contour(child, graph, sapt_chain))
                    .collect::<Option<Vec<_>>>()?,
            })),
            ResolvedNode::Individual(leaf) => {
                let (file, clip) = leaf.source.speed_clip;
                let animation = clip_loop_path(&graph.objs(file)[clip], graph.roots, sapt_chain)?;
                let (speed, direction) = value_dir(&animation)?;
                Some(Contour::Individual(IndividualContour {
                    direction,
                    parameter: leaf.source.param.clone(),
                    speed,
                    clip: leaf.source.clip.clone(),
                    condition: leaf.source.cond.clone(),
                    entry: contour_entry(&make_entry(graph, &leaf.source)),
                }))
            }
        }
    }

    let file = 0;
    let graph_name = g
        .files
        .first()
        .map(|behavior| behavior.core.graph_name.clone())
        .filter(|name| !name.is_empty())?;
    let mut speed_roots = Vec::new();

    for state_machine in 0..g.objs(file).len() {
        let object = &g.objs(file)[state_machine];
        if object.class_name != "hkbStateMachine"
            || selector_var_of_sm(object, g.objs(file), g.vars(file)).as_deref()
                != Some("iSyncIdleLocomotion")
        {
            continue;
        }
        let Some(tree) = build(g, file, state_machine, Vec::new(), 0, false) else {
            continue;
        };
        let Some(resolved) = resolve_mt_locomotion(&tree, g, sapt_chain) else {
            continue;
        };
        let resolved_contour = contour(&resolved, g, sapt_chain)?;
        if !matches!(resolved_contour, Contour::Collection(_)) {
            continue;
        }
        let sm_name = string_member(object, "name")?;
        if let Some(leaves) = leaves.as_deref_mut() {
            collect_mt_leaf_clips(&tree, g, sapt_chain, leaves);
        }
        speed_roots.push(SpeedInfoRoot {
            state_machine_path: format!("{graph_name}/{sm_name}"),
            contour: resolved_contour,
            metadata: RootMetadata::Collection(CollectionRootMetadata {
                center_mode: CenterMode::PiCentered,
                producer: ContourEntry {
                    state_id: -1,
                    value: f32::from_bits(SHARED_MT_PRODUCER_METADATA_BITS),
                    link: None,
                },
            }),
        });
    }

    if speed_roots.is_empty() {
        return None;
    }
    encode_speed_info(&SpeedInfoFile { roots: speed_roots }).ok()
}

struct EvaluationAssets {
    behaviors: HashMap<usize, Arc<HkxFile>>,
    animation_names: Vec<String>,
    /// Only the root motion the evaluator reads: a decoded clip packfile is ~30x its file size,
    /// and a weapon folder loads hundreds of them while other folders run alongside.
    animations: Vec<Arc<ReferenceFrame>>,
}

/// Everything an evaluation reads, resolved but with no animation parsed yet.
struct EvaluationPlan {
    behaviors: HashMap<usize, Arc<HkxFile>>,
    behavior_paths: HashMap<usize, PathBuf>,
    animation_names: Vec<String>,
    animation_paths: Vec<PathBuf>,
}

/// Evaluator results shared by weapon subgraphs. Converted weapons each ship their own copy of the
/// behaviors and clip folder, so the key holds what an evaluation reads, not where it came from:
/// the request, the load options, the reachable part of the behavior ([`evaluator_slice`]) and the
/// root motion behind each clip name it can look up. A waiting worker blocks on the entry instead
/// of evaluating again.
pub(super) struct EvaluationMemo<'a> {
    roots: &'a [&'a Path],
    graphs: FileMemo<Option<Arc<WeaponGraph<'a>>>>,
    results: FileMemo<Option<Arc<EvaluatedRequest>>>,
    evaluated: AtomicUsize,
}

enum WeaponGraph<'a> {
    SharedMt(BehaviorGraph<'a>),
    Weapon(BehaviorGraph<'a>, Vec<WeaponSelector>),
}

impl<'a> EvaluationMemo<'a> {
    pub(super) fn new(roots: &'a [&'a Path]) -> Self {
        Self {
            roots,
            graphs: FileMemo::new(),
            results: FileMemo::new(),
            evaluated: AtomicUsize::new(0),
        }
    }

    fn graph(&self, core_rel: &str) -> Option<Arc<WeaponGraph<'a>>> {
        self.graphs.get_or_init(core_rel, || {
            let graph = if is_shared_mt_behavior(core_rel) {
                WeaponGraph::SharedMt(BehaviorGraph::load_reachable(core_rel, self.roots))
            } else {
                let graph = BehaviorGraph::load_reachable_checked(core_rel, self.roots).ok()?;
                let selectors = weapon_locomotion_selectors(&graph);
                WeaponGraph::Weapon(graph, selectors)
            };
            Some(Arc::new(graph))
        })
    }
}

#[derive(Clone, Debug)]
pub(super) enum EvaluatorClip {
    /// Unreadable or not a packfile: loading the recipe's clips fails.
    Unreadable,
    /// A packfile the evaluator rejects as an animation source, failing every graph load.
    Rejected,
    /// The root motion the evaluator reads. `motion` (a SHA-256 prefix of the frame's bits) is
    /// equal for clips with the same root motion, whichever folder they sit in.
    Accepted { frame: Arc<ReferenceFrame>, motion: u128 },
}

impl EvaluatorClip {
    pub(super) fn decode(packfile: Option<&HkxFile>) -> Self {
        let Some(packfile) = packfile else {
            return Self::Unreadable;
        };
        let Ok(frame) = ReferenceFrame::from_packfile(packfile) else {
            return Self::Rejected;
        };
        let mut hasher = Sha256::new();
        hasher.update(frame.duration.to_bits().to_le_bytes());
        for sample in &frame.samples {
            for bits in sample.to_bits() {
                hasher.update(bits.to_le_bytes());
            }
        }
        let digest = hasher.finalize();
        Self::Accepted {
            frame: Arc::new(frame),
            motion: u128::from_le_bytes(digest[..16].try_into().unwrap()),
        }
    }
}

/// Every animation key the evaluator can look up while running `objects`: the `animationName` of
/// each object, plus "" for a clip whose name is missing or not a string.
fn behavior_animation_keys<'a>(objects: impl IntoIterator<Item = &'a HkxObject>) -> BTreeSet<String> {
    std::iter::once(String::new())
        .chain(objects.into_iter().filter_map(|object| {
            match &object.members.iter().find(|member| member.name == "animationName")?.value {
                HkxValue::String { value, .. } => Some(animation_key(value)),
                _ => None,
            }
        }))
        .collect()
}

/// What an evaluation that starts at given objects can read of its behavior file.
struct EvaluatorSlice {
    /// SHA-256 of the graph tables and of every object reachable from the start objects.
    digest: String,
    animation_keys: BTreeSet<String>,
}

static EVALUATOR_SLICES: FileMemo<Arc<EvaluatorSlice>> = FileMemo::new();

fn pointer_targets(value: &HkxValue, out: &mut Vec<usize>) {
    match value {
        HkxValue::Pointer(Some(index)) => out.push(*index),
        HkxValue::Array(items) => items.iter().for_each(|item| pointer_targets(item, out)),
        HkxValue::Object(members) | HkxValue::TypedObject { members, .. } => {
            members.iter().for_each(|member| pointer_targets(&member.value, out));
        }
        _ => {}
    }
}

/// The evaluator reaches an object only as its root, as a state machine one of its actions names,
/// or through a pointer in an object it already holds, and it loads the variable and event tables
/// from `hkbBehaviorGraph.data`. Two behavior files with equal slices therefore evaluate alike,
/// whatever else differs.
fn evaluator_slice(objects: &[HkxObject], starts: &[usize]) -> EvaluatorSlice {
    use std::io::Write as _;
    let mut hasher = Sha256::new();
    let graph = objects.iter().find(|object| object.class_name == "hkbBehaviorGraph");
    let mut pending = starts.to_vec();
    for name in ["rootGenerator", "data"] {
        let value = graph
            .and_then(|graph| graph.members.iter().find(|member| member.name == name))
            .map(|member| &member.value);
        write!(hasher, "{name}={value:?};").unwrap();
        if let (Some(value), "data") = (value, name) {
            pointer_targets(value, &mut pending);
        }
    }
    let mut reachable = BTreeSet::new();
    while let Some(index) = pending.pop() {
        if reachable.insert(index)
            && let Some(object) = objects.get(index)
        {
            object.members.iter().for_each(|member| pointer_targets(&member.value, &mut pending));
        }
    }
    // shortcut: Debug text merges NaN payloads, feed raw bits if a behavior ever carries NaN members.
    for index in &reachable {
        // `None` is a dangling pointer, which fails an evaluation that follows it.
        let object = objects.get(*index).map(|object| (&object.class_name, &object.members));
        write!(hasher, "{index}={object:?};").unwrap();
    }
    EvaluatorSlice {
        digest: format!("{:x}", hasher.finalize()),
        animation_keys: behavior_animation_keys(reachable.iter().filter_map(|index| objects.get(*index))),
    }
}

enum EvaluatedRequest {
    Individual {
        speed: f32,
        direction: [f32; 3],
    },
    SpeedSampled {
        curves: Vec<DirectionCurve>,
        directional_summary: Vec<SamplePair>,
    },
    RootMetadata(f32),
}

fn evaluation_plan(
    recipe: &NeedsEvaluation,
    roots: &[&Path],
    sapt_chain: &[String],
) -> Result<EvaluationPlan, SpeedInfoProducerError> {
    let mut owners = BTreeMap::<usize, String>::new();
    let mut animation_paths = BTreeMap::<String, (String, PathBuf)>::new();
    for request in &recipe.requests {
        let replay = match request {
            EvaluationRequest::Individual(request) => {
                animation_paths
                    .entry(animation_key(&request.animation_name))
                    .or_insert_with(|| {
                        (
                            request.animation_name.clone(),
                            request.animation_path.clone(),
                        )
                    });
                &request.replay
            }
            EvaluationRequest::SpeedSampled(request) => {
                for summary in &request.directional_summary {
                    animation_paths
                        .entry(animation_key(&summary.animation_name))
                        .or_insert_with(|| {
                            (
                                summary.animation_name.clone(),
                                summary.animation_path.clone(),
                            )
                        });
                }
                &request.replay
            }
            EvaluationRequest::RootMetadata(request) => &request.replay,
        };
        for segment in replay {
            match owners.entry(segment.owner.behavior_file) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(segment.owner.relative_path.clone());
                }
                std::collections::btree_map::Entry::Occupied(entry)
                    if entry.get() != &segment.owner.relative_path =>
                {
                    return Err(SpeedInfoProducerError::Evaluation(format!(
                        "behavior file {} has conflicting paths {:?} and {:?}",
                        segment.owner.behavior_file,
                        entry.get(),
                        segment.owner.relative_path
                    )));
                }
                std::collections::btree_map::Entry::Occupied(_) => {}
            }
        }
    }

    let mut behaviors = HashMap::new();
    let mut behavior_paths = HashMap::new();
    for (file, relative_path) in owners {
        let disk = find_behavior_on_disk(&relative_path, roots)
            .ok_or_else(|| SpeedInfoProducerError::BehaviorNotFound(relative_path.clone()))?;
        let hkx = behavior_packfile(&disk).ok_or_else(|| {
            SpeedInfoProducerError::Evaluation(format!(
                "could not read behavior {}",
                disk.display()
            ))
        })?;
        behaviors.insert(file, hkx);
        behavior_paths.insert(file, disk);
    }
    for behavior in behaviors.values() {
        for object in behavior
            .objects()
            .iter()
            .filter(|object| object.class_name == "hkbClipGenerator")
        {
            let Some(animation_name) = string_member(object, "animationName") else {
                continue;
            };
            let Some(animation_path) = clip_loop_path(object, roots, sapt_chain) else {
                continue;
            };
            animation_paths
                .entry(animation_key(&animation_name))
                .or_insert((animation_name, animation_path));
        }
    }

    let (animation_names, animation_paths): (Vec<String>, Vec<PathBuf>) =
        animation_paths.into_values().unzip();
    Ok(EvaluationPlan {
        behaviors,
        behavior_paths,
        animation_names,
        animation_paths,
    })
}

struct EvaluationKeys<'a> {
    behaviors: &'a HashMap<usize, Arc<HkxFile>>,
    behavior_paths: &'a HashMap<usize, PathBuf>,
    /// Root-motion identity of each plan clip, by animation key (unique in a plan, and the
    /// evaluator's own normalization).
    motions: HashMap<String, u128>,
    /// Per behavior file and start objects: what such an evaluation can read.
    reads: HashMap<(usize, Vec<usize>), String>,
}

impl EvaluationKeys<'_> {
    /// `None` for a request that never reaches the evaluator (`Individual` reads its clip directly; a
    /// bad replay or missing behavior fails).
    fn key(&mut self, request: &EvaluationRequest) -> Option<String> {
        let (kind, replay) = match request {
            EvaluationRequest::Individual(_) => return None,
            EvaluationRequest::SpeedSampled(request) => {
                let summary: Vec<_> = request
                    .directional_summary
                    .iter()
                    .map(|summary| {
                        value_dir(&summary.animation_path)
                            .map(|(speed, direction)| (speed.to_bits(), direction.map(f32::to_bits)))
                    })
                    .collect();
                (
                    format!("S{:?}|{:?}|{summary:?}", request.domain, request.direction_input_scale),
                    &request.replay,
                )
            }
            EvaluationRequest::RootMetadata(request) => ("R".to_string(), &request.replay),
        };
        let (file, options) = replay_options(replay).ok()?;
        let objects = self.behaviors.get(&file)?.objects();
        let behavior_path = self.behavior_paths.get(&file)?;
        let selectors = std::iter::once(&options.root).chain(options.actions.iter().filter_map(
            |action| match action {
                PathAction::SetState { state_machine, .. } => Some(state_machine),
                _ => None,
            },
        ));
        let mut starts = selectors
            .map(|selector| match selector {
                GeneratorSelector::ObjectIndex(index) => Some(*index),
                _ => None,
            })
            .collect::<Option<Vec<usize>>>()
            .unwrap_or_else(|| (0..objects.len()).collect());
        starts.sort_unstable();
        starts.dedup();
        let motions = &self.motions;
        let read = self.reads.entry((file, starts)).or_insert_with_key(|(_, starts)| {
            use std::io::Write as _;
            let slice = EVALUATOR_SLICES
                .get_or_init(&format!("{}|{starts:?}", path_key(behavior_path)), || {
                    Arc::new(evaluator_slice(objects, starts))
                });
            let mut hasher = Sha256::new();
            for name in &slice.animation_keys {
                write!(hasher, "{name:?}={:?};", motions.get(name)).unwrap();
            }
            format!("{}|{:x}", slice.digest, hasher.finalize())
        });
        Some(format!("{kind}|{read}|{options:?}"))
    }
}

fn animation_sources(assets: &EvaluationAssets) -> Vec<AnimationPackfile<'_>> {
    assets
        .animation_names
        .iter()
        .zip(&assets.animations)
        .map(|(name, frame)| AnimationPackfile::from_reference_frame(name, frame))
        .collect()
}

fn replay_options(
    replay: &[BehaviorReplay],
) -> Result<(usize, LoadOptions), SpeedInfoProducerError> {
    let Some(innermost) = replay.last() else {
        return Err(SpeedInfoProducerError::Evaluation(
            "evaluation replay is empty".to_string(),
        ));
    };
    // Referenced behavior graphs cannot be loaded as one evaluator. The innermost replay segment
    // already contains the local root and state selections needed to evaluate that graph directly.
    let local_start = replay
        .iter()
        .rposition(|segment| segment.owner != innermost.owner)
        .map_or(0, |index| index + 1);
    let local = &replay[local_start..];
    let first = &local[0];
    Ok((
        first.owner.behavior_file,
        LoadOptions {
            root: first.root.clone(),
            actions: local
                .iter()
                .flat_map(|segment| segment.actions.iter().cloned())
                .collect(),
            root_motion_projection: RootMotionProjection::MagnitudeOnly,
        },
    ))
}

/// Slack applied to the direction-fan step count so a span that lands within float noise of a
/// whole number of steps takes the extra curve, the way CK does.
const DIRECTION_COUNT_EPSILON: f32 = 1.0e-4;

/// Plain truncation matches 96.15% of the CK-built goldens; the rest is one knife-edge fan,
/// `[-1.5770791, 1.5645132]`, whose span is a hair under 12 steps yet gets 13 curves. With the
/// slack all 6136 sampled nodes across the goldens match. That fan is the forward arc; without
/// its last bin, directions past ~74.6 degrees get no curve.
fn direction_curve_count(min: f32, max: f32, step: f32) -> u32 {
    ((max - min) / step + DIRECTION_COUNT_EPSILON).trunc() as u32 + 1
}

fn monotonic_speed_samples(samples: &[SamplePair]) -> Vec<SamplePair> {
    if samples.is_empty() {
        return Vec::new();
    }
    let minimum = samples[..samples.len().min(4)]
        .iter()
        .enumerate()
        .min_by(|(_, left), (_, right)| left.output.total_cmp(&right.output))
        .map(|(index, _)| index)
        .unwrap_or_default();
    let mut reduced = vec![samples[minimum]];
    for sample in &samples[minimum + 1..] {
        if sample.output > reduced.last().unwrap().output {
            reduced.push(*sample);
        }
    }
    reduced
}

fn chord_reduce_speed_samples(samples: &[SamplePair], tolerance: f32) -> Vec<SamplePair> {
    if samples.len() <= 1 {
        // A flat sweep survives `monotonic_speed_samples` as a single point, and CK still writes the
        // closing sample, so the curve reads `[(80, 0), (80, 0)]`. Vanilla never ships a curve with fewer
        // than two samples: a one-sample curve gives the engine nothing to interpolate.
        return samples.iter().chain(samples.iter()).copied().collect();
    }
    let mut reduced = vec![samples[0]];
    let mut anchor = 0usize;
    for candidate in 2..samples.len() {
        let a = samples[anchor];
        let b = samples[candidate];
        let span = (candidate - anchor) as f32;
        let mut max_error = 0.0_f32;
        for (index, actual) in samples.iter().enumerate().take(candidate).skip(anchor + 1) {
            let t = (index - anchor) as f32 / span;
            let input = a.input + (b.input - a.input) * t;
            let output = a.output + (b.output - a.output) * t;
            let dx = input - actual.input;
            let dy = output - actual.output;
            max_error = max_error.max((dx * dx + dy * dy).sqrt());
        }
        if max_error > tolerance {
            anchor = candidate - 1;
            reduced.push(samples[anchor]);
        }
    }
    if reduced.last() != samples.last() {
        reduced.push(*samples.last().unwrap());
    }
    reduced
}

#[cfg(test)]
mod chord_reduce_tests {
    use super::{SamplePair, chord_reduce_speed_samples};

    #[test]
    fn a_flat_sweep_still_closes_on_its_own_sample() {
        let flat = [SamplePair {
            input: 80.0,
            output: 0.0,
        }];
        let reduced = chord_reduce_speed_samples(&flat, 2.0);
        assert_eq!(reduced.len(), 2);
        assert_eq!(reduced[0], reduced[1]);
        assert!(chord_reduce_speed_samples(&[], 2.0).is_empty());
    }
}

fn evaluate_speed_sampled(
    request: &SpeedSampledEvaluation,
    assets: &EvaluationAssets,
) -> Result<EvaluatedRequest, SpeedInfoProducerError> {
    let (behavior_file, options) = replay_options(&request.replay)?;
    let behavior = assets.behaviors.get(&behavior_file).ok_or_else(|| {
        SpeedInfoProducerError::Evaluation(format!("behavior file {behavior_file} was not loaded"))
    })?;
    let sources = animation_sources(assets);
    let mut evaluator = BehaviorEvaluator::load(behavior, &sources, options)
        .map_err(|error| SpeedInfoProducerError::Evaluation(error.to_string()))?;
    let domain = &request.domain;
    let direction_count = direction_curve_count(
        domain.direction_min,
        domain.direction_max,
        domain.direction_step,
    );
    let speed_count =
        ((domain.speed_max - domain.speed_min) / domain.speed_step).trunc() as u32 + 1;
    let mut curves = Vec::with_capacity(direction_count as usize);
    let mut previous_sweep: Vec<SamplePair> = Vec::new();
    let mut direction = domain.direction_min;
    for _ in 0..direction_count {
        evaluator
            .set_variable(
                &domain.direction_variable,
                EvaluatorVariableValue::Real(direction * request.direction_input_scale),
            )
            .map_err(|error| SpeedInfoProducerError::Evaluation(error.to_string()))?;
        evaluator
            .advance_repeated(domain.timestep, domain.warmup_updates)
            .map_err(|error| SpeedInfoProducerError::Evaluation(error.to_string()))?;
        let mut samples = Vec::with_capacity(speed_count as usize);
        let mut requested_speed = domain.speed_min;
        for _ in 0..speed_count {
            evaluator
                .set_variable(
                    &domain.speed_variable,
                    EvaluatorVariableValue::Real(requested_speed),
                )
                .map_err(|error| SpeedInfoProducerError::Evaluation(error.to_string()))?;
            evaluator
                .advance_repeated(domain.timestep, domain.warmup_updates)
                .map_err(|error| SpeedInfoProducerError::Evaluation(error.to_string()))?;
            evaluator.reset_root_translation();
            let mut measured_speed = 0.0_f32;
            for _ in 0..domain.measurement_updates {
                let translation = evaluator
                    .advance(domain.timestep)
                    .map_err(|error| SpeedInfoProducerError::Evaluation(error.to_string()))?;
                let magnitude = (translation.x * translation.x
                    + translation.y * translation.y
                    + translation.z * translation.z)
                    .sqrt();
                measured_speed += magnitude * domain.displacement_scale;
            }
            measured_speed *= 1.0 / domain.measurement_updates as f32;
            samples.push(SamplePair {
                input: requested_speed,
                output: measured_speed,
            });
            evaluator.reset_root_translation();
            requested_speed += domain.speed_step;
        }
        let sweep = monotonic_speed_samples(&samples);
        let reduced = chord_reduce_speed_samples(&sweep, domain.chord_error_tolerance);
        // CK reuses one sample buffer across directions and never clears it, so every curve but the first
        // is the *previous* direction's full sweep followed by its own reduced one. Vanilla and the
        // CK-built fan mods show the resulting x-axis reset in curves 1..n and none in curve 0; the
        // engine is tuned against this shape, so parity requires reproducing it.
        let mut samples = std::mem::replace(&mut previous_sweep, sweep);
        samples.extend_from_slice(&reduced);
        curves.push(DirectionCurve {
            angle: direction,
            samples,
        });
        direction += domain.direction_step;
    }

    let directional_summary = request
        .directional_summary
        .iter()
        .map(|summary| {
            let (speed, direction) = value_dir(&summary.animation_path).ok_or_else(|| {
                SpeedInfoProducerError::Evaluation(format!(
                    "could not read root motion from {}",
                    summary.animation_path.display()
                ))
            })?;
            Ok(SamplePair {
                input: direction[1].atan2(direction[0]),
                output: speed,
            })
        })
        .collect::<Result<Vec<_>, SpeedInfoProducerError>>()?;
    Ok(EvaluatedRequest::SpeedSampled {
        curves,
        directional_summary,
    })
}

fn evaluate_root_metadata(
    request: &RootMetadataEvaluation,
    assets: &EvaluationAssets,
) -> Result<EvaluatedRequest, SpeedInfoProducerError> {
    let (behavior_file, options) = replay_options(&request.replay)?;
    let behavior = assets.behaviors.get(&behavior_file).ok_or_else(|| {
        SpeedInfoProducerError::Evaluation(format!("behavior file {behavior_file} was not loaded"))
    })?;
    let sources = animation_sources(assets);
    let mut evaluator = BehaviorEvaluator::load_with_trace(behavior, &sources, options)
        .map_err(|error| SpeedInfoProducerError::Evaluation(error.to_string()))?;
    evaluator
        .advance(0.0)
        .map_err(|error| SpeedInfoProducerError::Evaluation(error.to_string()))?;
    let advance = evaluator.trace().advances.first();
    let metadata = advance
        .into_iter()
        .flat_map(|advance| {
            advance
                .transitions
                .iter()
                .map(|transition| transition.duration)
                .chain(advance.cyclic.iter().map(|cyclic| cyclic.duration))
        })
        .filter(|value| value.is_finite())
        .reduce(f32::max)
        .unwrap_or(0.0);
    Ok(EvaluatedRequest::RootMetadata(metadata))
}

/// Evaluates every request, mapping per-request failures (typically a clip the creature does not
/// ship) to `None`. Roots whose contours reference a failed evaluation are dropped later in
/// `evaluated_speed_info`.
fn evaluate_recipe(
    recipe: &NeedsEvaluation,
    roots: &[&Path],
    sapt_chain: &[String],
    memo: &EvaluationMemo,
) -> Result<Vec<Option<Arc<EvaluatedRequest>>>, SpeedInfoProducerError> {
    let started = std::time::Instant::now();
    let plan = evaluation_plan(recipe, roots, sapt_chain)?;
    let clips: Vec<EvaluatorClip> =
        plan.animation_paths.par_iter().map(|path| evaluator_clip(path)).collect();
    let mut animations = Vec::with_capacity(clips.len());
    let mut motions = HashMap::with_capacity(clips.len());
    for ((name, path), clip) in plan.animation_names.iter().zip(&plan.animation_paths).zip(clips) {
        match clip {
            // The recipe's clips are loaded together, so one unreadable clip fails all of it.
            EvaluatorClip::Unreadable => {
                return Err(SpeedInfoProducerError::Evaluation(format!(
                    "could not read clip {}",
                    path.display()
                )));
            }
            EvaluatorClip::Rejected => {}
            EvaluatorClip::Accepted { frame, motion } => {
                animations.push(frame);
                motions.insert(animation_key(name), motion);
            }
        }
    }
    // A rejected clip fails every graph load of the recipe, so nothing is evaluated or keyed.
    let all_accepted = animations.len() == plan.animation_paths.len();
    let mut evaluation_keys = EvaluationKeys {
        behaviors: &plan.behaviors,
        behavior_paths: &plan.behavior_paths,
        motions,
        reads: HashMap::new(),
    };
    let keys: Vec<_> = recipe
        .requests
        .iter()
        .map(|request| if all_accepted { evaluation_keys.key(request) } else { None })
        .collect();
    let assets = EvaluationAssets {
        behaviors: plan.behaviors,
        animation_names: plan.animation_names,
        animations,
    };
    let asset_seconds = started.elapsed().as_secs_f64();
    let evaluation_started = std::time::Instant::now();
    let evaluated = AtomicUsize::new(0);
    let results = recipe
        .requests
        .par_iter()
        .zip(keys)
        .map(|(request, key)| {
            if let EvaluationRequest::Individual(request) = request {
                return value_dir(&request.animation_path)
                    .map(|(speed, direction)| Arc::new(EvaluatedRequest::Individual { speed, direction }));
            }
            memo.results.get_or_init(&key?, || {
                evaluated.fetch_add(1, Ordering::Relaxed);
                memo.evaluated.fetch_add(1, Ordering::Relaxed);
                match request {
                    EvaluationRequest::SpeedSampled(request) => evaluate_speed_sampled(request, &assets).ok(),
                    EvaluationRequest::RootMetadata(request) => evaluate_root_metadata(request, &assets).ok(),
                    EvaluationRequest::Individual(_) => unreachable!(),
                }
                .map(Arc::new)
            })
        })
        .collect();
    if started.elapsed().as_millis() >= 250 {
        eprintln!(
            "[animtext_speed] sapt={:?} requests={} evaluated={} workers={} assets={asset_seconds:.3}s evaluate={:.3}s",
            sapt_chain,
            recipe.requests.len(),
            evaluated.into_inner(),
            rayon::current_num_threads(),
            evaluation_started.elapsed().as_secs_f64()
        );
    }
    Ok(results)
}

fn evaluated_request<'a>(
    evaluations: &'a [Option<Arc<EvaluatedRequest>>],
    id: EvaluationRequestId,
) -> Result<&'a EvaluatedRequest, SpeedInfoProducerError> {
    evaluations
        .get(id.0 as usize)
        .and_then(Option::as_deref)
        .ok_or(SpeedInfoProducerError::MissingEvaluation(id))
}

fn evaluated_entry(
    entry: &RecipeEntry,
    evaluations: &[Option<Arc<EvaluatedRequest>>],
) -> Result<ContourEntry, SpeedInfoProducerError> {
    match entry {
        RecipeEntry::Selector(entry) => Ok(entry.clone()),
        RecipeEntry::RootMetadata(id) => match evaluated_request(evaluations, *id)? {
            EvaluatedRequest::RootMetadata(value) => Ok(ContourEntry {
                state_id: -1,
                value: *value,
                link: None,
            }),
            _ => Err(SpeedInfoProducerError::Evaluation(format!(
                "request {} did not produce root metadata",
                id.0
            ))),
        },
    }
}

fn evaluated_contour(
    contour: &RecipeContour,
    recipe: &NeedsEvaluation,
    evaluations: &[Option<Arc<EvaluatedRequest>>],
) -> Result<Contour, SpeedInfoProducerError> {
    match contour {
        RecipeContour::Collection { children, .. } => Ok(Contour::Collection(CollectionContour {
            children: children
                .iter()
                .map(|child| evaluated_contour(child, recipe, evaluations))
                .collect::<Result<Vec<_>, _>>()?,
        })),
        RecipeContour::Individual {
            parameter,
            clip,
            condition,
            entry,
            evaluation,
            ..
        } => match evaluated_request(evaluations, *evaluation)? {
            EvaluatedRequest::Individual { speed, direction } => {
                Ok(Contour::Individual(IndividualContour {
                    direction: *direction,
                    parameter: parameter.clone(),
                    speed: *speed,
                    clip: clip.clone(),
                    condition: condition.clone(),
                    entry: evaluated_entry(entry, evaluations)?,
                }))
            }
            _ => Err(SpeedInfoProducerError::Evaluation(format!(
                "request {} did not produce an Individual contour",
                evaluation.0
            ))),
        },
        RecipeContour::SpeedSampled {
            record,
            center_mode,
            clip,
            condition,
            entry,
            evaluation,
        } => match evaluated_request(evaluations, *evaluation)? {
            EvaluatedRequest::SpeedSampled {
                curves,
                directional_summary,
            } => {
                let capacity_hint = recipe
                    .records
                    .get(record.0 as usize)
                    .ok_or_else(|| {
                        SpeedInfoProducerError::Evaluation(format!(
                            "missing producer record {}",
                            record.0
                        ))
                    })?
                    .recipe_ordinal;
                let domain = match &recipe.requests[evaluation.0 as usize] {
                    EvaluationRequest::SpeedSampled(request) => &request.domain,
                    _ => unreachable!(),
                };
                Ok(Contour::SpeedSampled(SpeedSampledContour {
                    capacity_hint,
                    angle_min: domain.direction_min,
                    angle_max: domain.direction_max,
                    speed_min: domain.speed_min,
                    speed_max: domain.speed_max,
                    curves: curves.clone(),
                    directional_summary: directional_summary.clone(),
                    center_mode: *center_mode,
                    clip: clip.clone(),
                    condition: condition.clone(),
                    entry: evaluated_entry(entry, evaluations)?,
                }))
            }
            _ => Err(SpeedInfoProducerError::Evaluation(format!(
                "request {} did not produce a SpeedSampled contour",
                evaluation.0
            ))),
        },
    }
}

fn evaluated_speed_info(
    recipe: &NeedsEvaluation,
    evaluations: &[Option<Arc<EvaluatedRequest>>],
) -> Result<SpeedInfoFile, SpeedInfoProducerError> {
    let mut roots = Vec::new();
    for root in &recipe.roots {
        let assembled = (|| {
            let contour = evaluated_contour(&root.contour, recipe, evaluations)?;
            let metadata = match root.metadata {
                RootMetadataRecipe::Collection {
                    center_mode,
                    evaluation,
                } => match evaluated_request(evaluations, evaluation)? {
                    EvaluatedRequest::RootMetadata(value) => {
                        RootMetadata::Collection(CollectionRootMetadata {
                            center_mode,
                            producer: ContourEntry {
                                state_id: -1,
                                value: *value,
                                link: None,
                            },
                        })
                    }
                    _ => {
                        return Err(SpeedInfoProducerError::Evaluation(format!(
                            "request {} did not produce Collection metadata",
                            evaluation.0
                        )));
                    }
                },
                RootMetadataRecipe::DirectIndividual { .. } => RootMetadata::DirectIndividual,
                RootMetadataRecipe::DirectSpeedSampled { .. } => RootMetadata::DirectSpeedSampled,
            };
            Ok(SpeedInfoRoot {
                state_machine_path: root.state_machine_path.clone(),
                contour,
                metadata,
            })
        })();
        match assembled {
            Ok(root) => roots.push(root),
            Err(SpeedInfoProducerError::MissingEvaluation(_)) => continue,
            Err(other) => return Err(other),
        }
    }
    if roots.is_empty() {
        return Err(SpeedInfoProducerError::NoSpeedInfoTopology);
    }
    // Trim the entry chains to the depth the tree allows before anyone sees the file, so the
    // in-memory recipe matches the bytes that get written.
    for root in &mut roots {
        normalize_entry_links(&mut root.contour);
    }
    Ok(SpeedInfoFile { roots })
}

pub fn build_speed_info_body_weapon(
    core_rel: &str,
    roots: &[&Path],
    sapt_chain: &[String],
) -> Option<Vec<u8>> {
    build_weapon_speed_body(core_rel, sapt_chain, &EvaluationMemo::new(roots), None)
}

pub(super) fn build_weapon_speed_info_and_leaves(
    core_rel: &str,
    sapt_chain: &[String],
    memo: &EvaluationMemo,
) -> Option<(Vec<u8>, BTreeSet<String>)> {
    let mut leaves = BTreeSet::new();
    let body = build_weapon_speed_body(core_rel, sapt_chain, memo, Some(&mut leaves))?;
    Some((body, leaves))
}

fn build_weapon_speed_body(
    core_rel: &str,
    sapt_chain: &[String],
    memo: &EvaluationMemo,
    leaves: Option<&mut BTreeSet<String>>,
) -> Option<Vec<u8>> {
    let graph = memo.graph(core_rel)?;
    let (g, selectors) = match graph.as_ref() {
        WeaponGraph::SharedMt(g) => return build_speed_info_body_mt(g, sapt_chain, leaves),
        WeaponGraph::Weapon(g, selectors) => (g, selectors),
    };
    let recipe = build_weapon_recipe(g, selectors, sapt_chain).ok()?;
    let evaluations = evaluate_recipe(&recipe, g.roots, sapt_chain, memo).ok()?;
    let speed_info = evaluated_speed_info(&recipe, &evaluations).ok()?;
    let body = encode_speed_info(&speed_info).ok()?;
    if let Some(leaves) = leaves {
        collect_weapon_speed_leaves(g, selectors, sapt_chain, leaves);
    }
    Some(body)
}

fn speed_info_leaf_basenames_mt(
    core_rel: &str,
    roots: &[&Path],
    sapt_chain: &[String],
) -> BTreeSet<String> {
    let g = BehaviorGraph::load_reachable(core_rel, roots);
    let mut out = BTreeSet::new();
    if g.files.is_empty() {
        return out;
    }
    let file = 0;
    for state_machine in 0..g.objs(file).len() {
        let object = &g.objs(file)[state_machine];
        if object.class_name != "hkbStateMachine"
            || selector_var_of_sm(object, g.objs(file), g.vars(file)).as_deref()
                != Some("iSyncIdleLocomotion")
        {
            continue;
        }
        let Some(tree) = build(&g, file, state_machine, Vec::new(), 0, false) else {
            continue;
        };
        let Some(resolved) = resolve_mt_locomotion(&tree, &g, sapt_chain) else {
            continue;
        };
        if matches!(resolved, ResolvedNode::Collection(_)) {
            collect_mt_leaf_clips(&tree, &g, sapt_chain, &mut out);
        }
    }
    out
}

/// The loop-clip basenames (lowercased, no ext) owned by this weapon subgraph's
/// `AnimationSpeedInfo` contour: the cyclic directional locomotion leaves. `AnimationOffsets` must
/// exclude these: the locomotion system owns their root motion, and caching them in Offsets too
/// makes the subgraph moonwalk. Empty for a subgraph with no SpeedInfo contour (e.g. 1st-person
/// `GunBehavior`). Uses the same root selection as [`build_speed_info_body_weapon`]; keep the two
/// in lockstep.
pub fn speed_info_leaf_basenames(
    core_rel: &str,
    roots: &[&Path],
    sapt_chain: &[String],
) -> BTreeSet<String> {
    if is_shared_mt_behavior(core_rel) {
        return speed_info_leaf_basenames_mt(core_rel, roots, sapt_chain);
    }
    let g = BehaviorGraph::load_reachable(core_rel, roots);
    let mut out = BTreeSet::new();
    collect_weapon_speed_leaves(&g, &weapon_locomotion_selectors(&g), sapt_chain, &mut out);
    out
}

fn collect_weapon_speed_leaves(
    g: &BehaviorGraph,
    selectors: &[WeaponSelector],
    sapt_chain: &[String],
    out: &mut BTreeSet<String>,
) {
    for selector in selectors {
        let (f, idx) = (selector.file, selector.state_machine);
        if let Some(source) = tiered::source(g, f, idx, sapt_chain) {
            out.extend(source.clips.iter().filter_map(|clip| {
                string_member(&g.objs(f)[*clip], "animationName").map(|name| leaf_basename(&name))
            }));
        } else if let Some(tree) = selector.tree(g) {
            collect_leaf_clips(tree, g, sapt_chain, out);
        }
    }
}

/// Collects the loop-clip basename of each MT contour leaf bound to `walkSpeedMult`,
/// `jogSpeedMult` or `runSpeedMult`; the MT counterpart of [`collect_leaf_clips`].
fn collect_mt_leaf_clips(
    node: &Node,
    g: &BehaviorGraph,
    sapt_chain: &[String],
    out: &mut BTreeSet<String>,
) {
    match node {
        Node::Collection(children) => {
            for child in children {
                collect_mt_leaf_clips(child, g, sapt_chain, out);
            }
        }
        Node::Individual(leaf) => {
            if !matches!(
                leaf.param.to_ascii_lowercase().as_str(),
                "walkspeedmult" | "jogspeedmult" | "runspeedmult"
            ) {
                return;
            }
            let (file, clip) = leaf.speed_clip;
            if let Some(path) = clip_loop_path(&g.objs(file)[clip], g.roots, sapt_chain) {
                out.insert(leaf_basename(&path.to_string_lossy()));
            }
        }
    }
}

/// SpeedInfo owns these locomotion clips. Fire and reload clips stay in AnimationOffsets.
fn collect_leaf_clips(
    node: &Node,
    g: &BehaviorGraph,
    sapt_chain: &[String],
    out: &mut BTreeSet<String>,
) {
    match node {
        Node::Collection(ch) => {
            for c in ch {
                collect_leaf_clips(c, g, sapt_chain, out);
            }
        }
        Node::Individual(leaf) => {
            let (cf, ci) = leaf.speed_clip;
            if let Some(path) = clip_loop_path(&g.objs(cf)[ci], g.roots, sapt_chain) {
                out.insert(leaf_basename(&path.to_string_lossy()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Archived(Vec<String>);

    impl source_vfs::Source for Archived {
        fn read(&self, _key: &str) -> std::io::Result<Vec<u8>> {
            Ok(b"x".to_vec())
        }
        fn has_file(&self, key: &str) -> bool {
            self.0.iter().any(|k| k == key)
        }
        fn has_dir(&self, key: &str) -> bool {
            self.0.iter().any(|k| k.starts_with(&format!("{key}/")))
        }
        fn keys_under(&self, prefix: &str) -> Vec<&str> {
            self.0.iter().filter(|k| k.starts_with(prefix)).map(String::as_str).collect()
        }
    }

    /// A BA2-only regen mounts Fallout4 - Animations.ba2 at the extracted path, so the base meshes
    /// root has no files on disk. FO3.esm's 3P block falls through to this vanilla folder for clips
    /// its own folder lacks; listing it with std::fs::read_dir left every FNV/FO3 weapon subgraph
    /// without SpeedInfo or Offsets.
    #[test]
    fn clips_in_a_mounted_archive_resolve_along_the_sapt_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let extracted = tmp.path().join("fo4");
        let key = "meshes/actors/character/animations/weapon/gripriflestraight/relaxedturninplaceleft90.hkx";
        let _mount = source_vfs::mount(&extracted, Arc::new(Archived(vec![key.to_string()])));
        let base = extracted.join("Meshes");
        let expected = Some(base.join(&key["meshes/".len()..]));
        let dir = "Actors/Character/Animations/Weapon/GripRifleStraight";
        assert_eq!(find_clip_stem_in_dir(&base, dir, "RelaxedTurnInPlaceLeft90"), expected);
        assert_eq!(
            resolve_case_insensitive(&base, Path::new("Actors/Character/Animations/Weapon/GripRifleStraight/RelaxedTurnInPlaceLeft90.hkx")),
            expected
        );
    }

    /// `MK_WEAPON_SPEED_FIXTURE` names a JSON `{"src", "base", "subgraphs": [{"core", "sapt"}]}` of
    /// converted weapon subgraphs (game assets, so not checked in); every SpeedInfo body built on a
    /// shared memo must equal the one built from scratch. `MK_WEAPON_SPEED_TWINS=1` says the fixture
    /// holds two weapons whose chains differ only in the weapon's own clip folder and behavior copies,
    /// which no locomotion request reads: the shared memo must then run at most half the evaluations.
    #[test]
    #[ignore = "requires a converted mod's weapon subgraphs and extracted Fallout 4 meshes"]
    fn memoized_weapon_speed_info_matches_fresh_evaluation() {
        let path = std::env::var("MK_WEAPON_SPEED_FIXTURE").expect("MK_WEAPON_SPEED_FIXTURE");
        let fixture: serde_json::Value = serde_json::from_str(&source_vfs::read_to_string(path).unwrap()).unwrap();
        let src = PathBuf::from(fixture["src"].as_str().unwrap());
        let base = PathBuf::from(fixture["base"].as_str().unwrap());
        let roots = [src.as_path(), base.as_path()];
        let subgraphs: Vec<(String, Vec<String>)> = fixture["subgraphs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|sg| {
                let sapt = sg["sapt"].as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect();
                (sg["core"].as_str().unwrap().to_string(), sapt)
            })
            .collect();
        let started = std::time::Instant::now();
        let mut fresh_evaluated = 0;
        let fresh: Vec<_> = subgraphs
            .iter()
            .map(|(core, sapt)| {
                let memo = EvaluationMemo::new(&roots);
                let body = build_weapon_speed_body(core, sapt, &memo, None);
                fresh_evaluated += memo.evaluated.into_inner();
                body
            })
            .collect();
        let fresh_seconds = started.elapsed().as_secs_f64();
        let started = std::time::Instant::now();
        let memo = EvaluationMemo::new(&roots);
        let memoized: Vec<_> = subgraphs
            .iter()
            .map(|(core, sapt)| build_weapon_speed_body(core, sapt, &memo, None))
            .collect();
        let memo_seconds = started.elapsed().as_secs_f64();
        let shared_evaluated = memo.evaluated.into_inner();
        eprintln!(
            "subgraphs={} bodies={} fresh={fresh_seconds:.1}s ({fresh_evaluated} evaluations) memoized={memo_seconds:.1}s ({shared_evaluated} evaluations)",
            subgraphs.len(),
            fresh.iter().flatten().count()
        );
        assert!(fresh.iter().any(Option::is_some));
        for ((core, sapt), (fresh, memoized)) in subgraphs.iter().zip(fresh.iter().zip(&memoized)) {
            assert!(fresh == memoized, "{core} {sapt:?}");
        }
        let memo = EvaluationMemo::new(&roots);
        for ((core, sapt), body) in subgraphs.iter().zip(&fresh) {
            let expected = body.as_ref().map(|body| {
                (body.clone(), speed_info_leaf_basenames(core, &roots, sapt))
            });
            assert_eq!(
                build_weapon_speed_info_and_leaves(core, sapt, &memo),
                expected,
                "{core} {sapt:?}"
            );
        }
        if std::env::var_os("MK_WEAPON_SPEED_TWINS").is_some() {
            assert!(shared_evaluated * 2 <= fresh_evaluated, "{shared_evaluated} of {fresh_evaluated}");
        }
    }

    fn string(value: &str) -> HkxValue {
        HkxValue::String { value: value.to_string(), is_null: false }
    }

    fn node(class_name: &str, members: &[(&str, HkxValue)]) -> HkxObject {
        HkxObject {
            name: None,
            offset: 0,
            signature: 0,
            class_name: class_name.to_string(),
            members: members
                .iter()
                .map(|(name, value)| HkxMember { name: name.to_string(), value: value.clone() })
                .collect(),
        }
    }

    #[test]
    fn weapon_graph_reuse_preserves_core_identity_and_search_order() {
        let converted = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let valid = HkxFile::from_tagxml(
            11,
            "hk_2014.1.0-r1",
            vec![node("hkbBehaviorGraph", &[("name", string("base"))])],
        ).save();
        std::fs::write(converted.path().join("core.hkx"), b"malformed").unwrap();
        std::fs::write(base.path().join("core.hkx"), &valid).unwrap();
        std::fs::write(base.path().join("other.hkx"), valid).unwrap();

        let roots = [converted.path(), base.path()];
        let memo = EvaluationMemo::new(&roots);
        assert!(memo.graph("core.hkx").is_none());
        assert!(memo.graph("missing.hkx").is_none());
        assert!(memo.graph("other.hkx").is_some());

        let roots = [base.path(), converted.path()];
        let memo = EvaluationMemo::new(&roots);
        let core = memo.graph("core.hkx").unwrap();
        assert!(Arc::ptr_eq(&core, &memo.graph("core.hkx").unwrap()));
        assert!(!Arc::ptr_eq(&core, &memo.graph("other.hkx").unwrap()));
    }

    /// Converted weapons each ship a copy of the weapon behavior that differs in its graph name and
    /// in clips outside the locomotion state machine a request starts at.
    #[test]
    fn evaluator_slice_ignores_what_the_start_objects_cannot_reach() {
        let pointer = |index| HkxValue::Pointer(Some(index));
        let behavior = |graph_name: &str, fire_clip: &str, run_clip: &str, variable: &str| {
            vec![
                node("hkbBehaviorGraph", &[("name", string(graph_name)), ("rootGenerator", pointer(1)), ("data", pointer(6))]),
                node("hkbManualSelectorGenerator", &[("generators", HkxValue::Array(vec![pointer(2), pointer(3)]))]),
                node("hkbClipGenerator", &[("animationName", string(fire_clip))]),
                node("hkbStateMachine", &[("states", HkxValue::Array(vec![pointer(4)]))]),
                node("hkbStateMachineStateInfo", &[("generator", pointer(5))]),
                node("hkbClipGenerator", &[("animationName", string(run_clip))]),
                node("hkbBehaviorGraphData", &[("stringData", pointer(7))]),
                node("hkbBehaviorGraphStringData", &[("variableNames", HkxValue::Array(vec![string(variable)]))]),
            ]
        };
        let locomotion = [3];
        let base = evaluator_slice(&behavior("WeaponA", "Fire.hkx", "Run.hkx", "speed"), &locomotion);
        assert_eq!(base.animation_keys.iter().collect::<Vec<_>>(), ["", "run"]);

        let other_weapon = evaluator_slice(&behavior("WeaponB", "OtherFire.hkx", "Run.hkx", "speed"), &locomotion);
        assert_eq!(base.digest, other_weapon.digest);
        assert_eq!(base.animation_keys, other_weapon.animation_keys);

        let other_run = evaluator_slice(&behavior("WeaponA", "Fire.hkx", "Walk.hkx", "speed"), &locomotion);
        assert_ne!(base.digest, other_run.digest);
        let other_table = evaluator_slice(&behavior("WeaponA", "Fire.hkx", "Run.hkx", "direction"), &locomotion);
        assert_ne!(base.digest, other_table.digest);

        let whole = [1];
        assert_ne!(
            evaluator_slice(&behavior("WeaponA", "Fire.hkx", "Run.hkx", "speed"), &whole).digest,
            evaluator_slice(&behavior("WeaponB", "OtherFire.hkx", "Run.hkx", "speed"), &whole).digest
        );
    }

    /// The forward fan every CK golden ships spans a hair under 12 steps of PI/12 yet still gets 13
    /// curves, while the neighbouring rear fan genuinely has 12.
    #[test]
    fn knife_edge_direction_fan_keeps_its_last_curve() {
        let step = f32::from_bits(0x3e86_0a92);
        assert_eq!(direction_curve_count(-1.5770791, 1.5645132, step), 13);
        assert_eq!(direction_curve_count(2.3624778, 5.4915042, step), 12);
        assert_eq!(direction_curve_count(-0.7916815, 2.3624778, step), 13);
        assert_eq!(
            direction_curve_count(-std::f32::consts::PI, std::f32::consts::PI, step),
            25
        );
    }
}
